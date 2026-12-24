use crate::pair::{self, Config};
use anyhow::{Context, Result, ensure};
use if_addrs::IfAddr;
use std::{
    io::{BufRead, BufReader, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{self, Sender},
    },
    thread,
    time::{Duration, Instant},
};
const PORT: u16 = 47832;
pub type Shared = Arc<Mutex<State>>;
pub struct Device {
    pub ip: Ipv4Addr,
    pub name: String,
    id: [u8; 16],
    seen: Instant,
}
pub struct State {
    pub cfg: Config,
    pub path: PathBuf,
    pub devices: Vec<Device>,
    pub local: String,
    pub status: String,
    pub online: bool,
    pub input_pending: bool,
    #[cfg(target_os = "macos")]
    pub input_permission_blocked: bool,
    pub active: bool,
    pub ip: String,
    pub generation: u64,
    pub prompt: Option<(String, Sender<bool>)>,
    pub error: String,
}
impl State {
    pub fn save(&mut self) {
        if let Err(e) = self.cfg.save(&self.path) {
            self.error = format!("设置保存失败 {e}")
        }
    }
    pub fn change(&mut self, active: bool) {
        self.generation += 1;
        self.online = false;
        #[cfg(target_os = "macos")]
        {
            self.input_permission_blocked = false;
        }
        self.active = active;
        self.prompt.take();
        self.status = if !active {
            "已断开"
        } else if self.cfg.client {
            "正在连接"
        } else {
            "等待主控端"
        }
        .into();
        self.error.clear();
        self.save();
    }
}
pub fn lan(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_link_local()
}
fn packet(data: &[u8], own: [u8; 16]) -> Option<([u8; 16], String)> {
    let data = data.strip_prefix(b"MW03")?;
    let id = data.get(..16)?.try_into().ok()?;
    let name = std::str::from_utf8(&data[16..]).ok()?;
    if id == own || name.is_empty() || name.len() > 160 || name.chars().any(char::is_control) {
        return None;
    }
    Some((id, name.to_string()))
}
fn discover(s: Shared) -> Result<()> {
    let udp = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, PORT))?;
    udp.set_broadcast(true)?;
    udp.set_read_timeout(Some(Duration::from_millis(800)))?;
    let own = s.lock().unwrap().cfg.id;
    let mut msg = b"MW03".to_vec();
    msg.extend(own);
    let name = hostname::get()
        .unwrap_or_default()
        .to_string_lossy()
        .chars()
        .take(30)
        .collect::<String>();
    msg.extend(format!("{} · {}", name, std::env::consts::OS).as_bytes());
    let mut last = None;
    let mut buf = [0; 256];
    loop {
        if last.is_none_or(|t: Instant| t.elapsed() >= Duration::from_secs(2)) {
            let mut ips = vec![];
            for iface in if_addrs::get_if_addrs().unwrap_or_default() {
                if let IfAddr::V4(a) = iface.addr
                    && lan(a.ip)
                {
                    ips.push(a.ip.to_string());
                    if let Some(b) = a.broadcast {
                        let _ = udp.send_to(&msg, (b, PORT));
                    }
                }
            }
            let mut st = s.lock().unwrap();
            st.local = ips.join("  ");
            st.devices
                .retain(|d| d.seen.elapsed() < Duration::from_secs(9));
            last = Some(Instant::now());
        }
        if let Ok((n, SocketAddr::V4(addr))) = udp.recv_from(&mut buf)
            && lan(*addr.ip())
            && let Some((id, name)) = packet(&buf[..n], own)
        {
            let mut st = s.lock().unwrap();
            let ip = *addr.ip();
            if let Some(d) = st.devices.iter_mut().find(|d| d.ip == ip) {
                *d = Device {
                    ip,
                    name,
                    id,
                    seen: Instant::now(),
                }
            } else if st.devices.len() < 64 {
                st.devices.push(Device {
                    ip,
                    name,
                    id,
                    seen: Instant::now(),
                })
            }
        }
    }
}
// Short retry only for the same, previously live authenticated pairing. No
// changes to authentication, and no rapid unbounded retries for offline peers.
#[derive(Default)]
struct ReconnectPace(Option<(u64, Instant)>);
impl ReconnectPace {
    fn arm(&mut self, g: u64, now: Instant) {
        self.0 = Some((g, now + Duration::from_secs(4)));
    }
    fn fast(&self, g: u64, now: Instant) -> bool {
        self.0
            .is_some_and(|(generation, until)| generation == g && now < until)
    }
    fn delay(&self, g: u64, now: Instant) -> Duration {
        if self.fast(g, now) {
            Duration::from_millis(150)
        } else {
            Duration::from_millis(2250)
        }
    }
}
#[test]
fn reconnect_burst_is_bounded_and_scoped_to_same_generation() {
    let now = Instant::now();
    let mut p = ReconnectPace::default();
    assert_eq!(p.delay(4, now), Duration::from_millis(2250));
    p.arm(4, now);
    assert_eq!(
        p.delay(4, now + Duration::from_secs(3)),
        Duration::from_millis(150)
    );
    assert_eq!(
        p.delay(4, now + Duration::from_secs(4)),
        Duration::from_millis(2250)
    );
    assert_eq!(p.delay(5, now), Duration::from_millis(2250));
}
pub fn start(s: Shared, ctx: eframe::egui::Context) {
    let other = s.clone();
    thread::spawn(move || {
        if let Err(e) = discover(other.clone()) {
            other.lock().unwrap().error = format!("发现不可用，请手填 IP  {e}")
        }
    });
    thread::spawn(move || {
        let mut last = None;
        let mut pace = ReconnectPace::default();
        loop {
            let (c, ip, g, active) = {
                let st = s.lock().unwrap();
                let found = st
                    .cfg
                    .peer
                    .as_ref()
                    .filter(|p| p.ip.to_string() == st.ip)
                    .and_then(|p| st.devices.iter().find(|d| d.id == p.id).map(|d| d.ip));
                (
                    st.cfg.clone(),
                    found.or_else(|| st.ip.trim().parse().ok()),
                    st.generation,
                    st.active,
                )
            };
            #[cfg(all(windows, feature = "prelogin-service"))]
            if !c.client && crate::prelogin::ordinary_receiver_paused() {
                last = None;
                let mut st = s.lock().unwrap();
                st.online = false;
                if active && c.peer.is_some() {
                    pace.arm(g, Instant::now());
                }
                st.status = "锁屏期间，仅由已授权的登录服务接管".into();
                drop(st);
                thread::sleep(Duration::from_millis(80));
                continue;
            }
            if !active {
                last = None;
                pace.0 = None;
                thread::sleep(Duration::from_millis(200));
                continue;
            }
            let fast = pace.fast(g, Instant::now());
            if let Err(e) = connect(&s, c, ip, g, &mut last, &ctx, fast) {
                let mut st = s.lock().unwrap();
                if g == st.generation {
                    if st.online && st.active && st.cfg.peer.is_some() {
                        pace.arm(g, Instant::now());
                    }
                    st.online = false;
                    if st.cfg.peer.is_none() {
                        st.status = format!("配对未完成 · {e}");
                        st.prompt = None;
                        st.active = !st.cfg.client;
                    } else {
                        st.status = if pace.fast(g, Instant::now()) {
                            "正在快速重连".into()
                        } else {
                            format!("等待重连 · {e}")
                        };
                    }
                }
                drop(st);
                #[cfg(all(windows, feature = "prelogin-service"))]
                if crate::prelogin::ordinary_receiver_paused() {
                    last = None;
                    continue;
                }
                let wait = pace.delay(g, Instant::now());
                let start = Instant::now();
                while start.elapsed() < wait {
                    if s.lock().unwrap().generation != g {
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
    });
}
fn current(s: &Shared, g: u64) -> Result<()> {
    let state = s.lock().unwrap();
    ensure!(state.generation == g, "已停止");
    #[cfg(all(windows, feature = "prelogin-service"))]
    if !state.cfg.client && crate::prelogin::ordinary_receiver_paused() {
        anyhow::bail!("已锁屏，暂停普通共享");
    }
    Ok(())
}
fn connect(
    s: &Shared,
    mut c: Config,
    ip: Option<Ipv4Addr>,
    g: u64,
    listener: &mut Option<TcpListener>,
    ctx: &eframe::egui::Context,
    recent_reconnect: bool,
) -> Result<()> {
    let (sock, ip) = if c.client {
        *listener = None;
        let ip = ip.filter(|ip| lan(*ip)).context("请输入局域网 IPv4")?;
        (
            TcpStream::connect_timeout(
                &(ip, PORT).into(),
                if recent_reconnect {
                    Duration::from_millis(500)
                } else {
                    Duration::from_secs(3)
                },
            )
            .context("对方离线或未开启接收")?,
            ip,
        )
    } else {
        if listener.is_none() {
            let l = TcpListener::bind((Ipv4Addr::UNSPECIFIED, PORT))
                .context("端口占用，请检查是否重复启动")?;
            l.set_nonblocking(true)?;
            *listener = Some(l);
        }
        let l = listener.as_ref().unwrap();
        loop {
            current(s, g)?;
            match l.accept() {
                Ok((sock, SocketAddr::V4(addr))) if lan(*addr.ip()) => {
                    sock.set_nonblocking(false)?;
                    break (sock, *addr.ip());
                }
                Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => return Err(e.into()),
                _ => thread::sleep(Duration::from_millis(150)),
            }
        }
    };
    current(s, g)?;
    if c.peer.is_none() {
        let peer = pair::pair(sock, c.client, c.id, |code| {
            let (tx, rx) = mpsc::channel();
            {
                let mut st = s.lock().unwrap();
                if st.generation != g {
                    return false;
                }
                st.prompt = Some((code, tx));
                st.status = format!("请核对来自 {ip} 的请求");
            }
            crate::ui::show(ctx);
            rx.recv_timeout(Duration::from_secs(90)).unwrap_or(false)
        })?;
        let mut st = s.lock().unwrap();
        ensure!(st.generation == g);
        st.cfg.peer = Some(peer);
        st.ip = ip.to_string();
        st.prompt = None;
        st.status = "已配对，正在连接".into();
        st.save();
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    if !c.client && c.input && !crate::permissions::accessibility_allowed() {
        // 保留剪贴板和文件通道。只在用户操作界面时请求系统授权。
        c.input = false;
        let mut state = s.lock().unwrap();
        ensure!(state.generation == g);
        state.input_permission_blocked = true;
    }
    let (mut lane, flags) =
        pair::authenticate(sock, &c).context("认证失败，请核对两端配对和共享项")?;
    current(s, g)?;
    let peer = c.peer.as_mut().unwrap();
    peer.ip = ip;
    // 每次连接使用新数据密钥，旧会话的子进程不持有长期密钥。
    if c.client {
        getrandom::fill(&mut peer.key).map_err(|e| anyhow::anyhow!("{e}"))?;
        lane.send(&peer.key)?
    } else {
        lane.read(&mut peer.key)?
    }
    if c.client {
        ensure!(lane.number()? == 1)
    }
    let mut session = Session::launch(&c, flags, recent_reconnect)?;
    if !c.client {
        session.expect("ready")?;
        lane.put(1)?
    }
    session.expect("online")?;
    let mut watch = InputWatch::new(flags, Instant::now());
    {
        let mut st = s.lock().unwrap();
        ensure!(g == st.generation);
        let mut features = vec![];
        if flags & 1 != 0 {
            features.push("键鼠")
        }
        if flags & 2 != 0 {
            features.push("剪贴板")
        }
        if flags & 4 != 0 {
            features.push("文件")
        }
        st.status = format!("共享中 · {}", features.join(" / "));
        st.input_pending = st.cfg.input && (flags & 1 == 0 || watch.is_some());
        st.online = true;
        st.ip = ip.to_string();
        if let Some(peer) = st.cfg.peer.as_mut()
            && peer.ip != ip
        {
            peer.ip = ip;
            st.save()
        }
    }
    loop {
        for _ in 0..10 {
            current(s, g)?;
            while let Ok(note) = session.rx.try_recv() {
                if let Some(watch) = &mut watch {
                    if note == "input_alive" {
                        watch.last = Instant::now();
                        let mut st = s.lock().unwrap();
                        if st.generation == g {
                            st.input_pending = false;
                        }
                        continue;
                    }
                    ensure!(note != "input_lost", "键鼠通道应答中断");
                }
                let mut st = s.lock().unwrap();
                if st.generation == g {
                    #[cfg(target_os = "macos")]
                    match note.as_str() {
                        "input_permission" => {
                            st.input_permission_blocked = true;
                            continue;
                        }
                        "input_ready" => {
                            st.input_permission_blocked = false;
                            continue;
                        }
                        _ => {}
                    }
                    st.status = match note.as_str() {
                        "received" => "已接收，可以粘贴",
                        "focus_failed" => "控制窗口未获得焦点，请移回屏幕内再尝试跨屏",
                        "capture_failed" => "无法锁定本机指针，请检查系统权限后重新跨屏",
                        "busy" => "发送繁忙，请重新复制",
                        "skipped" => "文件批次不兼容或超过限制",
                        _ => "已连接",
                    }
                    .into();
                }
            }
            if let Some(watch) = &watch {
                watch.check(Instant::now())?;
            }
            ensure!(session.child.try_wait()?.is_none(), "共享进程已停止");
            thread::sleep(Duration::from_millis(100));
        }
        lane.put(1)?;
        ensure!(lane.number()? == 1);
    }
}
// 由父进程监督。即使子进程卡在系统输入调用，控制连接仍正常，也能重建会话。
struct InputWatch {
    last: Instant,
}
impl InputWatch {
    fn new(flags: u8, now: Instant) -> Option<Self> {
        (flags & pair::INPUT_HEARTBEAT != 0).then_some(Self { last: now })
    }
    fn check(&self, now: Instant) -> Result<()> {
        ensure!(
            now.duration_since(self.last) < Duration::from_secs(6),
            "键鼠通道无响应"
        );
        Ok(())
    }
}

struct Session {
    child: Child,
    rx: mpsc::Receiver<String>,
}
impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Session {
    fn launch(c: &Config, flags: u8, recent_reconnect: bool) -> Result<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .arg("--session")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let out = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        let mut session = Self { child, rx };
        writeln!(
            session.child.stdin.as_mut().unwrap(),
            "{}",
            serde_json::to_string(&(c, flags, recent_reconnect))?
        )?;
        Ok(session)
    }
    fn expect(&self, text: &str) -> Result<()> {
        ensure!(
            self.rx
                .recv_timeout(Duration::from_secs(10))
                .context("共享进程未启动")?
                == text
        );
        Ok(())
    }
}
#[test]
fn discovery_filter() {
    let mut data = b"MW03".to_vec();
    data.extend([9; 16]);
    data.extend("Mac".as_bytes());
    assert!(packet(&data, [8; 16]).is_some());
    assert!(packet(&data, [9; 16]).is_none());
    assert!(packet(&data[..10], [1; 16]).is_none());
    assert!(lan(Ipv4Addr::new(192, 168, 1, 10)));
    assert!(!lan(Ipv4Addr::new(8, 8, 8, 8)));
}

#[test]
fn stalled_input_expires_independently_of_control() {
    let start = Instant::now();
    for flags in [2, 6, 7, 7 | pair::CONTROL_END] {
        assert!(InputWatch::new(flags, start).is_none());
    }
    let mut watch = InputWatch::new(7 | pair::INPUT_HEARTBEAT, start).unwrap();
    assert!(watch.check(start + Duration::from_secs(5)).is_ok());
    watch.last = start + Duration::from_secs(4);
    assert!(watch.check(start + Duration::from_secs(6)).is_ok());
    assert!(watch.check(start + Duration::from_secs(10)).is_err());
}
