// 无物理鼠标的 Windows 仍能接收 SendInput，但系统可能不绘制指针。
// 独立线程只读系统位置，合并高频移动，不阻塞键鼠接收线程。
use std::{
    ptr::null_mut,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, SyncSender},
    },
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{Foundation::*, Graphics::Gdi::*, UI::WindowsAndMessaging::*},
    w,
};

pub(super) struct Fallback(SyncSender<()>, Arc<AtomicBool>);

impl Fallback {
    pub(super) fn start(explicit_end: bool) -> Self {
        let state = Arc::new(AtomicBool::new(false));
        let active = state.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            unsafe {
                windows_sys::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(
                    windows_sys::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                );
            }
            let mut window: HWND = null_mut();
            let mut last = None;
            loop {
                let delay = if last.is_some() {
                    Duration::from_millis(16)
                } else {
                    Duration::from_secs(60)
                };
                match rx.recv_timeout(delay) {
                    Ok(()) => last = active.load(Ordering::Acquire).then(Instant::now),
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                // 旧版主控返回本机时没有结束消息，空闲后自动收起。
                if !explicit_end && last.is_some_and(|t| t.elapsed() >= Duration::from_secs(4)) {
                    last = None;
                }
                if last.is_none() {
                    if !window.is_null() {
                        unsafe {
                            DestroyWindow(window);
                        }
                        window = null_mut();
                    }
                    continue;
                }
                unsafe {
                    let mut info = CURSORINFO {
                        cbSize: size_of::<CURSORINFO>() as u32,
                        ..Default::default()
                    };
                    if GetCursorInfo(&mut info) != 0 && info.flags & CURSOR_SHOWING == 0 {
                        if window.is_null() {
                            window = create();
                            if window.is_null() {
                                return;
                            }
                        }
                        SetWindowPos(
                            window,
                            HWND_TOPMOST,
                            info.ptScreenPos.x,
                            info.ptScreenPos.y,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                        );
                    } else if !window.is_null() {
                        ShowWindow(window, SW_HIDE);
                    }
                    if !window.is_null() {
                        let mut msg = MSG::default();
                        while PeekMessageW(&mut msg, window, 0, 0, PM_REMOVE) != 0 {
                            DispatchMessageW(&msg);
                        }
                    }
                }
            }
            if !window.is_null() {
                unsafe {
                    DestroyWindow(window);
                }
            }
        });
        Self(tx, state)
    }
    pub(super) fn set_active(&self, active: bool) {
        self.1.store(active, Ordering::Release);
        let _ = self.0.try_send(());
    }
}

const KEY: u32 = 0xff00ff;

unsafe extern "system" fn paint(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg != WM_PAINT {
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        let brush = CreateSolidBrush(KEY);
        FillRect(dc, &ps.rcPaint, brush);
        DeleteObject(brush);
        DrawIconEx(
            dc,
            0,
            0,
            LoadCursorW(null_mut(), IDC_ARROW),
            32,
            32,
            0,
            null_mut(),
            DI_NORMAL,
        );
        EndPaint(hwnd, &ps);
        0
    }
}

unsafe fn create() -> HWND {
    unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(paint),
            hInstance: windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(null_mut()),
            lpszClassName: w!("MacWinPointer"),
            ..Default::default()
        };
        RegisterClassW(&class);
        // 分层透明窗口不接收点击，不抢焦点，不进入任务栏。
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            class.lpszClassName,
            null_mut(),
            WS_POPUP,
            0,
            0,
            32,
            32,
            null_mut(),
            null_mut(),
            class.hInstance,
            null_mut(),
        );
        if !hwnd.is_null() && SetLayeredWindowAttributes(hwnd, KEY, 255, LWA_COLORKEY) == 0 {
            DestroyWindow(hwnd);
            return null_mut();
        }
        hwnd
    }
}
