use super::Lane;
use anyhow::Result;
use enigo::{
    Axis, Button, Coordinate,
    Direction::*,
    Enigo, Key,
    agent::{Agent, Token},
};
use winit::{
    event::*,
    event_loop::EventLoop,
    keyboard::{KeyCode as K, PhysicalKey},
    window::{CursorGrabMode, Window},
};

pub fn accept(mut lane: Lane) -> Result<()> {
    eprintln!("已允许配对电脑控制本机，Ctrl+C 停止");
    let mut sink = Enigo::new(&Default::default())?;
    loop {
        let bytes = lane.blob(512)?;
        let event: Option<Token> = serde_json::from_slice(&bytes)?;
        if let Some(t) = event {
            sink.execute(&t)?
        } else {
            for b in [Button::Left, Button::Right, Button::Middle] {
                sink.execute(&Token::Button(b, Release))?;
            }
            drop(sink);
            sink = Enigo::new(&Default::default())?;
        }
    }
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
        K::ControlLeft | K::ControlRight | K::SuperLeft | K::SuperRight => {
            if cfg!(windows) {
                Meta
            } else {
                Control
            }
        }
        K::Comma => Unicode(','),
        K::Period => Unicode('.'),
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
#[allow(deprecated)]
pub fn control(mut lane: Lane) -> Result<()> {
    let events = EventLoop::new()?;
    let idle = "MacWin · F8 开始控制";
    let win = events.create_window(
        Window::default_attributes()
            .with_title(idle)
            .with_inner_size(winit::dpi::LogicalSize::new(350, 64)),
    )?;
    let mut active = false;
    let mut pending = 0f32;
    events.run(move |event, target| {
        let dir = |state| {
            if state == ElementState::Pressed {
                Press
            } else {
                Release
            }
        };
        let token = match event {
            Event::WindowEvent { event, .. } => match event {
                WindowEvent::CloseRequested => {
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
                    if win
                        .set_cursor_grab(CursorGrabMode::Locked)
                        .or_else(|_| win.set_cursor_grab(CursorGrabMode::Confined))
                        .is_err()
                    {
                        eprintln!("无法锁定指针");
                        return;
                    }
                    win.set_cursor_visible(false);
                    active = true;
                    win.set_title("MacWin · 正在控制 · Esc 返回");
                    return;
                }
                WindowEvent::Focused(false)
                | WindowEvent::KeyboardInput {
                    event:
                        KeyEvent {
                            physical_key: PhysicalKey::Code(K::Escape),
                            ..
                        },
                    ..
                } if active => {
                    active = false;
                    let _ = win.set_cursor_grab(CursorGrabMode::None);
                    win.set_cursor_visible(true);
                    win.set_title(idle);
                    None
                }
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
                event: DeviceEvent::MouseMotion { delta: (x, y) },
                ..
            } if active => Some(Token::MoveMouse(
                x.round() as i32,
                y.round() as i32,
                Coordinate::Rel,
            )),
            _ => return,
        };
        if lane
            .write_blob(&serde_json::to_vec(&token).unwrap())
            .is_err()
        {
            target.exit()
        }
    })?;
    Ok(())
}
