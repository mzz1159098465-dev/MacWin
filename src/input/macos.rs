use super::{Lane, Pointer, PressedInputs, map};
use crate::edge::Edge;
use anyhow::{Result, anyhow};
use core_foundation::{
    base::{CFTypeRef, TCFType},
    boolean::CFBoolean,
    mach_port::{CFMachPort, CFMachPortRef},
    runloop::{CFRunLoop, kCFRunLoopDefaultMode},
    string::{CFString, CFStringRef},
};
use core_graphics::{
    display::CGDisplay,
    event::{CGEventField, CGEventFlags as Flags, CGEventType as Event, EventField as Field},
};
use enigo::{Axis, Button, Coordinate, Direction, Key, agent::Token};
use std::{
    cell::RefCell,
    ffi::c_void,
    ptr::null_mut,
    sync::{
        OnceLock,
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};
use winit::keyboard::KeyCode as K;

type RawEvent = *mut c_void;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventTapCreate(
        location: u32,
        placement: u32,
        options: u32,
        mask: u64,
        callback: unsafe extern "C" fn(*mut c_void, u32, RawEvent, *mut c_void) -> RawEvent,
        context: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(tap: CFMachPortRef, enabled: bool);
    fn CGEventTapIsEnabled(tap: CFMachPortRef) -> bool;
    fn CGEventGetIntegerValueField(event: RawEvent, field: CGEventField) -> i64;
    fn CGEventGetDoubleValueField(event: RawEvent, field: CGEventField) -> f64;
    fn CGEventGetFlags(event: RawEvent) -> u64;
}

const SESSION_TAP: u32 = 1;
const TAP_AT_HEAD: u32 = 0;
const FILTER_EVENTS: u32 = 0;

const INPUT_EVENTS: &[Event] = &[
    Event::KeyDown,
    Event::KeyUp,
    Event::FlagsChanged,
    Event::MouseMoved,
    Event::LeftMouseDragged,
    Event::RightMouseDragged,
    Event::OtherMouseDragged,
    Event::LeftMouseDown,
    Event::LeftMouseUp,
    Event::RightMouseDown,
    Event::RightMouseUp,
    Event::OtherMouseDown,
    Event::OtherMouseUp,
    Event::ScrollWheel,
];

type ConnectionId = i32;
type MainConnection = unsafe extern "C" fn() -> ConnectionId;
type SetConnectionProperty =
    unsafe extern "C" fn(ConnectionId, ConnectionId, CFStringRef, CFTypeRef) -> i32;

fn set_background_cursor(enabled: bool) -> bool {
    static FUNCTIONS: OnceLock<Option<(MainConnection, SetConnectionProperty)>> = OnceLock::new();
    let functions = FUNCTIONS.get_or_init(|| {
        // Public Quartz cursor visibility normally applies only to the frontmost app.
        // Resolve the optional WindowServer symbols at runtime to keep other macOS versions usable.
        let (main, set) = unsafe {
            (
                libc::dlsym(libc::RTLD_DEFAULT, c"CGSMainConnectionID".as_ptr()),
                libc::dlsym(libc::RTLD_DEFAULT, c"CGSSetConnectionProperty".as_ptr()),
            )
        };
        if main.is_null() || set.is_null() {
            return None;
        }
        Some(unsafe {
            (
                std::mem::transmute::<*mut c_void, MainConnection>(main),
                std::mem::transmute::<*mut c_void, SetConnectionProperty>(set),
            )
        })
    });
    let Some((main, set)) = functions else {
        return false;
    };
    let property = CFString::from_static_string("SetsCursorInBackground");
    let value = CFBoolean::from(enabled);
    // Limit the change to this worker's own WindowServer connection.
    unsafe {
        let id = main();
        set(id, id, property.as_concrete_TypeRef(), value.as_CFTypeRef()) == 0
    }
}

struct BackgroundCursor(bool);

impl Drop for BackgroundCursor {
    fn drop(&mut self) {
        if self.0 {
            set_background_cursor(false);
        }
    }
}

const MODIFIERS: [(Flags, Key); 4] = [
    (Flags::CGEventFlagShift, Key::Shift),
    (Flags::CGEventFlagAlternate, Key::Alt),
    (Flags::CGEventFlagControl, Key::Control),
    (Flags::CGEventFlagCommand, Key::Meta),
];

fn modifier_states(flags: Flags) -> [(Key, bool); MODIFIERS.len()] {
    MODIFIERS.map(|(mask, key)| (key, flags.intersects(mask)))
}

use crate::pair::{CommandMode, Mapping, SideButtons};

#[derive(Default)]
struct Keys {
    sent: [bool; MODIFIERS.len()],
    pending_command: bool,
    used_command: bool,
}

impl Keys {
    fn sync(&mut self, flags: Flags, out: &mut Vec<Token>) {
        for (i, (key, down)) in modifier_states(flags).into_iter().enumerate() {
            if self.sent[i] != down {
                self.sent[i] = down;
                out.push(Token::Key(key, direction(down)));
            }
        }
    }

    fn keyboard(
        &mut self,
        mode: CommandMode,
        mut flags: Flags,
        event: Option<(i64, bool)>,
    ) -> Vec<Token> {
        let mut out = Vec::new();
        let cmd = Flags::CGEventFlagCommand;
        let ctrl = Flags::CGEventFlagControl;
        let command = flags.contains(cmd);
        let key = event.and_then(|(code, down)| Some((map(physical_key(code)?)?, down)));
        match mode {
            CommandMode::Windows => (),
            CommandMode::Control => {
                if command {
                    flags.remove(cmd);
                    flags.insert(ctrl);
                }
            }
            CommandMode::CopyPaste => {
                // Delay Win until the chord is known. A mouse macro may only send
                // flagged keydown/up, without separate modifier events.
                if !command {
                    if self.pending_command && !self.used_command {
                        out.push(Token::Key(Key::Meta, Direction::Click));
                    }
                    self.pending_command = false;
                    self.used_command = false;
                } else if !self.sent[3] {
                    flags.remove(cmd);
                    if event.is_none() {
                        self.pending_command = true;
                    } else {
                        self.used_command = true;
                        let plain = !flags.intersects(
                            ctrl | Flags::CGEventFlagShift | Flags::CGEventFlagAlternate,
                        );
                        if plain && matches!(key, Some((Key::Unicode('c' | 'v'), _))) {
                            self.sync(flags, &mut out);
                            if let Some((key, true)) = key {
                                out.extend(self.shortcut(key));
                            }
                            return out;
                        }
                        if matches!(event, Some((_, true))) {
                            flags.insert(cmd);
                        }
                    }
                }
            }
        }
        self.sync(flags, &mut out);
        if let Some((key, down)) = key {
            out.push(Token::Key(key, direction(down)));
        }
        out
    }

    fn shortcut(&self, key: Key) -> Vec<Token> {
        use Direction::*;
        let mut out = Vec::new();
        if !self.sent[2] {
            out.push(Token::Key(Key::Control, Press));
        }
        out.push(Token::Key(key, Click));
        if !self.sent[2] {
            out.push(Token::Key(Key::Control, Release));
        }
        out
    }

    fn side(&self, buttons: SideButtons, number: i64) -> Vec<Token> {
        let c = match (buttons, number) {
            (SideButtons::CopyPaste, 3) | (SideButtons::PasteCopy, 4) => 'c',
            (SideButtons::CopyPaste, 4) | (SideButtons::PasteCopy, 3) => 'v',
            _ => return Vec::new(),
        };
        self.shortcut(Key::Unicode(c))
    }
}

struct Capture {
    started: Instant,
    scroll: f64,
    keys: Keys,
    _background_cursor: BackgroundCursor,
}

impl Capture {
    fn start() -> Result<Self> {
        let background_cursor = BackgroundCursor(set_background_cursor(true));
        CGDisplay::associate_mouse_and_mouse_cursor_position(false)
            .map_err(|e| anyhow!("无法锁定本机指针，Core Graphics 错误 {e}"))?;
        if let Err(e) = CGDisplay::main().hide_cursor() {
            let _ = CGDisplay::associate_mouse_and_mouse_cursor_position(true);
            return Err(anyhow!("无法隐藏本机指针，Core Graphics 错误 {e}"));
        }
        Ok(Self {
            started: Instant::now(),
            scroll: 0.,
            keys: Keys::default(),
            _background_cursor: background_cursor,
        })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = CGDisplay::associate_mouse_and_mouse_cursor_position(true);
        let _ = CGDisplay::main().show_cursor();
    }
}

enum Outgoing {
    Input(Option<Token>),
    Ping,
}

struct State {
    mapping: Mapping,
    mouse: Pointer,
    edge: Edge,
    capture: Option<Capture>,
    outgoing: SyncSender<Outgoing>,
    next_ping: Option<Instant>,
    failed: bool,
}

impl State {
    fn tick(&mut self) {
        let now = Instant::now();
        if self.next_ping.is_some_and(|next| now >= next) {
            self.next_ping = Some(now + super::INTERVAL);
            self.enqueue(Outgoing::Ping);
        }
    }
    fn send(&mut self, token: Option<Token>) {
        self.enqueue(Outgoing::Input(token));
    }
    fn enqueue(&mut self, token: Outgoing) {
        // 事件回调不等网络发送，以免系统因超时禁用输入过滤器。
        if self.outgoing.try_send(token).is_err() {
            self.failed = true;
            self.return_home();
        }
    }

    fn return_home(&mut self) {
        if let Some(capture) = self.capture.take() {
            let (x, y) = self.edge.home();
            self.mouse.home(x, y);
            drop(capture);
            if !self.failed {
                self.send(None);
            }
        }
    }

    fn poll_edge(&mut self) {
        if self.capture.is_some() {
            return;
        }
        let Ok(point) = self.mouse.location() else {
            return;
        };
        if self.edge.ready(point, Instant::now()) {
            let (x, y) = self.edge.enter(point.1);
            match Capture::start() {
                Ok(capture) => {
                    self.capture = Some(capture);
                    self.send(Some(Token::MoveMouse(x, y, Coordinate::Abs)));
                }
                Err(e) => {
                    eprintln!("{e:#}");
                    println!("capture_failed");
                }
            }
        }
    }

    fn handle(&mut self, kind: u32, event: RawEvent) {
        use Event::*;

        let Some(capture) = &mut self.capture else {
            return;
        };
        // 回调只处理 Quartz 提供的非空事件，字段读取不会取得事件所有权。
        let int = |field| unsafe { CGEventGetIntegerValueField(event, field) };
        let float = |field| unsafe { CGEventGetDoubleValueField(event, field) };
        let token = match kind {
            k if k == KeyDown as u32 || k == KeyUp as u32 || k == FlagsChanged as u32 => {
                let code = int(Field::KEYBOARD_EVENT_KEYCODE);
                if code == 0x35 && k == KeyDown as u32 {
                    self.return_home();
                    return;
                }
                let flags = Flags::from_bits_retain(unsafe { CGEventGetFlags(event) });
                let key = (k != FlagsChanged as u32).then_some((code, k == KeyDown as u32));
                for token in capture.keys.keyboard(self.mapping.command, flags, key) {
                    self.send(Some(token));
                }
                return;
            }
            k if k == MouseMoved as u32
                || k == LeftMouseDragged as u32
                || k == RightMouseDragged as u32
                || k == OtherMouseDragged as u32 =>
            {
                let dx = float(Field::MOUSE_EVENT_DELTA_X);
                let dy = float(Field::MOUSE_EVENT_DELTA_Y);
                if dx == 0. && dy == 0. {
                    return;
                }
                let can_return = capture.started.elapsed() >= Duration::from_millis(32);
                let Some((x, y)) = self.edge.motion(dx, dy, can_return) else {
                    self.return_home();
                    return;
                };
                Some(Token::MoveMouse(x, y, Coordinate::Abs))
            }
            k if k == ScrollWheel as u32 => {
                const IS_CONTINUOUS: CGEventField = 88;
                capture.scroll += if int(IS_CONTINUOUS) != 0 {
                    float(Field::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1) / 30.
                } else {
                    float(Field::SCROLL_WHEEL_EVENT_DELTA_AXIS_1)
                };
                let steps = capture.scroll as i32;
                capture.scroll -= f64::from(steps);
                (steps != 0).then_some(Token::Scroll(-steps, Axis::Vertical))
            }
            k => {
                let number = int(Field::MOUSE_EVENT_BUTTON_NUMBER);
                if k == OtherMouseDown as u32 && matches!(number, 3 | 4) {
                    for token in capture.keys.side(self.mapping.buttons, number) {
                        self.send(Some(token));
                    }
                    return;
                }
                let button = match number {
                    0 => Button::Left,
                    1 => Button::Right,
                    2 => Button::Middle,
                    _ => return,
                };
                let pressed = k == LeftMouseDown as u32
                    || k == RightMouseDown as u32
                    || k == OtherMouseDown as u32;
                Some(Token::Button(button, direction(pressed)))
            }
        };
        if token.is_some() {
            self.send(token);
        }
    }
}

fn direction(pressed: bool) -> Direction {
    if pressed {
        Direction::Press
    } else {
        Direction::Release
    }
}

unsafe extern "C" fn filter(
    _proxy: *mut c_void,
    kind: u32,
    event: RawEvent,
    context: *mut c_void,
) -> RawEvent {
    // The run-loop source is removed before this same-thread state goes out of scope.
    let cell = unsafe { &*context.cast::<RefCell<State>>() };
    let mut state = cell.borrow_mut();
    if kind == Event::TapDisabledByTimeout as u32 || kind == Event::TapDisabledByUserInput as u32 {
        state.return_home();
        return event;
    }
    if state.capture.is_none() || event.is_null() {
        return event;
    }
    state.handle(kind, event);
    null_mut()
}

pub(super) fn control(
    mut lane: Lane,
    right: bool,
    remote: (i32, i32),
    notify_end: bool,
    monitor: Option<thread::JoinHandle<()>>,
    mapping: Mapping,
    recent_reconnect: bool,
) -> Result<()> {
    let mouse = Pointer::new()?;
    let local = mouse.main_display()?;
    anyhow::ensure!(local.0 >= 32 && local.1 >= 32);
    let (outgoing, tokens) = mpsc::sync_channel(256);
    let writer = thread::spawn(move || -> Result<()> {
        let mut pressed = PressedInputs {
            notify_end,
            ..Default::default()
        };
        for token in tokens {
            match token {
                Outgoing::Input(token) => pressed.send(&mut lane, token)?,
                Outgoing::Ping => lane.write_blob(&[])?,
            }
        }
        pressed.send(&mut lane, None)
    });
    let mut edge = Edge::new(right, local, remote);
    if recent_reconnect {
        edge.arm_for_reconnect();
    }
    let state = RefCell::new(State {
        mapping,
        mouse,
        edge,
        capture: None,
        outgoing,
        next_ping: monitor.is_some().then(Instant::now),
        failed: false,
    });
    let mask = INPUT_EVENTS
        .iter()
        .fold(0, |mask, event| mask | (1u64 << *event as u32));
    let context = (&raw const state).cast_mut().cast();
    let create_tap = |mask| {
        let port = unsafe {
            CGEventTapCreate(
                SESSION_TAP,
                TAP_AT_HEAD,
                FILTER_EVENTS,
                mask,
                filter,
                context,
            )
        };
        (!port.is_null()).then(|| unsafe { CFMachPort::wrap_under_create_rule(port) })
    };
    let lost = || {
        monitor
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
    };
    let mut announced = false;
    let tap = loop {
        state.borrow_mut().tick();
        anyhow::ensure!(
            !lost() && !writer.is_finished() && !state.borrow().failed,
            "键鼠发送已停止"
        );
        // Quartz can silently drop keyboard bits from a mixed mask when permission is missing.
        if let Some(keyboard) = create_tap(1u64 << Event::KeyDown as u32) {
            unsafe { CGEventTapEnable(keyboard.as_concrete_TypeRef(), false) };
            drop(keyboard);
            if let Some(tap) = create_tap(mask) {
                break tap;
            }
        }
        if !announced {
            println!("input_permission");
            announced = true;
        }
        thread::sleep(Duration::from_secs(1));
    };
    let source = tap
        .create_runloop_source(0)
        .map_err(|_| anyhow!("无法启动 Mac 输入事件监听"))?;
    let run_loop = CFRunLoop::get_current();
    let mode = unsafe { kCFRunLoopDefaultMode };
    run_loop.add_source(&source, mode);
    let port = tap.as_concrete_TypeRef();
    unsafe { CGEventTapEnable(port, true) };
    if unsafe { CGEventTapIsEnabled(port) } {
        println!("input_ready");
    }
    while !lost() && !writer.is_finished() && !state.borrow().failed {
        state.borrow_mut().tick();
        if !unsafe { CGEventTapIsEnabled(port) } {
            state.borrow_mut().return_home();
            unsafe { CGEventTapEnable(port, true) };
            if !unsafe { CGEventTapIsEnabled(port) } {
                println!("input_permission");
                thread::sleep(Duration::from_secs(1));
                continue;
            }
            println!("input_ready");
        }
        state.borrow_mut().poll_edge();
        CFRunLoop::run_in_mode(mode, Duration::from_millis(8), false);
    }
    unsafe { CGEventTapEnable(port, false) };
    run_loop.remove_source(&source, mode);
    let mut state = state.into_inner();
    state.return_home();
    drop(state);
    // 先释放本机指针，再通知父进程回收会话。
    if lost() {
        println!("input_lost");
        return Err(anyhow!("键鼠通道应答中断"));
    }
    writer.join().map_err(|_| anyhow!("键鼠发送线程退出"))??;
    Err(anyhow!("键鼠发送队列已满"))
}

fn physical_key(code: i64) -> Option<K> {
    Some(match code {
        0x00 => K::KeyA,
        0x01 => K::KeyS,
        0x02 => K::KeyD,
        0x03 => K::KeyF,
        0x04 => K::KeyH,
        0x05 => K::KeyG,
        0x06 => K::KeyZ,
        0x07 => K::KeyX,
        0x08 => K::KeyC,
        0x09 => K::KeyV,
        0x0b => K::KeyB,
        0x0c => K::KeyQ,
        0x0d => K::KeyW,
        0x0e => K::KeyE,
        0x0f => K::KeyR,
        0x10 => K::KeyY,
        0x11 => K::KeyT,
        0x12 => K::Digit1,
        0x13 => K::Digit2,
        0x14 => K::Digit3,
        0x15 => K::Digit4,
        0x16 => K::Digit6,
        0x17 => K::Digit5,
        0x18 => K::Equal,
        0x19 => K::Digit9,
        0x1a => K::Digit7,
        0x1b => K::Minus,
        0x1c => K::Digit8,
        0x1d => K::Digit0,
        0x1f => K::KeyO,
        0x20 => K::KeyU,
        0x22 => K::KeyI,
        0x23 => K::KeyP,
        0x24 => K::Enter,
        0x25 => K::KeyL,
        0x26 => K::KeyJ,
        0x28 => K::KeyK,
        0x2a => K::Backslash,
        0x2b => K::Comma,
        0x2c => K::Slash,
        0x2d => K::KeyN,
        0x2e => K::KeyM,
        0x2f => K::Period,
        0x30 => K::Tab,
        0x31 => K::Space,
        0x33 => K::Backspace,
        0x60 => K::F5,
        0x61 => K::F6,
        0x62 => K::F7,
        0x63 => K::F3,
        0x64 => K::F8,
        0x65 => K::F9,
        0x67 => K::F11,
        0x6d => K::F10,
        0x6f => K::F12,
        0x75 => K::Delete,
        0x76 => K::F4,
        0x78 => K::F2,
        0x7a => K::F1,
        0x7b => K::ArrowLeft,
        0x7c => K::ArrowRight,
        0x7d => K::ArrowDown,
        0x7e => K::ArrowUp,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backslash_uses_physical_key_with_or_without_shift() {
        assert_eq!(physical_key(0x2a).and_then(map), Some(Key::Unicode('\\')));
        assert_eq!(
            modifier_states(Flags::CGEventFlagShift)
                .iter()
                .find(|(k, _)| *k == Key::Shift)
                .map(|(_, down)| *down),
            Some(true)
        );
    }

    #[test]
    fn command_forwards_windows_key_independently_of_control() {
        assert_eq!(
            modifier_states(Flags::CGEventFlagCommand),
            [
                (Key::Shift, false),
                (Key::Alt, false),
                (Key::Control, false),
                (Key::Meta, true)
            ]
        );
        assert_eq!(
            modifier_states(Flags::CGEventFlagControl),
            [
                (Key::Shift, false),
                (Key::Alt, false),
                (Key::Control, true),
                (Key::Meta, false)
            ]
        );
        let flags = Flags::CGEventFlagCommand | Flags::CGEventFlagControl;
        assert_eq!(
            modifier_states(flags)[2..],
            [(Key::Control, true), (Key::Meta, true)]
        );
        assert_eq!(physical_key(0x0f).and_then(map), Some(Key::Unicode('r')));
    }
}

#[cfg(test)]
mod mapping_tests {
    use super::*;
    use CommandMode::*;
    use Direction::*;
    const CMD: Flags = Flags::CGEventFlagCommand;

    fn shortcut(c: char) -> Vec<Token> {
        vec![
            Token::Key(Key::Control, Press),
            Token::Key(Key::Unicode(c), Click),
            Token::Key(Key::Control, Release),
        ]
    }

    #[test]
    fn mouse_macro_without_modifier_events_is_balanced() {
        let mut keys = Keys::default();
        for (code, c) in [(8, 'c'), (9, 'v')] {
            assert_eq!(
                keys.keyboard(CopyPaste, CMD, Some((code, true))),
                shortcut(c)
            );
            assert!(
                keys.keyboard(CopyPaste, CMD, Some((code, false)))
                    .is_empty()
            );
            assert_eq!(keys.sent, [false; 4]);
        }
    }

    #[test]
    fn held_command_can_copy_then_paste_without_opening_start() {
        let mut keys = Keys::default();
        assert!(keys.keyboard(CopyPaste, CMD, None).is_empty());
        for (code, c) in [(8, 'c'), (9, 'v')] {
            assert_eq!(
                keys.keyboard(CopyPaste, CMD, Some((code, true))),
                shortcut(c)
            );
            assert!(
                keys.keyboard(CopyPaste, CMD, Some((code, false)))
                    .is_empty()
            );
        }
        assert!(keys.keyboard(CopyPaste, Flags::empty(), None).is_empty());
    }

    #[test]
    fn command_alone_and_run_keep_windows_behavior() {
        let mut keys = Keys::default();
        keys.keyboard(CopyPaste, CMD, None);
        assert_eq!(
            keys.keyboard(CopyPaste, Flags::empty(), None),
            vec![Token::Key(Key::Meta, Click)]
        );
        keys.keyboard(CopyPaste, CMD, None);
        assert_eq!(
            keys.keyboard(CopyPaste, CMD, Some((15, true))),
            vec![
                Token::Key(Key::Meta, Press),
                Token::Key(Key::Unicode('r'), Press)
            ]
        );
        keys.keyboard(CopyPaste, CMD, Some((15, false)));
        assert_eq!(
            keys.keyboard(CopyPaste, Flags::empty(), None),
            vec![Token::Key(Key::Meta, Release)]
        );
    }

    #[test]
    fn side_buttons_and_physical_control() {
        let mut keys = Keys::default();
        assert!(keys.side(SideButtons::Ignore, 3).is_empty());
        assert_eq!(keys.side(SideButtons::CopyPaste, 3), shortcut('c'));
        assert_eq!(keys.side(SideButtons::CopyPaste, 4), shortcut('v'));
        assert_eq!(keys.side(SideButtons::PasteCopy, 4), shortcut('c'));
        assert_eq!(
            keys.keyboard(Control, CMD, None),
            vec![Token::Key(Key::Control, Press)]
        );
        assert!(
            keys.keyboard(Control, Flags::CGEventFlagControl, None)
                .is_empty()
        );
        assert_eq!(
            keys.side(SideButtons::PasteCopy, 3),
            vec![Token::Key(Key::Unicode('v'), Click)]
        );
        assert_eq!(
            keys.keyboard(Control, Flags::empty(), None),
            vec![Token::Key(Key::Control, Release)]
        );
        assert_eq!(
            keys.keyboard(Windows, CMD, None),
            vec![Token::Key(Key::Meta, Press)]
        );
    }
}
