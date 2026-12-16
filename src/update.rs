use anyhow::{Context, Result, ensure};
use ed25519_dalek::{Signature, VerifyingKey};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    fs::File,
    io,
    path::{Path, PathBuf},
    process::{ChildStdin, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const REPO: &str = "mzz1159098465-dev/MacWin";
const STAGING_PREFIX: &str = ".macwin-update-";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(windows)]
const ARTIFACT: &str = "MacWin-windows-x64.exe";
#[cfg(target_os = "macos")]
const ARTIFACT: &str = "MacWin-macOS-arm64.zip";
#[cfg(windows)]
const PAYLOAD: &str = "replacement.exe";
#[cfg(target_os = "macos")]
const PAYLOAD: &str = "MacWin.app";

#[derive(Deserialize)]
struct Release {
    tag_name: String,
}

#[derive(Deserialize)]
struct Manifest {
    version: Version,
    files: std::collections::BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize)]
struct Plan {
    installed: PathBuf,
    old_executable_hash: String,
    new_executable_hash: String,
}

pub struct Prepared {
    staging: tempfile::TempDir,
}

pub fn check() -> Result<Option<Version>> {
    let scratch = tempfile::tempdir()?;
    let latest = latest_version(scratch.path(), fetch_manifest, api_version)?;
    let current = Version::parse(CURRENT_VERSION)?;
    Ok((latest.pre.is_empty() && latest.build.is_empty() && latest > current).then_some(latest))
}

// 直接读取正式版签名清单，避免共享网络出口耗尽 GitHub 匿名 API 配额。
// 备用 API 仅提供版本提示，安装前始终重新核验指定版本的签名和文件哈希。
fn latest_version(
    dir: &Path,
    fetch: impl FnOnce(&str, &Path) -> Result<Manifest>,
    api: impl FnOnce(&Path) -> Result<Version>,
) -> Result<Version> {
    let base = format!("https://github.com/{REPO}/releases/latest/download");
    match fetch(&base, dir) {
        Ok(manifest) => Ok(manifest.version),
        Err(error) => {
            api(dir).with_context(|| format!("无法读取更新清单（{error}），备用检查也失败"))
        }
    }
}

fn fetch_manifest(base: &str, dir: &Path) -> Result<Manifest> {
    let info = dir.join("update.json");
    let signature = dir.join("update.sig");
    download(&format!("{base}/update.json"), &info, 16 << 10)?;
    download(&format!("{base}/update.sig"), &signature, 1024)?;
    let public_key = hex::decode(include_str!("../assets/update-public-key.hex").trim())?;
    let key = VerifyingKey::from_bytes(
        &public_key
            .try_into()
            .map_err(|_| anyhow::anyhow!("无效的更新公钥"))?,
    )?;
    verified_manifest(&fs::read(info)?, &fs::read(signature)?, &key)
}

fn api_version(dir: &Path) -> Result<Version> {
    let data = dir.join("latest.json");
    download(
        &format!("https://api.github.com/repos/{REPO}/releases/latest"),
        &data,
        1 << 20,
    )?;
    let release: Release = serde_json::from_slice(&fs::read(data)?)?;
    Ok(Version::parse(
        release
            .tag_name
            .strip_prefix('v')
            .context("版本标签格式不正确")?,
    )?)
}

fn download(url: &str, path: &Path, max_bytes: u64) -> Result<()> {
    #[cfg(target_os = "macos")]
    let mut curl = Command::new("/usr/bin/curl");
    #[cfg(windows)]
    let mut curl = {
        use std::os::windows::process::CommandExt;
        let system = PathBuf::from(env::var_os("SystemRoot").context("无法定位 Windows 系统目录")?);
        let mut cmd = Command::new(system.join("System32/curl.exe"));
        cmd.creation_flags(0x0800_0000);
        cmd
    };
    let output = curl
        .args([
            "--disable",
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "8",
            "--max-time",
            "180",
            "--max-filesize",
        ])
        .arg(max_bytes.to_string())
        .arg("--output")
        .arg(path)
        .arg("--")
        .arg(url)
        .output()
        .context("无法启动系统下载工具")?;
    ensure!(
        output.status.success(),
        "下载失败 {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    ensure!(fs::metadata(path)?.len() <= max_bytes, "下载文件超过限制");
    Ok(())
}

fn verified_manifest(bytes: &[u8], signature: &[u8], key: &VerifyingKey) -> Result<Manifest> {
    let signature = Signature::from_slice(signature).context("更新签名损坏")?;
    key.verify_strict(bytes, &signature)
        .context("更新签名校验失败")?;
    Ok(serde_json::from_slice(bytes)?)
}

fn file_hash(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    Ok(hex::encode(hash.finalize()))
}

fn executable_in(install: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        install.join("Contents/MacOS/macwin")
    }
    #[cfg(windows)]
    {
        install.to_owned()
    }
}

fn installed_app() -> Result<PathBuf> {
    let executable = env::current_exe()?.canonicalize()?;
    #[cfg(target_os = "macos")]
    {
        let bundle = executable
            .ancestors()
            .nth(3)
            .context("请先将 MacWin.app 放入应用程序目录")?;
        ensure!(
            bundle.extension().is_some_and(|ext| ext == "app")
                && executable_in(bundle) == executable,
            "请先将 MacWin.app 放入应用程序目录"
        );
        Ok(bundle.to_owned())
    }
    #[cfg(windows)]
    {
        ensure!(
            executable
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe")),
            "无法定位 MacWin.exe"
        );
        Ok(executable)
    }
}

pub fn prepare(version: &Version) -> Result<Prepared> {
    ensure!(
        version.pre.is_empty()
            && version.build.is_empty()
            && *version > Version::parse(CURRENT_VERSION)?,
        "更新版本无效"
    );
    let installed = installed_app()?;
    let parent = installed.parent().context("安装路径无效")?;
    let staging = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .tempdir_in(parent)
        .context("无法写入应用所在目录，请将 MacWin 移到当前用户可写的位置")?;
    let base = format!("https://github.com/{REPO}/releases/download/v{version}");
    let manifest = fetch_manifest(&base, staging.path())?;
    ensure!(manifest.version == *version, "更新清单版本不一致");
    let expected = manifest
        .files
        .get(ARTIFACT)
        .context("更新包不支持当前平台")?;
    let archive = staging.path().join(ARTIFACT);
    download(&format!("{base}/{ARTIFACT}"), &archive, 100 << 20)?;
    ensure!(file_hash(&archive)? == *expected, "更新包校验失败");

    let replacement = staging.path().join(PAYLOAD);
    #[cfg(windows)]
    fs::rename(&archive, &replacement)?;
    #[cfg(target_os = "macos")]
    {
        let extracted = Command::new("/usr/bin/ditto")
            .args(["-x", "-k"])
            .arg(&archive)
            .arg(staging.path())
            .status()?;
        ensure!(extracted.success(), "无法解压更新包");
        let checked = Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(&replacement)
            .status()?;
        ensure!(checked.success(), "macOS 应用签名校验失败");
    }
    let plan = Plan {
        old_executable_hash: file_hash(&executable_in(&installed))?,
        new_executable_hash: file_hash(&executable_in(&replacement))?,
        installed,
    };
    fs::write(staging.path().join("plan.json"), serde_json::to_vec(&plan)?)?;
    Ok(Prepared { staging })
}

impl Prepared {
    pub fn start(self) -> Result<ChildStdin> {
        let staging_path = self.staging.path();
        let helper = staging_path.join(if cfg!(windows) {
            "updater.exe"
        } else {
            "updater"
        });
        fs::copy(env::current_exe()?, &helper)?;
        let mut child = Command::new(helper)
            .arg("--apply-update")
            .arg(staging_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("无法启动更新进程")?;
        let pipe = child.stdin.take().context("无法等待应用退出")?;
        let _ = self.staging.keep();
        Ok(pipe)
    }
}

fn same_install_parent(staging: &Path, installed: &Path) -> bool {
    staging
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(STAGING_PREFIX))
        && staging.parent() == installed.parent()
}

pub fn apply(staging: &Path) -> Result<()> {
    let staging = staging.canonicalize()?;
    ensure!(
        env::current_exe()?.canonicalize()?.parent() == Some(staging.as_path()),
        "更新进程所在目录不正确"
    );
    let plan: Plan = serde_json::from_slice(&fs::read(staging.join("plan.json"))?)?;
    ensure!(
        same_install_parent(&staging, &plan.installed),
        "更新目录和应用目录不一致"
    );
    io::copy(&mut io::stdin(), &mut io::sink())?;

    let config =
        directories::ProjectDirs::from("dev", "MacWin", "MacWin").context("配置目录不可用")?;
    fs::create_dir_all(config.config_dir())?;
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(config.config_dir().join("update.lock"))?;
    lock.try_lock()
        .map_err(|e| anyhow::anyhow!("已有更新任务在运行 {e}"))?;
    let replacement = staging.join(PAYLOAD);
    let backup = staging.join("previous");
    ensure!(
        file_hash(&executable_in(&plan.installed))? == plan.old_executable_hash,
        "当前程序已变化，请重新检查更新"
    );
    ensure!(
        file_hash(&executable_in(&replacement))? == plan.new_executable_hash,
        "待安装文件已变化"
    );
    if let Err(error) = replace(&plan.installed, &replacement, &backup, || {
        launch(&plan.installed, &staging)
    }) {
        let _ = fs::write(staging.join("update-error.txt"), format!("{error:#}"));
        if plan.installed.exists() {
            let _ = launch(&plan.installed, &staging);
        }
        return Err(error);
    }
    Ok(())
}

fn replace(
    installed: &Path,
    replacement: &Path,
    backup: &Path,
    launch_new: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match fs::rename(installed, backup) {
            Ok(()) => break,
            Err(err) if !cfg!(windows) || Instant::now() >= deadline => return Err(err.into()),
            Err(_) => thread::sleep(Duration::from_millis(75)),
        }
    }
    if let Err(error) = fs::rename(replacement, installed) {
        fs::rename(backup, installed).context("恢复旧版失败，旧版保留在更新暂存目录")?;
        return Err(error.into());
    }
    if let Err(error) = launch_new() {
        fs::rename(installed, replacement)?;
        fs::rename(backup, installed).context("恢复旧版失败，旧版保留在更新暂存目录")?;
        return Err(error);
    }
    Ok(())
}

fn launch(installed: &Path, staging: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let status = Command::new("/usr/bin/open")
            .arg("-n")
            .arg(installed)
            .args(["--args", "--updated-from"])
            .arg(staging)
            .status()?;
        ensure!(status.success(), "无法打开新版 MacWin");
    }
    #[cfg(windows)]
    Command::new(installed)
        .arg("--updated-from")
        .arg(staging)
        .spawn()?;
    Ok(())
}

pub fn clean_previous(staging: PathBuf) {
    thread::spawn(move || {
        let Ok(installed) = installed_app() else {
            return;
        };
        let Ok(staging) = staging.canonicalize() else {
            return;
        };
        if !same_install_parent(&staging, &installed) {
            return;
        }
        for _ in 0..80 {
            match fs::remove_dir_all(&staging) {
                Ok(()) => return,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return,
                Err(_) => thread::sleep(Duration::from_millis(125)),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn check_without_api_quota_and_fallback() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let version = Version::new(0, 4, 4);
        let result = latest_version(
            dir.path(),
            |url, _| {
                assert!(url.ends_with("/releases/latest/download"));
                Ok(Manifest {
                    version: version.clone(),
                    files: Default::default(),
                })
            },
            |_| anyhow::bail!("403"),
        )?;
        assert_eq!(result, version);
        assert_eq!(
            latest_version(
                dir.path(),
                |_, _| anyhow::bail!("unavailable"),
                |_| Ok(version.clone())
            )?,
            version
        );
        assert!(
            latest_version(
                dir.path(),
                |_, _| anyhow::bail!("unavailable"),
                |_| anyhow::bail!("403")
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires access to a published GitHub release"]
    fn check_public_signed_release() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let version = latest_version(dir.path(), fetch_manifest, |_| {
            anyhow::bail!("API disabled")
        })?;
        println!("verified {version}");
        assert!(version >= Version::new(0, 4, 3));
        Ok(())
    }

    #[test]
    fn tampered_manifest_is_rejected() -> Result<()> {
        let key = SigningKey::from_bytes(&[42; 32]);
        let bytes = br#"{"version":"0.4.1","files":{"MacWin-macOS-arm64.zip":"a"}}"#;
        let signature = key.sign(bytes);
        assert!(verified_manifest(bytes, &signature.to_bytes(), &key.verifying_key()).is_ok());
        let modified = br#"{"version":"0.4.2","files":{"MacWin-macOS-arm64.zip":"a"}}"#;
        assert!(verified_manifest(modified, &signature.to_bytes(), &key.verifying_key()).is_err());
        Ok(())
    }

    #[test]
    fn failed_restart_restores_previous_installation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let old = temp.path().join("old");
        let new = temp.path().join("new");
        let backup = temp.path().join("backup");
        fs::write(&old, b"version one")?;
        fs::write(&new, b"version two")?;
        assert!(replace(&old, &new, &backup, || anyhow::bail!("restart failed")).is_err());
        assert_eq!(fs::read(old)?, b"version one");
        assert_eq!(fs::read(new)?, b"version two");
        Ok(())
    }
}
