use std::sync::Mutex;

use crate::error::HostError;

/// Capture-excluded local privacy blackout overlay (`SetWindowDisplayAffinity(..., WDA_EXCLUDEFROMCAPTURE)`).
///
/// In `--mock-capture` or headless/Session-0 environments where creating a desktop window is
/// unavailable or undesirable, `PrivacyScreen` still tracks logical state deterministically
/// and cleans up cleanly on `hide()` / `Drop`.
pub struct PrivacyScreen {
    headless_only: bool,
    op_lock: Mutex<()>,
    state: Mutex<PrivacyInner>,
}

struct PrivacyInner {
    active: bool,
    #[cfg(windows)]
    thread: Option<WinPrivacyThread>,
}

#[cfg(windows)]
struct WinPrivacyThread {
    hwnd_raw: isize,
    join: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl Drop for WinPrivacyThread {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
        if self.hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd_raw as *mut core::ffi::c_void)),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[cfg(windows)]
const WM_PRIVACY_SYNC_BOUNDS: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;

impl PrivacyScreen {
    pub fn new(headless_only: bool) -> Self {
        Self {
            headless_only,
            op_lock: Mutex::new(()),
            state: Mutex::new(PrivacyInner {
                active: false,
                #[cfg(windows)]
                thread: None,
            }),
        }
    }

    pub fn is_active(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).active
    }

    pub fn set_active(&self, active: bool) -> Result<(), HostError> {
        if active {
            self.show()
        } else {
            self.hide()
        }
    }

    /// Re-synchronizes the privacy blackout window bounds to the current virtual desktop
    /// rectangle (e.g. immediately after a physical display mode or monitor topology change).
    pub fn refresh_bounds(&self) {
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.active {
                if let Some(ref t) = guard.thread {
                    if t.hwnd_raw != 0 {
                        unsafe {
                            let _ = PostMessageW(
                                Some(HWND(t.hwnd_raw as *mut core::ffi::c_void)),
                                WM_PRIVACY_SYNC_BOUNDS,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                }
            }
        }
    }

    pub fn show(&self) -> Result<(), HostError> {
        #[cfg(windows)]
        {
            self.show_with_spawner(spawn_privacy_window)
        }
        #[cfg(not(windows))]
        {
            self.show_with_spawner(|| {
                Err(HostError::Display(
                    "PrivacyScreen Win32 overlay requires Windows".into(),
                ))
            })
        }
    }

    #[cfg(windows)]
    fn show_with_spawner<F>(&self, spawner: F) -> Result<(), HostError>
    where
        F: FnOnce() -> Result<WinPrivacyThread, HostError>,
    {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.active {
                return Ok(());
            }
            if self.headless_only {
                guard.active = true;
                return Ok(());
            }
        }

        // WIN-08: Fail closed — never claim privacy_screen is active if Win32 window creation
        // or SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) fails.
        match spawner() {
            Ok(t) => {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.thread = Some(t);
                guard.active = true;
                Ok(())
            }
            Err(err) => {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.active = false;
                guard.thread = None;
                tracing::warn!(%err, "PrivacyScreen Win32 overlay failed; rolling back active state");
                Err(err)
            }
        }
    }

    #[cfg(not(windows))]
    fn show_with_spawner<F>(&self, spawner: F) -> Result<(), HostError>
    where
        F: FnOnce() -> Result<(), HostError>,
    {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.active {
                return Ok(());
            }
            if self.headless_only {
                guard.active = true;
                return Ok(());
            }
        }
        match spawner() {
            Ok(()) => {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.active = true;
                Ok(())
            }
            Err(err) => {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.active = false;
                Err(err)
            }
        }
    }

    pub fn hide(&self) -> Result<(), HostError> {
        let _op = self.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(windows)]
        let thread = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.active = false;
            guard.thread.take()
        };
        // Drop WinPrivacyThread (PostMessageW(WM_CLOSE) + join) AFTER releasing `self.state`.
        #[cfg(windows)]
        drop(thread);
        #[cfg(not(windows))]
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.active = false;
        }
        Ok(())
    }
}

impl Drop for PrivacyScreen {
    fn drop(&mut self) {
        let _ = self.hide();
    }
}

#[cfg(windows)]
fn spawn_privacy_window() -> Result<WinPrivacyThread, HostError> {
    use std::sync::mpsc;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{GetStockObject, BLACK_BRUSH, HBRUSH};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetSystemMetrics, PostQuitMessage, RegisterClassW, SetLayeredWindowAttributes,
        SetWindowDisplayAffinity, SetWindowPos, ShowWindow, TranslateMessage, HWND_TOPMOST,
        LWA_ALPHA, MSG, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WM_CLOSE,
        WM_DESTROY, WM_DISPLAYCHANGE, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_DISPLAYCHANGE | WM_PRIVACY_SYNC_BOUNDS => {
                let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
                let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
                let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
                let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    vx,
                    vy,
                    vw,
                    vh,
                    SWP_NOACTIVATE,
                );
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    let (tx, rx) = mpsc::channel::<Result<isize, String>>();
    let join = std::thread::Builder::new()
        .name("host-privacy-screen".into())
        .spawn(move || unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let class_name = w!("HostPrivacyBlackoutWnd");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: class_name,
                hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);

            let hwnd = match CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_TRANSPARENT
                    | WS_EX_LAYERED,
                class_name,
                PCWSTR::null(),
                WS_POPUP,
                vx,
                vy,
                vw,
                vh,
                None,
                None,
                Some(hinst.into()),
                None,
            ) {
                Ok(h) if !h.0.is_null() => h,
                Ok(_) => {
                    let _ = tx.send(Err("CreateWindowExW returned null HWND".into()));
                    return;
                }
                Err(e) => {
                    let _ = tx.send(Err(format!("CreateWindowExW failed: {e}")));
                    return;
                }
            };

            if let Err(e) = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) {
                let _ = DestroyWindow(hwnd);
                let _ = tx.send(Err(format!(
                    "SetLayeredWindowAttributes(LWA_ALPHA=255) failed: {e}"
                )));
                return;
            }

            if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
                let _ = DestroyWindow(hwnd);
                let _ = tx.send(Err(format!(
                    "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed: {e}"
                )));
                return;
            }

            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = tx.send(Ok(hwnd.0 as isize));

            let mut msg = MSG::default();
            loop {
                let ret = GetMessageW(&mut msg, None, 0, 0).0;
                if ret <= 0 {
                    if ret < 0 {
                        tracing::debug!(
                            err = %std::io::Error::last_os_error(),
                            "GetMessageW failed in PrivacyScreen thread"
                        );
                    }
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .map_err(|e| HostError::Display(format!("failed to spawn PrivacyScreen thread: {e}")))?;

    match rx.recv() {
        Ok(Ok(hwnd_raw)) => Ok(WinPrivacyThread {
            hwnd_raw,
            join: Some(join),
        }),
        Ok(Err(e)) => {
            let _ = join.join();
            Err(HostError::Display(e))
        }
        Err(e) => {
            let _ = join.join();
            Err(HostError::Display(format!(
                "PrivacyScreen thread exited before ready: {e}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privacy_screen_headless_toggle_and_drop_cleanup() {
        let p = PrivacyScreen::new(true);
        assert!(!p.is_active());
        p.show().unwrap();
        assert!(p.is_active());
        p.show().unwrap(); // idempotent
        assert!(p.is_active());
        p.hide().unwrap();
        assert!(!p.is_active());
    }

    #[cfg(windows)]
    #[test]
    fn privacy_hide_does_not_deadlock_when_joined_thread_reads_state() {
        use std::sync::Arc;
        use std::time::Duration;

        let p = Arc::new(PrivacyScreen::new(false));
        let p_for_thread = Arc::clone(&p);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        p.show_with_spawner(|| {
            let join = std::thread::spawn(move || {
                ready_rx.recv().unwrap();
                // Would deadlock if `hide()` held `self.state` while joining this thread.
                let _ = p_for_thread.is_active();
            });
            Ok(WinPrivacyThread {
                hwnd_raw: 0,
                join: Some(join),
            })
        })
        .unwrap();
        assert!(p.is_active());
        ready_tx.send(()).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let p_hide = Arc::clone(&p);
        std::thread::spawn(move || {
            p_hide.hide().unwrap();
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("hide() deadlocked while joining privacy thread");
        assert!(!p.is_active());
    }
}
