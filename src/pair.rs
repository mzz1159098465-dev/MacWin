// 首次连接只在两端核对握手摘要之后才交换持久密钥。
use crate::wire::Lane;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, TcpStream},
    path::Path,
    time::Duration,
};

#[derive(Clone, Serialize, Deserialize)]
pub struct Peer {
    pub id: [u8; 16],
    pub key: [u8; 32],
    pub ip: Ipv4Addr,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandMode {
    Windows,
    #[default]
    CopyPaste,
    Control,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SideButtons {
    #[default]
    Ignore,
    CopyPaste,
    PasteCopy,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Mapping {
    pub command: CommandMode,
    pub buttons: SideButtons,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Config {
    pub id: [u8; 16],
    pub peer: Option<Peer>,
    pub client: bool,
    pub right: bool,
    pub auto: bool,
    pub input: bool,
    #[serde(default)]
    pub mapping: Mapping,
    pub clip: bool,
    pub files: bool,
}
fn random<const N: usize>() -> Result<[u8; N]> {
    let mut k = [0; N];
    getrandom::fill(&mut k).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(k)
}
impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        if path.try_exists()? {
            return Ok(serde_json::from_slice(&fs::read(path)?)?);
        }
        let c = Self {
            id: random()?,
            peer: None,
            client: false,
            right: true,
            auto: true,
            input: true,
            mapping: Mapping::default(),
            clip: true,
            files: true,
        };
        c.save(path)?;
        Ok(c)
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        let parent = path.parent().context("无配置目录")?;
        fs::create_dir_all(parent)?;
        let mut f = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&mut f, self)?;
        f.as_file().sync_all()?;
        f.persist(path)?;
        Ok(())
    }
    pub fn flags(&self) -> u8 {
        (if self.input {
            1 | CONTROL_END | INPUT_HEARTBEAT
        } else {
            0
        }) | ((self.clip as u8) << 1)
            | ((self.files as u8) << 2)
    }
}

pub fn pair(
    mut sock: TcpStream,
    client: bool,
    id: [u8; 16],
    confirm: impl FnOnce(String) -> bool,
) -> Result<Peer> {
    let std::net::IpAddr::V4(ip) = sock.peer_addr()?.ip() else {
        anyhow::bail!("需要 IPv4")
    };
    sock.set_nodelay(true)?;
    sock.set_read_timeout(Some(Duration::from_secs(6)))?;
    sock.set_write_timeout(Some(Duration::from_secs(5)))?;
    let builder =
        snow::Builder::new("Noise_NN_25519_ChaChaPoly_BLAKE2s".parse()?).prologue(b"MacWin/pair/3");
    let mut h = if client {
        builder.build_initiator()?
    } else {
        builder.build_responder()?
    };
    let mut remote = [0; 16];
    let mut b = [0; 128];
    for send in [client, !client] {
        if send {
            let n = h.write_message(&id, &mut b)?;
            sock.write_all(&(n as u16).to_be_bytes())?;
            sock.write_all(&b[..n])?;
        } else {
            let mut len = [0; 2];
            sock.read_exact(&mut len)?;
            let n = u16::from_be_bytes(len) as usize;
            ensure!(n <= b.len());
            sock.read_exact(&mut b[..n])?;
            ensure!(h.read_message(&b[..n], &mut remote)? == 16);
        }
    }
    ensure!(id != remote, "请勿连接本机");
    let code = hex::encode_upper(&h.get_handshake_hash()[..6]);
    let mut state = h.into_transport_mode()?;
    sock.set_read_timeout(Some(Duration::from_secs(95)))?;
    ensure!(
        confirm(format!("{}  {}  {}", &code[..4], &code[4..8], &code[8..])),
        "已取消配对"
    );
    let mut key = random::<32>()?;
    for send in [client, !client] {
        if send {
            let n = state.write_message(&key, &mut b)?;
            sock.write_all(&b[..n])?
        } else {
            sock.read_exact(&mut b[..48])?;
            let mut k = [0; 32];
            ensure!(state.read_message(&b[..48], &mut k)? == 32);
            if client { ensure!(k == key) } else { key = k }
        }
    }
    Ok(Peer {
        id: remote,
        ip,
        key,
    })
}

// 只有已配对端能建立控制连接，双方开关取交集。
// 仅双方都支持时才发送跨屏结束标记，旧版只协商低三位。
pub const CONTROL_END: u8 = 8;
/// 双方都支持时，在键鼠流中按顺序确认已处理的事件。
pub const INPUT_HEARTBEAT: u8 = 16;

pub fn authenticate(sock: TcpStream, c: &Config) -> Result<(Lane, u8)> {
    let mut l = Lane::open(
        sock,
        &c.peer.as_ref().context("未配对")?.key,
        c.client,
        b"MacWin/control/3",
    )?;
    l.timeout(Duration::from_secs(8))?;
    l.put(c.flags() as u64)?;
    let flags = c.flags() & l.number()? as u8;
    ensure!(flags != 0, "双方没有共同开启的共享项");
    Ok((l, flags))
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, thread};
    fn sockets() -> (TcpStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        (a, l.accept().unwrap().0)
    }
    #[test]
    fn pair_save_reconnect() -> Result<()> {
        let d = tempfile::tempdir()?;
        let path = d.path().join("a");
        let mut a = Config::load(&path)?;
        let mut b = Config::load(&d.path().join("b"))?;
        a.client = true;
        a.files = false;
        let (x, y) = sockets();
        let (tx, rx) = std::sync::mpsc::channel();
        let t = thread::spawn(move || pair(x, true, a.id, |s| tx.send(s).is_ok()));
        b.peer = Some(pair(y, false, b.id, |s| rx.recv().unwrap() == s)?);
        a.peer = Some(t.join().unwrap().context("confirm")?);
        a.save(&path)?;
        for _ in 0..2 {
            let a = Config::load(&path)?;
            let (x, y) = sockets();
            let t = thread::spawn(move || authenticate(x, &a));
            let (mut l, f) = authenticate(y, &b).context("auth")?;
            let (mut r, g) = t.join().unwrap()?;
            ensure!(f == (3 | CONTROL_END | INPUT_HEARTBEAT) && f == g);
            l.put(123)?;
            ensure!(r.number()? == 123);
        }
        Ok(())
    }
    #[test]
    fn reject_pair() {
        let (x, y) = sockets();
        let t = thread::spawn(move || pair(x, true, [1; 16], |_| true));
        assert!(pair(y, false, [2; 16], |_| false).is_err());
        assert!(t.join().unwrap().is_err())
    }
}

#[test]
fn mapping_migrates_and_persists() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("device.json");
    let cfg = Config::load(&path)?;
    let mut old = serde_json::to_value(&cfg)?;
    old.as_object_mut().unwrap().remove("mapping");
    fs::write(&path, serde_json::to_vec(&old)?)?;
    let mut migrated = Config::load(&path)?;
    assert_eq!(migrated.id, cfg.id);
    assert_eq!(migrated.mapping.command, CommandMode::CopyPaste);
    migrated.mapping.buttons = SideButtons::PasteCopy;
    migrated.mapping.command = CommandMode::Control;
    migrated.save(&path)?;
    assert_eq!(Config::load(&path)?.mapping, migrated.mapping);
    Ok(())
}
