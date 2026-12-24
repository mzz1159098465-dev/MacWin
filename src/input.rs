#[cfg(windows)]
mod cursor;
#[cfg(target_os = "macos")]
mod macos;

use super::{Lane, edge::Edge};
use anyhow::Result;
use enigo::Mouse;
use enigo::{
    Axis, Button, Coordinate,
    Direction::*,
    Enigo, Key,
    agent::{Agent, Token},
};
use std::time::{Duration, Instant};
use winit::{
    event::*,
    event_loop::EventLoop,
    keyboard::{KeyCode as K, PhysicalKey},
    window::{CursorGrabMode, Window},
};

// 主控端只需要读取本地指针，避免在每次重连时初始化模拟输入设备。
#[cfg(target_os = "macos")]
struct Pointer(core_graphics::event_source::CGEventSource);
#[cfg(target_os = "macos")]
impl Pointer {
    fn new() -> Result<Self> {
        use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
        CGEventSource::new(CGEventSourceStateID::CombinedSessionState)
            .map(Self)
            .map_err(|_| anyhow::anyhow!("无法获取本机指针"))
    }
    fn main_display(&self) -> Result<(i32, i32)> {
        let size = core_graphics::display::CGDisplay::main().bounds().size;
        Ok((size.width as i32, size.height as i32))
    }
    fn location(&self) -> Result<(i32, i32)> {
        let p = core_graphics::event::CGEvent::new(self.0.clone())
            .map_err(|_| anyhow::anyhow!("无法读取指针位置"))?
            .location();
        Ok((p.x.floor() as i32, p.y.floor() as i32))
    }
    fn home(&self, x: i32, y: i32) {
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGSetLocalEventsSuppressionInterval(seconds: f64) -> i32;
        }
        // The warp uses the worker's default event source. Limit the override to this warp.
        let suppression_changed = unsafe { CGSetLocalEventsSuppressionInterval(0.) } == 0;
        let _ = core_graphics::display::CGDisplay::warp_mouse_cursor_position(
            core_graphics::geometry::CGPoint::new(x.into(), y.into()),
        );
        if suppression_changed {
            let _ = unsafe { CGSetLocalEventsSuppressionInterval(0.25) };
        }
    }
}

#[derive(Default)]
struct PressedInputs {
    notify_end: bool,
    buttons: Vec<Button>,
    keys: Vec<Key>,
    raw_keys: Vec<u16>,
}

impl PressedInputs {
    fn update<T: Copy + PartialEq>(
        pressed: &mut Vec<T>,
        value: T,
        direction: enigo::Direction,
    ) -> bool {
        let held = pressed.iter().position(|item| *item == value);
        match (direction, held) {
            (Press, None) => pressed.push(value),
            (Release | Click, Some(index)) => {
                pressed.remove(index);
            }
            (Release, None) => return false,
            _ => {}
        }
        true
    }

    fn dispatch(
        &mut self,
        token: Option<Token>,
        mut emit: impl FnMut(&Token) -> Result<()>,
    ) -> Result<()> {
        match token {
            Some(token) => {
                let forward = match &token {
                    Token::Button(button, direction) => {
                        Self::update(&mut self.buttons, *button, *direction)
                    }
                    Token::Key(key, direction) => Self::update(&mut self.keys, *key, *direction),
                    Token::Raw(key, direction) => {
                        Self::update(&mut self.raw_keys, *key, *direction)
                    }
                    _ => true,
                };
                if forward {
                    emit(&token)?;
                }
            }
            None => {
                for button in self.buttons.drain(..).rev() {
                    emit(&Token::Button(button, Release))?;
                }
                for key in self.keys.drain(..).rev() {
                    emit(&Token::Key(key, Release))?;
                }
                for key in self.raw_keys.drain(..).rev() {
                    emit(&Token::Raw(key, Release))?;
                }
            }
        }
        Ok(())
    }

    fn send(&mut self, lane: &mut Lane, token: Option<Token>) -> Result<()> {
        // A legacy receiver interprets null as a release of every mouse button.
        let end = self.notify_end && token.is_none();
        self.dispatch(token, |token| lane.write_blob(&serde_json::to_vec(token)?))?;
        if end {
            lane.write_blob(b"null")?;
        }
        Ok(())
    }
}

const INTERVAL: Duration = Duration::from_secs(1);

// 空帧与释放按键的 JSON null 不同。仅在协商成功后发送。
// 应答沿反向加密流返回，不阻塞鼠标事件发送。
fn next_input(lane: &mut Lane, heartbeat: bool, sequence: &mut u64) -> Result<Option<Vec<u8>>> {
    let frame = lane.blob(512)?;
    if heartbeat && frame.is_empty() {
        *sequence += 1;
        lane.put(*sequence)?;
        return Ok(None);
    }
    Ok(Some(frame))
}

fn read_ack(lane: &mut Lane, expected: u64) -> Result<()> {
    anyhow::ensure!(lane.number()? == expected, "键鼠心跳序号异常");
    Ok(())
}

#[cfg(all(windows, feature = "prelogin-service"))]
fn lock_chord(pressed: &PressedInputs, token: &Option<Token>) -> bool {
    matches!(
        token,
        Some(Token::Key(Key::Unicode('l' | 'L'), Press | Click))
    ) && pressed.keys.as_slice() == [Key::Meta]
        && pressed.raw_keys.is_empty()
        && pressed.buttons.is_empty()
}
#[cfg(all(test, windows, feature = "prelogin-service"))]
#[test]
fn lock_chord_requires_explicit_meta_l() {
    let mut p = PressedInputs::default();
    let t = Some(Token::Key(Key::Unicode('l'), Press));
    assert!(!lock_chord(&p, &t));
    p.keys.push(Key::Meta);
    assert!(lock_chord(&p, &t));
    assert!(!lock_chord(
        &p,
        &Some(Token::Key(Key::Unicode('l'), Release))
    ));
    p.keys.push(Key::Control);
    assert!(!lock_chord(&p, &t));
}

// Match the coordinate spaces of the user and SYSTEM receiver threads. This
// is a thread-local setting only; it does not modify Windows display scaling
// or the user's pointer speed/acceleration configuration.
#[cfg(windows)]
struct DpiScope(windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT);
#[cfg(windows)]
impl DpiScope {
    fn new() -> Self {
        use windows_sys::Win32::UI::HiDpi::*;
        Self(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
    }
    #[cfg(feature = "prelogin-service")]
    fn per_monitor(&self) -> bool {
        use windows_sys::Win32::UI::HiDpi::*;
        unsafe {
            GetAwarenessFromDpiAwarenessContext(GetThreadDpiAwarenessContext())
                == DPI_AWARENESS_PER_MONITOR_AWARE
        }
    }
}
#[cfg(windows)]
impl Drop for DpiScope {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(self.0);
            }
        }
    }
}

pub fn accept(mut lane: Lane, flags: u8) -> Result<()> {
    let heartbeat = flags & crate::pair::INPUT_HEARTBEAT != 0;
    let mut sequence = 0;
    eprintln!("已允许配对电脑控制本机，Ctrl+C 停止");
    #[cfg(windows)]
    let _dpi = DpiScope::new();
    let mut sink = Enigo::new(&Default::default())?;
    let (w, h) = sink.main_display()?;
    lane.put(w as u64)?;
    lane.put(h as u64)?;
    let mut pressed = PressedInputs::default();
    #[cfg(windows)]
    let cursor = cursor::Fallback::start(flags & crate::pair::CONTROL_END != 0);
    let result = (|| -> Result<()> {
        loop {
            let Some(frame) = next_input(&mut lane, heartbeat, &mut sequence)? else {
                println!("input_alive");
                continue;
            };
            let token = serde_json::from_slice(&frame)?;
            #[cfg(all(windows, feature = "prelogin-service"))]
            if lock_chord(&pressed, &token) && crate::prelogin::ordinary_receiver_can_lock() {
                // The authenticated peer explicitly pressed Win+L. Windows' own
                // lock API is more reliable than synthesized shell shortcuts.
                // Never call it from the prelogin / privileged input path.
                pressed.dispatch(None, |token| Ok(sink.execute(token)?))?;
                let ok = unsafe { windows_sys::Win32::System::Shutdown::LockWorkStation() };
                anyhow::ensure!(ok != 0, "Windows 拒绝锁屏请求");
                continue;
            }
            #[cfg(windows)]
            let change = match &token {
                Some(Token::MoveMouse(..)) => Some(true),
                None => Some(false),
                _ => None,
            };
            pressed.dispatch(token, |token| Ok(sink.execute(token)?))?;
            #[cfg(windows)]
            if let Some(active) = change {
                cursor.set_active(active);
            }
        }
    })();
    let released = pressed.dispatch(None, |token| Ok(sink.execute(token)?));
    result.and(released)
}

#[cfg(all(windows, feature = "prelogin-service"))]
fn prelogin_token_allowed(token: &Option<Token>) -> bool {
    match token {
        None => true,
        Some(Token::MoveMouse(x, y, _)) => x.unsigned_abs() <= 262144 && y.unsigned_abs() <= 262144,
        Some(Token::Scroll(n, _)) => n.unsigned_abs() <= 120,
        Some(Token::Button(Button::Left | Button::Right | Button::Middle, _)) => true,
        Some(Token::Key(Key::Unicode(c), _)) => !c.is_control(),
        Some(Token::Key(
            Key::Space
            | Key::Shift
            | Key::Control
            | Key::Alt
            | Key::Return
            | Key::Tab
            | Key::Backspace
            | Key::Delete
            | Key::Escape
            | Key::UpArrow
            | Key::DownArrow
            | Key::LeftArrow
            | Key::RightArrow
            | Key::Home
            | Key::End,
            _,
        )) => true,
        _ => false,
    }
}

#[cfg(all(test, windows, feature = "prelogin-service"))]
#[test]
fn prelogin_allows_only_bounded_interactive_input() {
    for token in [
        None,
        Some(Token::Key(Key::Unicode('a'), Click)),
        Some(Token::Key(Key::Shift, Press)),
        Some(Token::Button(Button::Left, Click)),
        Some(Token::MoveMouse(1200, 800, Coordinate::Abs)),
    ] {
        assert!(prelogin_token_allowed(&token));
    }
    for token in [
        Some(Token::Text("test".into())),
        Some(Token::Raw(12, Press)),
        Some(Token::Key(Key::Meta, Press)),
        Some(Token::Key(Key::Unicode('\0'), Click)),
        Some(Token::MoveMouse(i32::MIN, 0, Coordinate::Rel)),
        Some(Token::Scroll(i32::MAX, Axis::Vertical)),
    ] {
        assert!(!prelogin_token_allowed(&token));
    }
}

// Restricted pre-login input only. Never run clipboard, cursor overlay windows,
// text injection, raw scan codes, or special system shortcuts from this path.
#[cfg(all(windows, feature = "prelogin-service"))]
pub fn accept_prelogin(mut lane: Lane, flags: u8, allowed: impl Fn() -> bool) -> Result<()> {
    anyhow::ensure!(allowed() && flags & crate::pair::INPUT_HEARTBEAT != 0 && flags & 6 == 0);
    let dpi = DpiScope::new();
    let mut sink = Enigo::new(&Default::default())?;
    let (w, h) = sink.main_display()?;
    anyhow::ensure!(w >= 32 && h >= 32);
    crate::prelogin::diagnostic_display(w, h, dpi.per_monitor());
    lane.put(w as u64)?;
    lane.put(h as u64)?;
    let mut sequence = 0;
    let mut pressed = PressedInputs::default();
    let result = (|| -> Result<()> {
        loop {
            // Network reads are bounded by the heartbeat timeout. Never inject
            // based on the state before reading the network: check immediately
            // before each event instead (and again for each batch release).
            let frame = lane.blob(512)?;
            if frame.is_empty() {
                anyhow::ensure!(allowed());
                sequence += 1;
                lane.put(sequence)?;
                continue;
            }
            let token: Option<Token> = serde_json::from_slice(&frame)?;
            if !prelogin_token_allowed(&token) {
                anyhow::ensure!(allowed());
                continue;
            }
            if token.is_some() {
                anyhow::ensure!(allowed());
                pressed.dispatch(token, |token| Ok(sink.execute(token)?))?;
            } else {
                anyhow::ensure!(allowed());
                pressed.dispatch(None, |token| {
                    anyhow::ensure!(allowed());
                    Ok(sink.execute(token)?)
                })?;
            }
        }
    })();
    if allowed() {
        let _ = pressed.dispatch(None, |token| {
            anyhow::ensure!(allowed());
            Ok(sink.execute(token)?)
        });
    }
    result
}

fn map(k: K) -> Option<Key> {
    use Key::{
        Alt, Backspace, Control, Delete, DownArrow, LeftArrow, Meta, Return, RightArrow, Shift,
        Space, Tab, Unicode, UpArrow,
    };
    Some(match k {
        K::Space => Space,
        K::Enter => Return,
        K::Tab => Tab,
        K::Backspace => Backspace,
        K::Delete => Delete,
        K::ArrowUp => UpArrow,
        K::ArrowLeft => LeftArrow,
        K::ArrowDown => DownArrow,
        K::ArrowRight => RightArrow,
        K::ShiftLeft | K::ShiftRight => Shift,
        K::AltLeft | K::AltRight => Alt,
        K::SuperLeft | K::SuperRight => Meta,
        K::ControlLeft | K::ControlRight => {
            if cfg!(windows) {
                Meta
            } else {
                Control
            }
        }
        K::Comma => Unicode(','),
        K::Period => Unicode('.'),
        K::F1 => Key::F1,
        K::F2 => Key::F2,
        K::F3 => Key::F3,
        K::F4 => Key::F4,
        K::F5 => Key::F5,
        K::F6 => Key::F6,
        K::F7 => Key::F7,
        K::F8 => Key::F8,
        K::F9 => Key::F9,
        K::F10 => Key::F10,
        K::F11 => Key::F11,
        K::F12 => Key::F12,
        K::Backslash | K::IntlBackslash => Unicode('\\'),
        K::Slash => Unicode('/'),
        K::Minus => Unicode('-'),
        K::Equal => Unicode('='),
        _ => {
            let name = format!("{k:?}");
            let s = name
                .strip_prefix("Key")
                .or_else(|| name.strip_prefix("Digit"))?;
            if s.len() != 1 {
                return None;
            }
            Unicode(s.chars().next()?.to_ascii_lowercase())
        }
    })
}
#[cfg(target_os = "macos")]
fn grab_cursor(win: &Window) -> Result<()> {
    use core_graphics::{display::CGDisplay, geometry::CGPoint};

    let scale = win.scale_factor();
    let origin = win.inner_position()?.to_logical::<f64>(scale);
    let size = win.inner_size().to_logical::<f64>(scale);
    // winit 的 set_cursor_position 会重新关联鼠标。先锁定，再直接定位到窗口内。
    win.set_cursor_grab(CursorGrabMode::Locked)?;
    if let Err(code) = CGDisplay::warp_mouse_cursor_position(CGPoint::new(
        origin.x + size.width / 2.,
        origin.y + size.height / 2.,
    )) {
        let _ = win.set_cursor_grab(CursorGrabMode::None);
        anyhow::bail!("无法将指针移入控制窗口，Core Graphics 错误 {code}");
    }
    Ok(())
}

#[cfg(windows)]
fn grab_cursor(win: &Window) -> Result<()> {
    let size = win.inner_size();
    win.set_cursor_position(winit::dpi::PhysicalPosition::new(
        size.width / 2,
        size.height / 2,
    ))?;
    win.set_cursor_grab(CursorGrabMode::Locked)
        .or_else(|_| win.set_cursor_grab(CursorGrabMode::Confined))?;
    Ok(())
}

fn grab(win: &Window, managed: bool) -> bool {
    if let Err(error) = grab_cursor(win) {
        eprintln!("无法捕获本机指针：{error:#}");
        if managed {
            win.set_visible(false);
            println!("capture_failed");
        }
        return false;
    }
    win.set_cursor_visible(false);
    win.set_title("MacWin · 正在控制 · Esc 返回");
    true
}

#[allow(deprecated)]
pub fn control(
    mut lane: Lane,
    side: Option<bool>,
    managed: bool,
    flags: u8,
    _mapping: crate::pair::Mapping,
    recent_reconnect: bool,
) -> Result<()> {
    let notify_end = flags & crate::pair::CONTROL_END != 0;
    let heartbeat = flags & crate::pair::INPUT_HEARTBEAT != 0;
    let remote = (lane.number()? as i32, lane.number()? as i32);
    anyhow::ensure!(remote.0 >= 32 && remote.1 >= 32);
    let monitor = if heartbeat {
        let mut replies = lane.reader()?;
        Some(std::thread::spawn(move || {
            for n in 1.. {
                if read_ack(&mut replies, n).is_err() {
                    break;
                }
                println!("input_alive");
            }
        }))
    } else {
        None
    };
    #[cfg(target_os = "macos")]
    if managed && let Some(right) = side {
        return macos::control(
            lane,
            right,
            remote,
            notify_end,
            monitor,
            _mapping,
            recent_reconnect,
        );
    }
    let mut auto = if let Some(right) = side {
        #[cfg(target_os = "macos")]
        let mouse = Pointer::new()?;
        #[cfg(windows)]
        let mouse = Enigo::new(&Default::default())?;
        let local = mouse.main_display()?;
        anyhow::ensure!(local.0 >= 32 && local.1 >= 32);
        let mut edge = Edge::new(right, local, remote);
        if recent_reconnect && managed {
            edge.arm_for_reconnect();
        }
        Some((mouse, edge))
    } else {
        None
    };
    let events = EventLoop::new()?;
    let idle = match side {
        Some(true) => "MacWin · 右侧跨屏 · F8 手动",
        Some(false) => "MacWin · 左侧跨屏 · F8 手动",
        None => "MacWin · F8 开始控制",
    };
    let win = events.create_window(
        Window::default_attributes()
            .with_visible(!managed)
            .with_title(idle)
            .with_inner_size(winit::dpi::LogicalSize::new(350, 64)),
    )?;
    let mut active_since = None;
    let mut pending = 0f32;
    let mut requested = None;
    let mut pressed = PressedInputs {
        notify_end,
        ..Default::default()
    };
    let mut next_ping = Instant::now();
    events.run(move |event, target| {
        if heartbeat && matches!(event, Event::AboutToWait) {
            if monitor
                .as_ref()
                .is_some_and(std::thread::JoinHandle::is_finished)
            {
                println!("input_lost");
                target.exit();
                return;
            }
            let now = Instant::now();
            if now >= next_ping {
                if lane.write_blob(&[]).is_err() {
                    target.exit();
                    return;
                }
                next_ping = now + INTERVAL;
            }
            target.set_control_flow(winit::event_loop::ControlFlow::WaitUntil(next_ping));
        }
        let active = active_since.is_some();
        let dir = |state| {
            if state == ElementState::Pressed {
                Press
            } else {
                Release
            }
        };
        let token = match event {
            Event::AboutToWait if !active && auto.is_some() => {
                let (mouse, edge) = auto.as_mut().unwrap();
                let now = Instant::now();
                target.set_control_flow(winit::event_loop::ControlFlow::WaitUntil(
                    now + Duration::from_millis(8),
                ));
                let Ok(point) = mouse.location() else { return };
                if requested.is_none() && edge.ready(point, now) {
                    if managed {
                        win.set_visible(true);
                    }
                    win.set_minimized(false);
                    win.focus_window();
                    requested = Some((now, point.1));
                }
                let Some((start, y)) = requested else { return };
                if now.duration_since(start) > Duration::from_millis(350) {
                    requested = None;
                    edge.enter(y);
                    if managed {
                        win.set_visible(false);
                        println!("focus_failed");
                    }
                    return;
                }
                if !win.has_focus() {
                    return;
                }
                requested = None;
                let (x, y) = edge.enter(y);
                if !grab(&win, managed) {
                    return;
                }
                active_since = Some(Instant::now());
                if !heartbeat {
                    target.set_control_flow(winit::event_loop::ControlFlow::Wait);
                }
                Some(Token::MoveMouse(x, y, Coordinate::Abs))
            }
            Event::WindowEvent { event, .. } => match event {
                WindowEvent::CloseRequested if managed => {
                    requested = None;
                    if !active {
                        win.set_visible(false);
                        return;
                    }
                    None
                }
                WindowEvent::CloseRequested => {
                    let _ = pressed.send(&mut lane, None);
                    target.exit();
                    return;
                }
                WindowEvent::KeyboardInput {
                    event:
                        KeyEvent {
                            physical_key: PhysicalKey::Code(K::F8),
                            state: ElementState::Pressed,
                            repeat: false,
                            ..
                        },
                    ..
                } if !active => {
                    requested = None;
                    if !grab(&win, managed) {
                        return;
                    }
                    active_since = Some(Instant::now());
                    if let Some((mouse, edge)) = &mut auto {
                        let (x, y) = edge.enter(mouse.location().unwrap_or_default().1);
                        Some(Token::MoveMouse(x, y, Coordinate::Abs))
                    } else {
                        return;
                    }
                }
                WindowEvent::Focused(false) if active && !win.has_focus() => None,
                WindowEvent::KeyboardInput {
                    event:
                        KeyEvent {
                            physical_key: PhysicalKey::Code(K::Escape),
                            ..
                        },
                    ..
                } if active => None,
                WindowEvent::KeyboardInput {
                    event:
                        KeyEvent {
                            physical_key: PhysicalKey::Code(k),
                            state,
                            ..
                        },
                    is_synthetic: false,
                    ..
                } if active => {
                    let Some(key) = map(k) else { return };
                    Some(Token::Key(key, dir(state)))
                }
                WindowEvent::MouseInput { button, state, .. } if active => Some(Token::Button(
                    match button {
                        MouseButton::Left => Button::Left,
                        MouseButton::Right => Button::Right,
                        MouseButton::Middle => Button::Middle,
                        _ => return,
                    },
                    dir(state),
                )),
                WindowEvent::MouseWheel { delta, .. } if active => {
                    let y = match delta {
                        MouseScrollDelta::LineDelta(_, y) => y,
                        MouseScrollDelta::PixelDelta(p) => p.y as f32 / 30.,
                    };
                    pending += y;
                    let n = pending as i32;
                    pending -= n as f32;
                    if n == 0 {
                        return;
                    }
                    Some(Token::Scroll(-n, Axis::Vertical))
                }
                _ => return,
            },

            Event::DeviceEvent {
                event: DeviceEvent::MouseMotion { delta: (dx, dy) },
                ..
            } if active => {
                if let Some((_, edge)) = &mut auto {
                    // macOS 切换窗口并定位指针时，排队的反向位移可能立即越过共享边缘。
                    // 短暂限制返回判定，其他移动、点击和 Esc 仍即刻处理。
                    let can_return = !cfg!(target_os = "macos")
                        || active_since.unwrap().elapsed() >= Duration::from_millis(32);
                    edge.motion(dx, dy, can_return)
                        .map(|(x, y)| Token::MoveMouse(x, y, Coordinate::Abs))
                } else {
                    Some(Token::MoveMouse(
                        dx.round() as i32,
                        dy.round() as i32,
                        Coordinate::Rel,
                    ))
                }
            }
            _ => return,
        };
        if token.is_none() {
            active_since = None;
            pending = 0.;
            let _ = win.set_cursor_grab(CursorGrabMode::None);
            win.set_cursor_visible(true);
            win.set_title(idle);
            if managed {
                win.set_visible(false);
            }
            if let Some((mouse, edge)) = &mut auto {
                let (x, y) = edge.home();
                #[cfg(windows)]
                let _ = mouse.move_mouse(x, y, Coordinate::Abs);
                #[cfg(target_os = "macos")]
                mouse.home(x, y);
            }
        }
        if pressed.send(&mut lane, token).is_err() {
            target.exit()
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heartbeat_preserves_order_and_detects_silent_peer() -> Result<()> {
        use std::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let t =
            std::thread::spawn(move || Lane::open(listener.accept()?.0, &[7; 32], false, b"input"));
        let mut tx = Lane::open(TcpStream::connect(addr)?, &[7; 32], true, b"input")?;
        let mut rx = t.join().unwrap()?;
        rx.timeout(Duration::from_secs(3))?;
        rx.put(1920)?;
        rx.put(1080)?;
        assert_eq!((tx.number()?, tx.number()?), (1920, 1080));
        let mut ack = tx.reader()?;
        ack.timeout(Duration::from_secs(2))?;
        let mut seq = 0;
        for n in 1..=3 {
            tx.write_blob(b"null")?;
            tx.write_blob(&[])?;
            assert_eq!(next_input(&mut rx, true, &mut seq)?.unwrap(), b"null");
            assert!(next_input(&mut rx, true, &mut seq)?.is_none());
            read_ack(&mut ack, n)?;
        }
        tx.write_blob(&[])?;
        ack.timeout(Duration::from_millis(150))?;
        assert!(read_ack(&mut ack, 4).is_err());
        Ok(())
    }

    #[test]
    fn only_negotiated_receivers_get_end_marker() -> Result<()> {
        use std::net::{TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let t =
            std::thread::spawn(move || Lane::open(listener.accept()?.0, &[7; 32], false, b"input"));
        let mut tx = Lane::open(TcpStream::connect(addr)?, &[7; 32], true, b"input")?;
        let mut rx = t.join().unwrap()?;
        rx.timeout(Duration::from_secs(3))?;
        for notify_end in [false, true] {
            let mut pressed = PressedInputs {
                notify_end,
                ..Default::default()
            };
            pressed.send(&mut tx, None)?;
            tx.write_blob(b"next")?;
            if notify_end {
                assert_eq!(rx.blob(512)?, b"null");
            }
            assert_eq!(rx.blob(512)?, b"next");
        }
        Ok(())
    }

    #[test]
    fn control_return_releases_only_inputs_that_were_pressed() -> Result<()> {
        let mut pressed = PressedInputs::default();
        let mut events = Vec::new();
        for token in [
            None,
            Some(Token::Button(Button::Right, Release)),
            Some(Token::Button(Button::Right, Press)),
            Some(Token::Button(Button::Right, Release)),
            Some(Token::Key(Key::Control, Press)),
            Some(Token::Key(Key::Control, Press)),
            Some(Token::Button(Button::Left, Press)),
            None,
            None,
        ] {
            pressed.dispatch(token, |token| {
                events.push(serde_json::to_value(token)?);
                Ok(())
            })?;
        }
        assert_eq!(
            events,
            serde_json::json!([
                {"Button": ["Right", "Press"]},
                {"Button": ["Right", "Release"]},
                {"Key": ["Control", "Press"]},
                {"Key": ["Control", "Press"]},
                {"Button": ["Left", "Press"]},
                {"Button": ["Left", "Release"]},
                {"Key": ["Control", "Release"]}
            ])
            .as_array()
            .unwrap()
            .as_slice()
        );
        Ok(())
    }
}
