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
        Foundation::{CloseHandle, GENERIC_ALL, HANDLE, LocalFree, WAIT_TIMEOUT},
        Security::{Authorization::*, *},
        Storage::FileSystem::{FILE_ALL_ACCESS, FILE_ATTRIBUTE_REPARSE_POINT},
        System::{
            JobObjects::*, RemoteDesktop::*, Services::*, StationsAndDesktops::*, Threading::*,
        },
    },
    w,
};

const SERVICE_NAME: *const u16 = w!("MacWinPrelogin");
static STOP: AtomicBool = AtomicBool::new(false);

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

// Fail closed on session transitions, query errors, remote sessions, and any
// signed-in user (including locked users and UAC prompts). The first release
// candidate only targets the physical console before initial sign-in.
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
fn permits_console(id: u32, active: u32, state: Option<i32>, no_user: Option<bool>) -> bool {
    id != 0
        && id != u32::MAX
        && id == active
        && state.is_some_and(|s| s == WTSActive || s == WTSConnected)
        && no_user == Some(true)
}
fn before_logon(id: u32) -> bool {
    let state = query_session(id, WTSConnectState, |p, n| {
        (n == 4).then(|| unsafe { p.cast::<i32>().read_unaligned() })
    });
    let empty = query_session(id, WTSUserName, |p, n| {
        (n >= 2 && n % 2 == 0).then(|| unsafe { p.cast::<u16>().read_unaligned() == 0 })
    });
    permits_console(id, unsafe { WTSGetActiveConsoleSessionId() }, state, empty)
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
fn allowed_here(id: u32) -> bool {
    if !before_logon(id) {
        return false;
    }
    if !object_named(unsafe { GetProcessWindowStation() }, "WinSta0")
        || !object_named(
            unsafe { GetThreadDesktop(GetCurrentThreadId()) },
            "Winlogon",
        )
    {
        return false;
    }
    let desktop = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if desktop.is_null() {
        return false;
    }
    let valid = object_named(desktop, "Winlogon");
    unsafe {
        CloseDesktop(desktop);
    }
    valid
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
fn spawn_worker(id: u32) -> Result<Worker> {
    ensure!(before_logon(id));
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
    let mut running: Option<(u32, Worker)> = None;
    let mut retry = Instant::now();
    while !STOP.load(Ordering::Acquire) {
        let id = unsafe { WTSGetActiveConsoleSessionId() };
        if running.as_ref().is_some_and(|(old, w)| {
            *old != id
                || !before_logon(id)
                || unsafe { WaitForSingleObject(w.process.0, 0) } != WAIT_TIMEOUT
        }) {
            running.take(); // job close stops its only worker
            retry = Instant::now() + Duration::from_secs(2);
        }
        if running.is_none() && before_logon(id) && Instant::now() >= retry {
            if let Ok(w) = spawn_worker(id) {
                running = Some((id, w));
            }
            retry = Instant::now() + Duration::from_secs(2);
        }
        thread::sleep(Duration::from_millis(200));
    }
    drop(running);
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
    ensure!(allowed_here(id), "仅限未登录的物理控制台");
    let mut c = config()?;
    let peer = c.peer.as_ref().unwrap().ip;
    let listen = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 47832))?;
    let socket = accept_peer(&listen, peer, || allowed_here(id))?;
    let (mut control, flags) = pair::authenticate(socket, &c)?;
    ensure!(
        flags & (1 | pair::INPUT_HEARTBEAT) == (1 | pair::INPUT_HEARTBEAT) && flags & 6 == 0,
        "仅允许认证的键鼠连接"
    );
    control.read(&mut c.peer.as_mut().unwrap().key)?;
    let key = c.peer.as_ref().unwrap().key;
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 47831))?;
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
    let allowed = || alive.load(Ordering::Acquire) && allowed_here(id);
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
    fn console_policy_fails_closed() {
        assert!(permits_console(2, 2, Some(WTSActive), Some(true)));
        assert!(permits_console(2, 2, Some(WTSConnected), Some(true)));
        for (id, active, state, user) in [
            (0, 0, Some(WTSActive), Some(true)),
            (u32::MAX, u32::MAX, Some(WTSActive), Some(true)),
            (2, 3, Some(WTSActive), Some(true)),
            (2, 2, Some(WTSDisconnected), Some(true)),
            (2, 2, Some(WTSActive), Some(false)),
            (2, 2, Some(WTSActive), None),
            (2, 2, None, Some(true)),
        ] {
            assert!(!permits_console(id, active, state, user));
        }
    }
}
