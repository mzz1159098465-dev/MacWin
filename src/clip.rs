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
    !stem.is_empty()
        && !matches!(stem.as_str(), "CON" | "NUL" | "PRN" | "AUX")
        && !(stem.len() == 4 && stem.starts_with("COM") && stem.as_bytes()[3].is_ascii_digit())
        && !(stem.len() == 4 && stem.starts_with("LPT") && stem.as_bytes()[3].is_ascii_digit())
        && !name.ends_with([' ', '.'])
        && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        && !name.chars().any(char::is_control)
}
fn capture(c: &mut Clipboard) -> Result<Clip> {
    if let Ok(paths) = c.get().file_list()
        && !paths.is_empty()
    {
        ensure!(paths.len() <= 256);
        let mut total = 0;
        for p in &paths {
            let m = p.symlink_metadata()?;
            ensure!(m.is_file(), "仅支持普通文件");
            ensure!(
                valid(p.file_name().and_then(|s| s.to_str()).unwrap_or("")),
                "文件名不兼容"
            );
            total += m.len();
            ensure!(total <= LIMIT);
        }
        return Ok(Clip::Files(paths, None));
    }
    if let Ok(i) = c.get_image() {
        ensure!(i.bytes.len() <= MAX);
        return Ok(Clip::Image(i));
    }
    let text = c.get_text()?;
    ensure!(text.len() <= 4 << 20);
    Ok(Clip::Text(text))
}
fn send(l: &mut Lane, id: u64, item: Clip) -> Result<()> {
    l.put(id)?;
    match item {
        Clip::Text(s) => {
            l.put(0)?;
            l.write_blob(s.as_bytes())?;
        }
        Clip::Image(i) => {
            l.put(1)?;
            l.put(i.width as u64)?;
            l.put(i.height as u64)?;
            l.write_blob(&lz4_flex::compress(&i.bytes))?;
        }
        Clip::Files(paths, _) => {
            l.put(2)?;
            l.put(paths.len() as u64)?;
            let mut buf = vec![0; 61440];
            for p in paths {
                ensure!(p.symlink_metadata()?.is_file());
                let mut file = File::open(&p)?;
                l.write_blob(p.file_name().unwrap().to_str().unwrap().as_bytes())?;
                let mut left = file.metadata()?.len();
                l.put(left)?;
                while left > 0 {
                    let n = buf.len().min(left as usize);
                    file.read_exact(&mut buf[..n])?;
                    l.send(&buf[..n])?;
                    left -= n as u64;
                }
            }
        }
    }
    Ok(())
}
fn receive(l: &mut Lane) -> Result<Clip> {
    Ok(match l.number()? {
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
        2 => {
            let count = l.number()?;
            ensure!((1..=256).contains(&count));
            let dir = tempfile::Builder::new().prefix("macwin-").tempdir()?;
            let mut paths = Vec::new();
            let mut remaining = LIMIT;
            let mut buf = vec![0; 61440];
            for _ in 0..count {
                let name = String::from_utf8(l.blob(1024)?)?;
                ensure!(valid(&name));
                let path = dir.path().join(name);
                let mut f = File::create_new(&path)?;
                let mut left = l.number()?;
                ensure!(left <= remaining);
                remaining -= left;
                while left > 0 {
                    let n = buf.len().min(left as usize);
                    l.read(&mut buf[..n])?;
                    f.write_all(&buf[..n])?;
                    left -= n as u64;
                }
                paths.push(path);
            }
            Clip::Files(paths, Some(dir))
        }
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
pub fn run(fast: Lane, bulk: Lane) -> Result<()> {
    let (tx, rx) = sync_channel(2);
    let mut jobs = Vec::new();
    for mut writer in [fast, bulk] {
        let mut reader = writer.reader()?;
        let tx = tx.clone();
        worker(move || {
            loop {
                let id = reader.number()?;
                tx.send((id, receive(&mut reader)?))?;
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
    watch(rx, jobs)
}
fn watch(
    rx: Receiver<(u64, Clip)>,
    jobs: Vec<std::sync::mpsc::SyncSender<(u64, Clip)>>,
) -> Result<()> {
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
            match capture(&mut c) {
                Ok(item) if seen == version() => {
                    seq += 1;
                    let lane = matches!(item, Clip::Files(..)) as usize;
                    if jobs[lane].try_send((seq, item)).is_err() {
                        eprintln!("发送繁忙，请重新复制")
                    }
                }
                Err(e) => eprintln!("跳过剪贴板 {e}"),
                _ => {}
            }
        }
        if let Ok((id, item)) = rx.recv_timeout(Duration::from_millis(16)) {
            if id <= last || version() != seen {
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
                eprintln!("已接收，可以粘贴");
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
    fn pair() -> (Lane, Lane) {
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
