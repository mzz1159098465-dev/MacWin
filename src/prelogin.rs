//! Experimental cold-boot receiver. This is not the normal GUI/autostart path.
//! No pairing, clipboard, files, screen capture, or command execution here.
//! The administrator must provision the executable and paired config in the
//! protected machine directory. Never run a SYSTEM service from a user folder.
use crate::{Lane, pair};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::c_void,
    io,
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    os::windows::{ffi::OsStrExt, fs::MetadataExt},
    path::PathBuf,
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ALREADY_EXISTS, GENERIC_ALL, GetLastError, HANDLE, LocalFree,
            WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Security::{Authorization::*, *},
        Storage::FileSystem::{FILE_ALL_ACCESS, FILE_ATTRIBUTE_REPARSE_POINT, SYNCHRONIZE},
        System::{
            JobObjects::*, RemoteDesktop::*, Services::*, StationsAndDesktops::*, Threading::*,
        },
    },
    w,
};

const SERVICE_NAME: *const u16 = w!("MacWinPrelogin");
static STOP: AtomicBool = AtomicBool::new(false);
const READY_EVENT: *const u16 = w!("Global\\MacWinPreloginSecureDesktopReady-v1");

struct Handle(HANDLE);
impl Handle {
    fn new(h: HANDLE) -> Result<Self> {
        ensure!(!h.is_null(), "{}", io::Error::last_os_error());
        Ok(Self(h))
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
fn check(ok: i32) -> Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error().into())
    } else {
        Ok(())
    }
}
fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}
fn current_token(access: u32) -> Result<Handle> {
    let mut h = null_mut();
    check(unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut h) })?;
    Handle::new(h)
}
fn require_system() -> Result<()> {
    let token = current_token(TOKEN_QUERY)?;
    let mut size = 0;
    unsafe {
        GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut size);
    }
    ensure!(size as usize >= size_of::<TOKEN_USER>());
    let mut data = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    check(unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            data.as_mut_ptr().cast(),
            size,
            &mut size,
        )
    })?;
    let user = unsafe { &*data.as_ptr().cast::<TOKEN_USER>() };
    ensure!(
        unsafe { IsWellKnownSid(user.User.Sid, WinLocalSystemSid) } != 0,
        "仅允许由系统服务启动"
    );
    Ok(())
}
// Explicit protected DACL, administrator/SYSTEM ownership and full access only.
// A machine configuration must never accept writable or readable user copies.
fn trusted_sid(sid: PSID) -> bool {
    !sid.is_null()
        && unsafe {
            IsValidSid(sid) != 0
                && (IsWellKnownSid(sid, WinLocalSystemSid) != 0
                    || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0)
        }
}
fn private_acl(owner: PSID, acl: *mut ACL, descriptor: PSECURITY_DESCRIPTOR) -> bool {
    if !trusted_sid(owner)
        || acl.is_null()
        || descriptor.is_null()
        || unsafe { IsValidAcl(acl) } == 0
    {
        return false;
    }
    let mut control = 0;
    let mut revision = 0;
    if unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) } == 0
        || control & SE_DACL_PROTECTED == 0
    {
        return false;
    }
    let mut admin = false;
    let mut system = false;
    for i in 0..unsafe { (*acl).AceCount } {
        let mut raw = null_mut();
        if unsafe { GetAce(acl, i as u32, &mut raw) } == 0 || raw.is_null() {
            return false;
        }
        let header = unsafe { &*raw.cast::<ACE_HEADER>() };
        // Only ordinary ACCESS_ALLOWED_ACE entries are accepted. Unknown ACEs or
        // inheritance-only rules are not sufficient for trusted installation.
        if header.AceType != 0
            || (header.AceSize as usize) < size_of::<ACCESS_ALLOWED_ACE>()
            || u32::from(header.AceFlags) & INHERIT_ONLY_ACE != 0
        {
            return false;
        }
        let ace = unsafe { &*raw.cast::<ACCESS_ALLOWED_ACE>() };
        let sid = (&ace.SidStart as *const u32).cast_mut().cast();
        if !trusted_sid(sid)
            || (ace.Mask & FILE_ALL_ACCESS != FILE_ALL_ACCESS && ace.Mask & GENERIC_ALL == 0)
        {
            return false;
        }
        admin |= unsafe { IsWellKnownSid(sid, WinBuiltinAdministratorsSid) } != 0;
        system |= unsafe { IsWellKnownSid(sid, WinLocalSystemSid) } != 0;
    }
    admin && system
}
fn require_private(path: &std::path::Path, directory: bool) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() == directory
            && (directory || metadata.is_file())
            && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "安装文件类型或重解析点不安全"
    );
    let mut owner = null_mut();
    let mut acl = null_mut();
    let mut sd = null_mut();
    let error = unsafe {
        GetNamedSecurityInfoW(
            wide(path.as_os_str()).as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut sd,
        )
    };
    ensure!(error == 0, "无法核验机器级配置权限");
    let ok = private_acl(owner, acl, sd);
    unsafe {
        LocalFree(sd);
    }
    ensure!(ok, "服务文件必须是管理员/SYSTEM 专属目录、所有者和保护 ACL");
    Ok(())
}
fn install_dir() -> Result<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("ProgramFiles").context("ProgramFiles 不可用")?)
        .join("MacWin-Prelogin");
    let exe = std::env::current_exe()?;
    ensure!(
        exe.parent() == Some(dir.as_path()),
        "仅允许运行管理员安装的独立服务副本"
    );
    require_private(&dir, true)?;
    require_private(&exe, false)?;
    Ok(dir)
}

// Fail closed on session transitions, query errors, remote sessions, unlocked
// users and UAC. A locked session additionally needs a protected owner SID.
fn query_session<T>(
    id: u32,
    class: WTS_INFO_CLASS,
    read: impl FnOnce(*const u8, u32) -> Option<T>,
) -> Option<T> {
    let mut ptr = null_mut();
    let mut bytes = 0;
    if unsafe {
        WTSQuerySessionInformationW(WTS_CURRENT_SERVER_HANDLE, id, class, &mut ptr, &mut bytes)
    } == 0
    {
        return None;
    }
    if ptr.is_null() {
        return None;
    }
    let value = read(ptr.cast(), bytes);
    unsafe {
        WTSFreeMemory(ptr.cast());
    }
    value
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConsoleMode {
    BeforeLogon,
    Locked { logon_time: i64 },
}

fn classify_console(
    id: u32,
    active: u32,
    state: Option<i32>,
    no_user: Option<bool>,
    lock: Option<(i32, i64)>,
) -> Option<ConsoleMode> {
    if id == 0
        || id == u32::MAX
        || id != active
        || !state.is_some_and(|s| s == WTSActive || s == WTSConnected)
    {
        return None;
    }
    match no_user {
        Some(true) => Some(ConsoleMode::BeforeLogon),
        Some(false) if state == Some(WTSActive) => lock.and_then(|(flag, time)| {
            (flag == WTS_SESSIONSTATE_LOCK as i32 && time > 0)
                .then_some(ConsoleMode::Locked { logon_time: time })
        }),
        _ => None,
    }
}
fn lock_info(id: u32) -> Option<(i32, i64)> {
    query_session(id, WTSSessionInfoEx, |p, n| {
        if (n as usize) < size_of::<WTSINFOEXW>() {
            return None;
        }
        let info = unsafe { p.cast::<WTSINFOEXW>().read_unaligned() };
        if info.Level != 1 {
            return None;
        }
        let data = unsafe { info.Data.WTSInfoExLevel1 };
        if data.SessionId != id || data.SessionState != WTSActive || data.UserName[0] == 0 {
            return None;
        }
        Some((data.SessionFlags, data.LogonTime))
    })
}
fn console_mode(id: u32) -> Option<ConsoleMode> {
    let state = query_session(id, WTSConnectState, |p, n| {
        (n == 4).then(|| unsafe { p.cast::<i32>().read_unaligned() })
    });
    let no_user = query_session(id, WTSUserName, |p, n| {
        (n >= 2 && n % 2 == 0).then(|| unsafe { p.cast::<u16>().read_unaligned() == 0 })
    });
    let lock = if no_user == Some(false) {
        lock_info(id)
    } else {
        None
    };
    classify_console(
        id,
        unsafe { WTSGetActiveConsoleSessionId() },
        state,
        no_user,
        lock,
    )
}
// Only the ordinary Windows receiver needs this. It does not need elevated
// access or a token from another session; use the state of its own session.
fn readiness_event() -> Result<Handle> {
    let mut sd = null_mut();
    // Ordinary authenticated users can only wait; only SYSTEM and admins can
    // set/reset. Reject a precreated object rather than trusting its DACL.
    check(unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x00100000;;;AU)"),
            1,
            &mut sd,
            null_mut(),
        )
    })?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };
    let raw = unsafe { CreateEventW(&sa, 1, 0, READY_EVENT) };
    let error = unsafe { GetLastError() };
    unsafe {
        LocalFree(sd);
    }
    let h = Handle::new(raw)?;
    ensure!(error != ERROR_ALREADY_EXISTS, "已存在未验证的交接事件");
    Ok(h)
}
struct ReadyGuard(Handle);
impl ReadyGuard {
    fn signal() -> Result<Self> {
        let h = Handle::new(unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, READY_EVENT) })?;
        check(unsafe { SetEvent(h.0) })?;
        Ok(Self(h))
    }
}
impl Drop for ReadyGuard {
    fn drop(&mut self) {
        unsafe {
            ResetEvent(self.0.0);
        }
    }
}
pub fn ordinary_receiver_paused() -> bool {
    let mut id = 0;
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut id) } == 0
        || !matches!(console_mode(id), Some(ConsoleMode::Locked { .. }))
    {
        return false;
    }
    let Ok(h) = Handle::new(unsafe { OpenEventW(SYNCHRONIZE, 0, READY_EVENT) }) else {
        return false;
    };
    (unsafe { WaitForSingleObject(h.0, 0) }) == WAIT_OBJECT_0
}
pub fn ordinary_receiver_can_lock() -> bool {
    let mut id = 0;
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut id) } == 0
        || id == 0
        || id != unsafe { WTSGetActiveConsoleSessionId() }
        || !lock_info(id).is_some_and(|(flag, _)| flag == WTS_SESSIONSTATE_UNLOCK as i32)
    {
        return false;
    }
    if !object_named(unsafe { GetProcessWindowStation() }, "WinSta0")
        || !object_named(unsafe { GetThreadDesktop(GetCurrentThreadId()) }, "Default")
    {
        return false;
    }
    let d = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if d.is_null() {
        return false;
    }
    let valid = object_named(d, "Default");
    unsafe {
        CloseDesktop(d);
    }
    valid
}

fn owner_sid() -> Result<Option<String>> {
    let path = install_dir()?.join("owner.sid");
    if !path.try_exists()? {
        return Ok(None);
    }
    require_private(&path, false)?;
    let sid = std::fs::read_to_string(path)?;
    let sid = sid.trim();
    ensure!(
        sid.len() <= 184
            && sid.starts_with("S-1-")
            && sid
                .bytes()
                .all(|c| c == b'S' || c == b'-' || c.is_ascii_digit()),
        "锁屏授权 SID 无效"
    );
    Ok(Some(sid.into()))
}
fn matches_owner(id: u32, owner: &str) -> bool {
    let mut expected = null_mut();
    if unsafe { ConvertStringSidToSidW(wide(owner.as_ref()).as_ptr(), &mut expected) } == 0 {
        return false;
    }
    let answer = (|| -> Result<bool> {
        let mut raw = null_mut();
        check(unsafe { WTSQueryUserToken(id, &mut raw) })?;
        let token = Handle::new(raw)?;
        let mut n = 0;
        unsafe {
            GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut n);
        }
        ensure!(n as usize >= size_of::<TOKEN_USER>());
        let mut buf = vec![0usize; (n as usize).div_ceil(size_of::<usize>())];
        check(unsafe {
            GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), n, &mut n)
        })?;
        let user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
        Ok(unsafe { EqualSid(user.User.Sid, expected) } != 0)
    })()
    .unwrap_or(false);
    unsafe {
        LocalFree(expected);
    }
    answer
}
fn authorize_mode(mode: ConsoleMode, owner_matches: bool) -> Option<ConsoleMode> {
    match mode {
        ConsoleMode::BeforeLogon => Some(mode),
        ConsoleMode::Locked { .. } if owner_matches => Some(mode),
        _ => None,
    }
}
fn eligible(id: u32, owner: Option<&str>) -> Option<ConsoleMode> {
    let mode = console_mode(id)?;
    let authorized = matches!(mode, ConsoleMode::Locked { .. })
        && owner.is_some_and(|sid| matches_owner(id, sid));
    authorize_mode(mode, authorized)
}
// Static phase identifiers only, never data, credentials, IPs or key material.
fn diagnostic(stage: &str) {
    use std::io::Write;
    if let Ok(root) = install_dir() {
        let path = root.join("status.log");
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if !meta.is_file()
                || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || meta.len() > 65536
            {
                return;
            }
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(f, "{}", stage);
        }
    }
}
fn object_named(handle: HANDLE, expected: &str) -> bool {
    if handle.is_null() {
        return false;
    }
    let mut buf = [0u16; 64];
    let mut bytes = 0;
    if unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as u32,
            &mut bytes,
        )
    } == 0
    {
        return false;
    }
    let n = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n]).eq_ignore_ascii_case(expected)
}
// For a previously authenticated locked session, WTSInfoEx already includes
// the session ID, active state, user presence, exact login timestamp and lock
// flag. Re-query it on every injected event, without three redundant WTS RPCs.
// Cold boot retains the independent no-user and connection-state checks.
fn mode_is_current(id: u32, mode: ConsoleMode) -> bool {
    if id == 0 || id == u32::MAX || id != unsafe { WTSGetActiveConsoleSessionId() } {
        return false;
    }
    match mode {
        ConsoleMode::Locked { logon_time } => {
            lock_info(id) == Some((WTS_SESSIONSTATE_LOCK as i32, logon_time))
        }
        ConsoleMode::BeforeLogon => console_mode(id) == Some(mode),
    }
}
pub(crate) fn diagnostic_display(width: i32, height: i32, per_monitor: bool) {
    diagnostic(&format!(
        "display_{width}x{height}_per_monitor_{per_monitor}"
    ));
}
fn desktop_reason(id: u32, mode: ConsoleMode) -> Option<&'static str> {
    if !mode_is_current(id, mode) {
        return Some("session_changed");
    }
    if !object_named(unsafe { GetProcessWindowStation() }, "WinSta0") {
        return Some("station_ineligible");
    }
    if !object_named(
        unsafe { GetThreadDesktop(GetCurrentThreadId()) },
        "Winlogon",
    ) {
        return Some("worker_thread_desktop_ineligible");
    }
    let desktop = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if desktop.is_null() {
        return Some("input_desktop_unavailable");
    }
    let reason = if object_named(desktop, "Winlogon") {
        None
    } else if object_named(desktop, "Default") {
        Some("input_desktop_default")
    } else {
        Some("input_desktop_other")
    };
    unsafe {
        CloseDesktop(desktop);
    }
    reason
}
fn allowed_here(id: u32, mode: ConsoleMode) -> bool {
    desktop_reason(id, mode).is_none()
}
fn wait_desktop(id: u32, mode: ConsoleMode) -> Result<()> {
    let start = Instant::now();
    let mut last = None;
    loop {
        match desktop_reason(id, mode) {
            None => return Ok(()),
            Some(reason) => {
                if last != Some(reason) {
                    diagnostic(reason);
                    last = Some(reason);
                }
                ensure!(
                    mode_is_current(id, mode) && start.elapsed() < Duration::from_secs(60),
                    "安全桌面等待结束"
                );
            }
        }
        thread::sleep(Duration::from_millis(150));
    }
}
fn bind_ready(port: u16, allowed: impl Fn() -> bool) -> Result<TcpListener> {
    let start = Instant::now();
    loop {
        ensure!(allowed(), "安全桌面已切换");
        match TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)) {
            Ok(l) => return Ok(l),
            Err(e)
                if e.kind() == io::ErrorKind::AddrInUse
                    && start.elapsed() < Duration::from_secs(12) =>
            {
                thread::sleep(Duration::from_millis(100))
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn status(h: SERVICE_STATUS_HANDLE, state: u32, code: u32) {
    let s = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 0,
    };
    unsafe {
        SetServiceStatus(h, &s);
    }
}
unsafe extern "system" fn handler(control: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    if matches!(control, SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN) {
        STOP.store(true, Ordering::Release);
    }
    0
}
unsafe extern "system" fn service_main(_: u32, _: *mut *mut u16) {
    let handle = unsafe { RegisterServiceCtrlHandlerExW(SERVICE_NAME, Some(handler), null()) };
    if handle.is_null() {
        return;
    }
    status(handle, SERVICE_RUNNING, 0);
    let code = if supervise().is_ok() { 0 } else { 1 };
    status(handle, SERVICE_STOPPED, code);
}
pub fn dispatch() -> Result<()> {
    require_system()?;
    install_dir()?;
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: SERVICE_NAME as _,
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    check(unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) })
}

struct Worker {
    process: Handle,
    _job: Handle,
}
fn spawn_worker(id: u32, mode: ConsoleMode, owner: Option<&str>) -> Result<Worker> {
    ensure!(eligible(id, owner) == Some(mode));
    let original = current_token(TOKEN_QUERY | TOKEN_DUPLICATE)?;
    let mut token = null_mut();
    check(unsafe {
        DuplicateTokenEx(
            original.0,
            TOKEN_ALL_ACCESS,
            null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut token,
        )
    })?;
    let token = Handle::new(token)?;
    check(unsafe {
        SetTokenInformation(
            token.0,
            TokenSessionId,
            (&id as *const u32).cast(),
            size_of::<u32>() as u32,
        )
    })?;
    let job = Handle::new(unsafe { CreateJobObjectW(null(), null()) })?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    check(unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of_val(&limits) as u32,
        )
    })?;
    let exe = std::env::current_exe()?;
    let command = format!("\"{}\" --prelogin-worker", exe.display());
    let mut command = wide(command.as_ref());
    let mut desktop = wide(std::ffi::OsStr::new("winsta0\\Winlogon"));
    let mut startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: desktop.as_mut_ptr(),
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    check(unsafe {
        CreateProcessAsUserW(
            token.0,
            wide(exe.as_os_str()).as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_SUSPENDED,
            null(),
            wide(install_dir()?.as_os_str()).as_ptr(),
            &mut startup,
            &mut info,
        )
    })?;
    let process = Handle::new(info.hProcess)?;
    let thread = Handle::new(info.hThread)?;
    // Never leave a suspended orphan if job assignment or resume failed.
    if let Err(error) =
        check(unsafe { AssignProcessToJobObject(job.0, process.0) }).and_then(|_| {
            ensure!(
                unsafe { ResumeThread(thread.0) } != u32::MAX,
                "无法启动登录前工作进程"
            );
            Ok(())
        })
    {
        unsafe {
            TerminateProcess(process.0, 1);
        }
        return Err(error);
    }
    Ok(Worker { process, _job: job })
}
fn supervise() -> Result<()> {
    require_system()?;
    install_dir()?;
    // Validate the protected configuration before accepting connections.
    config()?;
    let owner = owner_sid()?;
    let event = readiness_event()?;
    let mut running: Option<(u32, ConsoleMode, Worker)> = None;
    let mut retry = Instant::now();
    let mut observed = None;
    diagnostic("service_ready");
    while !STOP.load(Ordering::Acquire) {
        let id = unsafe { WTSGetActiveConsoleSessionId() };
        let mode = eligible(id, owner.as_deref());
        if mode != observed {
            diagnostic(match mode {
                Some(ConsoleMode::BeforeLogon) => "console_before_logon",
                Some(ConsoleMode::Locked { .. }) => "console_locked",
                None => "console_ineligible",
            });
            observed = mode;
            if mode.is_some() && running.is_none() {
                retry = Instant::now();
            }
        }
        if running.as_ref().is_some_and(|(old, old_mode, w)| {
            *old != id
                || Some(*old_mode) != mode
                || unsafe { WaitForSingleObject(w.process.0, 0) } != WAIT_TIMEOUT
        }) {
            running.take();
            unsafe {
                ResetEvent(event.0);
            }
            diagnostic("worker_stopped");
            retry = Instant::now() + Duration::from_millis(300);
        }
        if running.is_none()
            && Instant::now() >= retry
            && let Some(mode) = mode
        {
            match spawn_worker(id, mode, owner.as_deref()) {
                Ok(w) => {
                    running = Some((id, mode, w));
                    diagnostic("worker_spawned");
                }
                Err(e) => {
                    if let Some(code) = e.downcast_ref::<io::Error>().and_then(|e| e.raw_os_error())
                    {
                        diagnostic(&format!("worker_spawn_failed_win32_{code}"));
                    } else {
                        diagnostic("worker_spawn_failed");
                    }
                }
            }
            retry = Instant::now() + Duration::from_secs(2);
        }
        thread::sleep(Duration::from_millis(100));
    }
    drop(running);
    unsafe {
        ResetEvent(event.0);
    }
    Ok(())
}
fn config() -> Result<pair::Config> {
    let p = install_dir()?.join("device.json");
    require_private(&p, false)?;
    let file = std::fs::read(&p).context("缺少机器级配对配置")?;
    ensure!(file.len() <= 16384, "配置过大");
    let mut config: pair::Config = serde_json::from_slice(&file)?;
    ensure!(
        !config.client && config.input && config.auto,
        "仅允许明确启用自动连接及键鼠的受控端"
    );
    let peer = config.peer.as_ref().context("必须预先配对")?;
    ensure!(
        peer.id != config.id && peer.key.iter().any(|&b| b != 0),
        "无效配对"
    );
    ensure!(
        crate::network::lan(peer.ip) && !peer.ip.is_link_local(),
        "需要固定可信局域网对端"
    );
    config.clip = false;
    config.files = false;
    Ok(config)
}
fn accept_peer(
    listener: &TcpListener,
    peer: Ipv4Addr,
    allowed: impl Fn() -> bool,
) -> Result<TcpStream> {
    listener.set_nonblocking(true)?;
    let start = Instant::now();
    loop {
        ensure!(
            allowed() && start.elapsed() < Duration::from_secs(45),
            "登录前会话已结束或超时"
        );
        match listener.accept() {
            Ok((s, SocketAddr::V4(addr))) if *addr.ip() == peer => {
                s.set_nonblocking(false)?;
                return Ok(s);
            }
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
            Err(e) => return Err(e.into()),
        }
        thread::sleep(Duration::from_millis(50));
    }
}
pub fn worker() -> Result<()> {
    require_system()?;
    let mut id = 0;
    check(unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut id) })?;
    let owner = owner_sid()?;
    let mode = eligible(id, owner.as_deref())
        .context("未授权的控制台状态")
        .inspect_err(|_| diagnostic("worker_session_ineligible"))?;
    wait_desktop(id, mode)?;
    let _ready = ReadyGuard::signal()?;
    diagnostic("worker_desktop_ready");
    let mut c = config()?;
    let peer = c.peer.as_ref().unwrap().ip;
    let listen = bind_ready(47832, || allowed_here(id, mode))
        .inspect_err(|_| diagnostic("control_bind_failed"))?;
    diagnostic("control_listening");
    let socket = accept_peer(&listen, peer, || allowed_here(id, mode))?;
    let (mut control, flags) =
        pair::authenticate(socket, &c).inspect_err(|_| diagnostic("peer_auth_failed"))?;
    diagnostic("peer_authenticated");
    ensure!(
        flags & (1 | pair::INPUT_HEARTBEAT) == (1 | pair::INPUT_HEARTBEAT) && flags & 6 == 0,
        "仅允许认证的键鼠连接"
    );
    control.read(&mut c.peer.as_mut().unwrap().key)?;
    let key = c.peer.as_ref().unwrap().key;
    let listener = bind_ready(47831, || allowed_here(id, mode))?;
    control.put(1)?;
    let alive = Arc::new(AtomicBool::new(true));
    let monitor = alive.clone();
    thread::spawn(move || {
        let _ = (|| -> Result<()> {
            loop {
                ensure!(control.number()? == 1);
                control.put(1)?;
            }
        })();
        monitor.store(false, Ordering::Release);
    });
    let allowed = || alive.load(Ordering::Acquire) && allowed_here(id, mode);
    let mut context = vec![0, 1, 2];
    let mut lanes = Vec::new();
    for n in 0..3 {
        let socket = accept_peer(&listener, peer, allowed)?;
        context[0] = n;
        let mut lane = Lane::open(socket, &key, false, &context)?;
        lane.timeout(Duration::from_secs(5))?;
        if n == 0 {
            let mut tag = [0u8; 16];
            lane.read(&mut tag)?;
            context.extend_from_slice(&tag);
        }
        lanes.push(lane);
    }
    drop(listener);
    // The first two authenticated lanes are retained only for compatibility.
    // Nothing reads clipboard/file payloads or invokes the clipboard subsystem.
    diagnostic("input_lanes_ready");
    let input = lanes.pop().unwrap();
    crate::input::accept_prelogin(input, flags, allowed)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn security_descriptor_must_grant_only_admin_and_system() {
        for (sddl, expected) in [
            ("O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)", true),
            ("O:SYD:P(A;;FA;;;SY)(A;;FA;;;BA)", true),
            ("O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;BU)", false),
            ("O:BUD:P(A;;FA;;;SY)(A;;FA;;;BA)", false),
            ("O:BAD:(A;;FA;;;SY)(A;;FA;;;BA)", false),
            ("O:BAD:P(A;;FA;;;SY)", false),
            ("O:BAD:P(A;;FA;;;SY)(A;;FR;;;BA)", false),
        ] {
            let mut sd = null_mut();
            assert_ne!(
                unsafe {
                    ConvertStringSecurityDescriptorToSecurityDescriptorW(
                        wide(sddl.as_ref()).as_ptr(),
                        1,
                        &mut sd,
                        null_mut(),
                    )
                },
                0
            );
            let mut owner = null_mut();
            let mut defaulted = 0;
            let mut present = 0;
            let mut acl = null_mut();
            assert_ne!(
                unsafe { GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted) },
                0
            );
            assert_ne!(
                unsafe { GetSecurityDescriptorDacl(sd, &mut present, &mut acl, &mut defaulted) },
                0
            );
            let actual = present != 0 && private_acl(owner, acl, sd);
            unsafe {
                LocalFree(sd);
            }
            assert_eq!(actual, expected, "{sddl}");
        }
    }
    #[test]
    fn locked_session_requires_exact_owner() {
        let locked = ConsoleMode::Locked { logon_time: 123 };
        assert_eq!(authorize_mode(locked, false), None);
        assert_eq!(authorize_mode(locked, true), Some(locked));
        assert_eq!(
            authorize_mode(ConsoleMode::BeforeLogon, false),
            Some(ConsoleMode::BeforeLogon)
        );
    }
    #[test]
    fn console_policy_fails_closed() {
        assert_eq!(
            classify_console(2, 2, Some(WTSActive), Some(true), None),
            Some(ConsoleMode::BeforeLogon)
        );
        assert_eq!(
            classify_console(2, 2, Some(WTSConnected), Some(true), None),
            Some(ConsoleMode::BeforeLogon)
        );
        assert_eq!(
            classify_console(2, 2, Some(WTSActive), Some(false), Some((0, 123))),
            Some(ConsoleMode::Locked { logon_time: 123 })
        );
        for (id, active, state, user, lock) in [
            (0, 0, Some(WTSActive), Some(true), None),
            (u32::MAX, u32::MAX, Some(WTSActive), Some(true), None),
            (2, 3, Some(WTSActive), Some(true), None),
            (2, 2, Some(WTSDisconnected), Some(true), None),
            (2, 2, Some(WTSActive), Some(false), Some((1, 123))),
            (2, 2, Some(WTSActive), Some(false), Some((-1, 123))),
            (2, 2, Some(WTSActive), Some(false), Some((0, 0))),
            (2, 2, Some(WTSConnected), Some(false), Some((0, 123))),
            (2, 2, Some(WTSActive), None, Some((0, 123))),
            (2, 2, None, Some(true), None),
            (2, 2, Some(WTSActive), Some(false), None),
        ] {
            assert_eq!(classify_console(id, active, state, user, lock), None);
        }
    }
}
