#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
mod clip;
mod edge;
mod input;
mod network;
mod pair;
#[cfg(target_os = "macos")]
mod permissions;
#[cfg(all(windows, feature = "prelogin-service"))]
mod prelogin;
mod ui;
mod update;
mod wire;
use anyhow::{Context, Result, ensure};
use std::{
    env,
    net::{Ipv4Addr, TcpListener, TcpStream},
    thread,
};
use wire::Lane;

fn main() -> Result<()> {
    // Both the UI and its --session child must outlive ordinary applications.
    // 0x100 is the last application level. Never veto shutdown.
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::Threading::SetProcessShutdownParameters(0x100, 0);
    }
    let a: Vec<_> = env::args().collect();
    #[cfg(all(windows, feature = "prelogin-service"))]
    if a.len() == 2 {
        match a[1].as_str() {
            "--prelogin-service" => return prelogin::dispatch(),
            "--prelogin-worker" => {
                // Do not report parsed input data or secret configuration in an error.
                return prelogin::worker().map_err(|_| anyhow::anyhow!("登录前工作进程结束"));
            }
            _ => {}
        }
    }
    if a.len() == 1 || a[1].starts_with("-psn_") {
        return ui::open();
    }
    if a[1] == "--apply-update" && a.len() == 3 {
        return update::apply(std::path::Path::new(&a[2]));
    }
    if a.len() == 3 && a[1] == "--updated-from" {
        update::clean_previous(std::path::PathBuf::from(&a[2]));
        return ui::open();
    }
    if a[1] == "--session" {
        #[cfg(target_os = "macos")]
        {
            use objc2::MainThreadMarker;
            use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
            let main = MainThreadMarker::new().context("后台会话必须从主线程启动")?;
            let worker = NSApplication::sharedApplication(main);
            if !worker.setActivationPolicy(NSApplicationActivationPolicy::Prohibited) {
                eprintln!("macOS 未能隐藏后台会话的 Dock 图标");
            }
        }
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let (c, flags, recent_reconnect): (pair::Config, u8, bool) = serde_json::from_str(&line)?;
        let peer = c.peer.context("未配对")?;
        // 配置走匿名管道，父进程退出时立即结束共享。
        thread::spawn(|| {
            let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            std::process::exit(0)
        });
        return session(
            c.client,
            peer.ip,
            Some(c.right),
            peer.key,
            flags,
            true,
            c.mapping,
            recent_reconnect,
        );
    }
    if a.get(1).map(String::as_str) == Some("key") {
        let mut key = [0; 32];
        getrandom::fill(&mut key).map_err(|e| anyhow::anyhow!("{e}"))?;
        println!("{}", hex::encode(key));
        return Ok(());
    }
    ensure!(
        matches!(a.len(), 3 | 4),
        "macwin key | macwin listen|connect 对方IPv4 [--input|--right|--left]"
    );
    let client = match a[1].as_str() {
        "connect" => true,
        "listen" => false,
        _ => anyhow::bail!("使用 listen 或 connect"),
    };
    let peer: Ipv4Addr = a[2].parse()?;
    ensure!(peer.is_private() || peer.is_loopback(), "仅允许局域网 IPv4");
    let control = a.len() == 4;
    let side = match a.get(3).map(String::as_str) {
        None | Some("--input") => None,
        Some("--right") if client => Some(true),
        Some("--left") if client => Some(false),
        _ => anyhow::bail!("listen 只需加 --input，connect 可选 --right 或 --left"),
    };
    let mut key = [0; 32];
    hex::decode_to_slice(
        env::var("MACWIN_KEY").context("请设置 MACWIN_KEY")?.trim(),
        &mut key,
    )?;
    session(
        client,
        peer,
        side,
        key,
        6 | control as u8,
        false,
        pair::Mapping {
            command: pair::CommandMode::Windows,
            ..Default::default()
        },
        false,
    )
}
fn session(
    client: bool,
    peer: Ipv4Addr,
    side: Option<bool>,
    key: [u8; 32],
    flags: u8,
    managed: bool,
    mapping: pair::Mapping,
    recent_reconnect: bool,
) -> Result<()> {
    let control = flags & 1 != 0;
    let listener = if client {
        None
    } else {
        Some(TcpListener::bind(("0.0.0.0", 47831))?)
    };
    if managed && !client {
        println!("ready");
    }
    let mut session = vec![0, control as u8, 2];
    let mut lanes = Vec::new();
    for id in 0..(2 + control as u8) {
        let socket = if let Some(l) = &listener {
            loop {
                let (s, addr) = l.accept()?;
                if addr.ip() == peer {
                    break s;
                }
            }
        } else {
            TcpStream::connect_timeout(&(peer, 47831).into(), std::time::Duration::from_secs(4))?
        };
        session[0] = id;
        let mut lane = Lane::open(socket, &key, client, &session)?;
        if id == 0 {
            let mut tag = [0; 16];
            if client {
                getrandom::fill(&mut tag).map_err(|e| anyhow::anyhow!("{e}"))?;
                lane.send(&tag)?
            } else {
                lane.read(&mut tag)?
            }
            session.extend(tag);
        }
        lanes.push(lane);
    }
    drop(listener);
    if managed {
        println!("online");
    }
    let fast = lanes.remove(0);
    let bulk = lanes.remove(0);
    if let Some(input) = lanes.pop() {
        thread::spawn(move || {
            if let Err(e) = clip::run(fast, bulk, flags) {
                eprintln!("{e:#}");
                std::process::exit(1)
            }
        });
        if flags & pair::INPUT_HEARTBEAT != 0 {
            input.timeout(std::time::Duration::from_secs(5))?;
        }
        if client {
            input::control(input, side, managed, flags, mapping, recent_reconnect)
        } else {
            input::accept(input, flags)
        }
    } else {
        clip::run(fast, bulk, flags)
    }
}
