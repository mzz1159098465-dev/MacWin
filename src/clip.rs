use crate::wire::Lane;
use anyhow::{Context, Result, ensure};
use arboard::{Clipboard, ImageData};
use std::{
    fs::File,
    io::{Read, Write},
    path::PathBuf,
    sync::mpsc::{Receiver, sync_channel},
    thread,
    time::Duration,
};
use tempfile::TempDir;

#[path = "tree.rs"]
mod tree;
const MAX: usize = 128 << 20;
const LIMIT: u64 = 8 << 30;
pub enum Clip {
    Text(String),
    Image(ImageData<'static>),
    Files(Vec<PathBuf>, Option<TempDir>),
}

#[cfg(target_os = "macos")]
fn version() -> isize {
    objc2::rc::autoreleasepool(|_| objc2_app_kit::NSPasteboard::generalPasteboard().changeCount())
}
#[cfg(windows)]
fn version() -> isize {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetClipboardSequenceNumber() -> u32;
    }
    unsafe { GetClipboardSequenceNumber() as isize }
}
fn valid(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    !name.is_empty()
        && (!stem.is_empty() || name.starts_with('.'))
        && !matches!(stem.as_str(), "CON" | "NUL" | "PRN" | "AUX")
        && !(stem.len() == 4 && stem.starts_with("COM") && stem.as_bytes()[3].is_ascii_digit())
        && !(stem.len() == 4 && stem.starts_with("LPT") && stem.as_bytes()[3].is_ascii_digit())
        && !name.ends_with([' ', '.'])
        && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        && !name.chars().any(char::is_control)
}
fn capture(c: &mut Clipboard, flags: u8) -> Result<Clip> {
    if let Ok(paths) = c.get().file_list()
        && !paths.is_empty()
    {
        ensure!(flags & 4 != 0, "未开启文件共享");
        return Ok(Clip::Files(paths, None));
    }
    ensure!(flags & 2 != 0, "未开启剪贴板");
    if let Ok(i) = c.get_image() {
        ensure!(i.bytes.len() <= MAX);
        return Ok(Clip::Image(i));
    }
    let text = c.get_text()?;
    ensure!(text.len() <= 4 << 20);
    Ok(Clip::Text(text))
}
fn send(l: &mut Lane, id: u64, item: Clip) -> Result<()> {
    match item {
        Clip::Text(s) => {
            l.put(id)?;
            l.put(0)?;
            l.write_blob(s.as_bytes())?;
        }
        Clip::Image(i) => {
            l.put(id)?;
            l.put(1)?;
            l.put(i.width as u64)?;
            l.put(i.height as u64)?;
            l.write_blob(&lz4_flex::compress(&i.bytes))?;
        }
        Clip::Files(paths, _) => match tree::Plan::build(paths) {
            Ok(plan) => {
                l.put(id)?;
                plan.send(l)?;
            }
            Err(e) => {
                eprintln!("已跳过文件批次 {e:#}");
                println!("skipped");
            }
        },
    }
    Ok(())
}
#[cfg(test)]
fn receive(l: &mut Lane) -> Result<Clip> {
    receive_allowed(l, 6)
}
fn receive_allowed(l: &mut Lane, flags: u8) -> Result<Clip> {
    let kind = l.number()?;
    ensure!(
        flags & if kind == 3 { 4 } else { 2 } != 0,
        "未授权的共享类型"
    );
    Ok(match kind {
        0 => Clip::Text(String::from_utf8(l.blob(4 << 20)?)?),
        1 => {
            let w = l.number()? as usize;
            let h = l.number()? as usize;
            ensure!(w > 0 && h > 0 && w <= 32768 && h <= 32768 && w * h * 4 <= MAX);
            let bytes = lz4_flex::decompress(&l.blob(MAX + MAX / 100 + 1024)?, w * h * 4)?;
            ensure!(bytes.len() == w * h * 4);
            Clip::Image(ImageData {
                width: w,
                height: h,
                bytes: bytes.into(),
            })
        }
        3 => tree::receive(l)?,
        _ => anyhow::bail!("未知格式"),
    })
}
fn worker(f: impl FnOnce() -> Result<()> + Send + 'static) {
    thread::spawn(move || {
        if let Err(e) = f() {
            eprintln!("连接中断，请重启两端 {e:#}");
            std::process::exit(1)
        }
    });
}
pub fn run(fast: Lane, bulk: Lane, flags: u8) -> Result<()> {
    let (tx, rx) = sync_channel(2);
    let mut jobs = Vec::new();
    for mut writer in [fast, bulk] {
        let mut reader = writer.reader()?;
        let tx = tx.clone();
        worker(move || {
            loop {
                let id = reader.number()?;
                tx.send((id, receive_allowed(&mut reader, flags)?))?;
            }
        });
        let (out, input) = sync_channel(1);
        jobs.push(out);
        worker(move || {
            loop {
                let (id, item) = input.recv()?;
                send(&mut writer, id, item)?;
            }
        });
    }
    watch(rx, flags, jobs)
}
fn watch(
    rx: Receiver<(u64, Clip)>,
    flags: u8,
    jobs: Vec<std::sync::mpsc::SyncSender<(u64, Clip)>>,
) -> Result<()> {
    if flags & 6 == 0 {
        loop {
            thread::park()
        }
    }
    let mut c = Clipboard::new()?;
    let mut seen = version();
    let mut last = 0;
    let mut seq = 0;
    let mut cache = None;
    eprintln!("剪贴板已连接，开始同步新复制的文字、图片和文件");
    loop {
        let now = version();
        if now != seen {
            seen = now;
            match capture(&mut c, flags) {
                Ok(item) if seen == version() => {
                    seq += 1;
                    let lane = matches!(item, Clip::Files(..)) as usize;
                    if jobs[lane].try_send((seq, item)).is_err() {
                        println!("busy")
                    }
                }
                Err(e) => eprintln!("跳过剪贴板 {e}"),
                _ => {}
            }
        }
        if let Ok((id, item)) = rx.recv_timeout(Duration::from_millis(16)) {
            if id <= last
                || version() != seen
                || (flags
                    & if matches!(item, Clip::Files(..)) {
                        4
                    } else {
                        2
                    })
                    == 0
            {
                continue;
            }
            last = id;
            let result = match item {
                Clip::Text(s) => c.set_text(s),
                Clip::Image(i) => c.set_image(i),
                Clip::Files(p, dir) => {
                    let result = c.set().file_list(&p);
                    if result.is_ok() {
                        cache = dir;
                    }
                    result
                }
            };
            if let Err(e) = result.context("写入剪贴板失败") {
                eprintln!("{e:#}")
            } else {
                seen = version();
                println!("received");
            }
        }
        let _ = &cache;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        net::{TcpListener, TcpStream},
        time::Instant,
    };
    pub(super) fn pair() -> (Lane, Lane) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = thread::spawn(move || {
            Lane::open(l.accept().unwrap().0, &[7; 32], false, b"test").unwrap()
        });
        let a = Lane::open(TcpStream::connect(addr).unwrap(), &[7; 32], true, b"test").unwrap();
        (a, t.join().unwrap())
    }
    #[test]
    fn names() {
        for n in [
            "../x", "..", "C:x", "a/b", "a\\b", "NUL.txt", "COM1.exe", "x.",
        ] {
            assert!(!valid(n))
        }
        for n in ["截图 01.png", "company.txt", "common.zip", "日程.xlsx"] {
            assert!(valid(n))
        }
    }
    #[test]
    fn picture_and_text() -> Result<()> {
        let (mut a, mut b) = pair();
        let bytes: Vec<_> = (0..1920 * 1080 * 4)
            .map(|i| ((i * 31) ^ (i >> 7)) as u8)
            .collect();
        let copy = bytes.clone();
        let t = thread::spawn(move || -> Result<()> {
            send(
                &mut a,
                1,
                Clip::Image(ImageData {
                    width: 1920,
                    height: 1080,
                    bytes: copy.into(),
                }),
            )?;
            ensure!(a.number()? == 2);
            assert!(matches!(receive(&mut a)?,Clip::Text(s) if s=="你好🔑"));
            Ok(())
        });
        ensure!(b.number()? == 1);
        assert!(
            matches!(receive(&mut b)?,Clip::Image(i) if i.bytes.as_ref()==bytes && i.width==1920 && i.height==1080)
        );
        send(&mut b, 2, Clip::Text("你好🔑".into()))?;
        t.join().unwrap()
    }
    #[test]
    fn concurrent_files_and_ping() -> Result<()> {
        let (mut a, mut b) = pair();
        let (mut ping, mut pong) = pair();
        let d = tempfile::tempdir()?;
        let p = d.path().join("测试.bin");
        let z = d.path().join("empty");
        let data = vec![119; 32 * 1024 * 1024 + 7];
        fs::write(&p, &data)?;
        fs::write(&z, [])?;
        let echo = thread::spawn(move || -> Result<()> {
            for _ in 0..500 {
                let n = pong.number()?;
                pong.put(n)?;
            }
            Ok(())
        });
        let tx = thread::spawn(move || send(&mut a, 3, Clip::Files(vec![p, z], None)));
        let rx = thread::spawn(move || -> Result<()> {
            ensure!(b.number()? == 3);
            let Clip::Files(v, _dir) = receive(&mut b)? else {
                unreachable!()
            };
            ensure!(fs::read(&v[0])? == data && fs::metadata(&v[1])?.len() == 0);
            Ok(())
        });
        let mut samples = vec![];
        for i in 0..500 {
            let start = Instant::now();
            ping.put(i)?;
            ensure!(ping.number()? == i);
            samples.push(start.elapsed())
        }
        samples.sort();
        println!("loopback RTT p50 {:?} p95 {:?}", samples[250], samples[475]);
        echo.join().unwrap()?;
        tx.join().unwrap()?;
        rx.join().unwrap()
    }
    #[test]
    fn wrong_key() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = thread::spawn(move || Lane::open(l.accept().unwrap().0, &[7; 32], false, b"test"));
        assert!(Lane::open(TcpStream::connect(addr).unwrap(), &[8; 32], true, b"test").is_err());
        assert!(t.join().unwrap().is_err())
    }
}
#[cfg(test)]
mod folder_tests {
    use super::*;
    use std::fs;
    #[test]
    fn nested_and_empty() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("资料");
        fs::create_dir_all(root.join("甲/空目录"))?;
        fs::write(root.join("甲/.hidden"), b"abc")?;
        let file = dir.path().join("test");
        fs::write(&file, b"xyz")?;
        let (mut a, mut b) = super::tests::pair();
        let tx = thread::spawn(move || send(&mut a, 7, Clip::Files(vec![root, file], None)));
        ensure!(b.number()? == 7);
        let Clip::Files(paths, _dir) = receive(&mut b)? else {
            unreachable!()
        };
        ensure!(paths.len() == 2 && paths[0].join("甲/空目录").is_dir());
        ensure!(fs::read(paths[0].join("甲/.hidden"))? == b"abc" && fs::read(&paths[1])? == b"xyz");
        tx.join().unwrap()
    }
    #[test]
    fn bad_parent() -> Result<()> {
        let (mut a, mut b) = super::tests::pair();
        a.put(1)?;
        a.put(1)?;
        ensure!(tree::receive(&mut b).is_err());
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn reject_link() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::os::unix::fs::symlink(dir.path(), dir.path().join("loop"))?;
        ensure!(tree::Plan::build(vec![dir.path().to_owned()]).is_err());
        Ok(())
    }
}
#[cfg(test)]
#[test]
fn full_duplex_after_session_tag() -> Result<()> {
    let (mut client, mut server) = tests::pair();
    client.send(&[17; 16])?;
    server.read(&mut [0; 16])?;
    let mut inbound = server.reader()?;
    let mut replies = client.reader()?;
    send(&mut client, 4, Clip::Text("mac".into()))?;
    send(&mut server, 5, Clip::Text("win".into()))?;
    ensure!(inbound.number()? == 4 && replies.number()? == 5);
    ensure!(matches!(receive(&mut inbound)?,Clip::Text(v) if v=="mac"));
    ensure!(matches!(receive(&mut replies)?,Clip::Text(v) if v=="win"));
    Ok(())
}
