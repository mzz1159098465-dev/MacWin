use super::*;
use std::{collections::HashSet, fs, path::Path};

const DIRECTORY: u64 = u64::MAX;
const MAX_ITEMS: usize = 50000;
struct Entry {
    path: PathBuf,
    parent: usize,
    size: u64,
}
fn inspect(path: &Path) -> Result<u64> {
    let m = path.symlink_metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(m.file_attributes() & 0x400 == 0, "不支持 Windows 重解析点");
    }
    ensure!(m.is_dir() || m.is_file(), "不支持链接和特殊文件");
    Ok(if m.is_dir() { DIRECTORY } else { m.len() })
}
fn name(p: &Path) -> Result<&str> {
    let s = p
        .file_name()
        .and_then(|s| s.to_str())
        .context("文件名非 UTF-8")?;
    ensure!(valid(s) && s.len() <= 1024, "不兼容的文件名 {s}");
    Ok(s)
}
#[derive(Default)]
pub(super) struct Plan {
    items: Vec<Entry>,
    total: u64,
    names: HashSet<(usize, String)>,
}
impl Plan {
    fn add(&mut self, path: PathBuf, parent: usize, depth: usize) -> Result<()> {
        ensure!(
            depth <= 64 && self.items.len() < MAX_ITEMS,
            "目录层级或条目过多"
        );
        ensure!(
            self.names.insert((parent, name(&path)?.to_lowercase())),
            "同名文件"
        );
        let size = inspect(&path)?;
        let index = self.items.len() + 1;
        self.items.push(Entry {
            path: path.clone(),
            parent,
            size,
        });
        if size == DIRECTORY {
            for child in fs::read_dir(path)? {
                self.add(child?.path(), index, depth + 1)?;
            }
        } else {
            ensure!(size <= LIMIT - self.total, "文件超过 8 GiB");
            self.total += size;
        }
        Ok(())
    }
    pub(super) fn build(paths: Vec<PathBuf>) -> Result<Self> {
        ensure!((1..=256).contains(&paths.len()));
        let mut plan = Self::default();
        for p in paths {
            plan.add(p, 0, 1)?;
        }
        Ok(plan)
    }
    pub(super) fn send(self, l: &mut Lane) -> Result<()> {
        l.put(3)?;
        l.put(self.items.len() as u64)?;
        let mut buf = vec![0; 61440];
        for e in self.items {
            ensure!(inspect(&e.path)? == e.size, "传输期间文件发生变化");
            l.put(e.parent as u64)?;
            l.write_blob(name(&e.path)?.as_bytes())?;
            l.put(e.size)?;
            if e.size == DIRECTORY {
                continue;
            }
            let mut file = File::open(e.path)?;
            let mut left = e.size;
            while left > 0 {
                let n = buf.len().min(left as usize);
                file.read_exact(&mut buf[..n])?;
                l.send(&buf[..n])?;
                left -= n as u64;
            }
        }
        Ok(())
    }
}
pub(super) fn receive(l: &mut Lane) -> Result<Clip> {
    let count = l.number()? as usize;
    ensure!((1..=MAX_ITEMS).contains(&count));
    let dir = tempfile::Builder::new().prefix("macwin-").tempdir()?;
    let mut folders = vec![Some((dir.path().to_owned(), 0))];
    let mut paths = vec![];
    let mut remaining = LIMIT;
    let mut buf = vec![0; 61440];
    for _ in 0..count {
        let parent = l.number()? as usize;
        let (base, depth) = folders
            .get(parent)
            .and_then(Option::as_ref)
            .context("无效父目录")?;
        ensure!(*depth < 64);
        let component = String::from_utf8(l.blob(1024)?)?;
        ensure!(valid(&component));
        let path = base.join(component);
        if parent == 0 {
            ensure!(paths.len() < 256);
            paths.push(path.clone());
        }
        let mut left = l.number()?;
        if left == DIRECTORY {
            fs::create_dir(&path)?;
            folders.push(Some((path, depth + 1)));
            continue;
        }
        folders.push(None);
        ensure!(left <= remaining);
        remaining -= left;
        let mut f = File::create_new(path)?;
        while left > 0 {
            let n = buf.len().min(left as usize);
            l.read(&mut buf[..n])?;
            f.write_all(&buf[..n])?;
            left -= n as u64;
        }
    }
    Ok(Clip::Files(paths, Some(dir)))
}
