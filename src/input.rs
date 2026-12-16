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

pub fn accept(mut lane: Lane) -> Result<()> {
    eprintln!("已允许配对电脑控制本机，Ctrl+C 停止");
    let mut sink = Enigo::new(&Default::default())?;
    let (w, h) = sink.main_display()?;
    lane.put(w as u64)?;
    lane.put(h as u64)?;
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
fn grab(win: &Window) -> bool {
    // 先将指针放到控制窗口内，避免在原应用上触发点击。
    let size = win.inner_size();
    if win
        .set_cursor_position(winit::dpi::PhysicalPosition::new(
            size.width / 2,
            size.height / 2,
        ))
        .is_err()
    {
        return false;
    }
    if win
        .set_cursor_grab(CursorGrabMode::Locked)
        .or_else(|_| win.set_cursor_grab(CursorGrabMode::Confined))
        .is_err()
    {
        return false;
    }
    win.set_cursor_visible(false);
    win.set_title("MacWin · 正在控制 · Esc 返回");
    true
}

#[allow(deprecated)]
pub fn control(mut lane: Lane, side: Option<bool>) -> Result<()> {
    let remote = (lane.number()? as i32, lane.number()? as i32);
    anyhow::ensure!(remote.0 >= 32 && remote.1 >= 32);
    let mut auto = if let Some(right) = side {
        let mouse = Enigo::new(&Default::default())?;
        let local = mouse.main_display()?;
        anyhow::ensure!(local.0 >= 32 && local.1 >= 32);
        Some((mouse, Edge::new(right, local, remote)))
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
            .with_title(idle)
            .with_inner_size(winit::dpi::LogicalSize::new(350, 64)),
    )?;
    let mut active = false;
    let mut pending = 0f32;
    let mut requested = None;
    events.run(move |event, target| {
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
                    win.set_minimized(false);
                    win.focus_window();
                    requested = Some((now, point.1));
                }
                let Some((start, y)) = requested else { return };
                if now.duration_since(start) > Duration::from_millis(350) {
                    requested = None;
                    edge.enter(y);
                    return;
                }
                if !win.has_focus() {
                    return;
                }
                requested = None;
                let (x, y) = edge.enter(y);
                if !grab(&win) {
                    return;
                }
                active = true;
                target.set_control_flow(winit::event_loop::ControlFlow::Wait);
                Some(Token::MoveMouse(x, y, Coordinate::Abs))
            }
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
                    requested = None;
                    if !grab(&win) {
                        return;
                    }
                    active = true;
                    if let Some((mouse, edge)) = &mut auto {
                        let (x, y) = edge.enter(mouse.location().unwrap_or_default().1);
                        Some(Token::MoveMouse(x, y, Coordinate::Abs))
                    } else {
                        return;
                    }
                }
                WindowEvent::Focused(false)
                | WindowEvent::KeyboardInput {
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
                    edge.motion(dx, dy)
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
            active = false;
            pending = 0.;
            let _ = win.set_cursor_grab(CursorGrabMode::None);
            win.set_cursor_visible(true);
            win.set_title(idle);
            if let Some((mouse, edge)) = &mut auto {
                let (x, y) = edge.home();
                let _ = mouse.move_mouse(x, y, Coordinate::Abs);
            }
        }
        if lane
            .write_blob(&serde_json::to_vec(&token).unwrap())
            .is_err()
        {
            target.exit()
        }
    })?;
    Ok(())
}
