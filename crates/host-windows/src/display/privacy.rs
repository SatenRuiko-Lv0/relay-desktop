use std::sync::Mutex;

use crate::error::HostError;

/// Capture-excluded local privacy blackout overlay (`SetWindowDisplayAffinity(..., WDA_EXCLUDEFROMCAPTURE)`).
///
/// In `--mock-capture` or headless/Session-0 environments where creating a desktop window is
/// unavailable or undesirable, `PrivacyScreen` still tracks logical state deterministically
/// and cleans up cleanly on `hide()` / `Drop`.
pub struct PrivacyScreen {
    headless_only: bool,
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

impl PrivacyScreen {
    pub fn new(headless_only: bool) -> Self {
        Self {
            headless_only,
            state: Mutex::new(PrivacyInner {
                active: false,
                #[cfg(windows)]
                thread: None,
            }),
        }
    }

    pub fn is_active(&self) -> bool {
        self.state.lock().unwrap().active
    }

    pub fn set_active(&self, active: bool) -> Result<(), HostError> {
        if active {
            self.show()
        } else {
            self.hide()
        }
    }

    pub fn show(&self) -> Result<(), HostError> {
        let mut guard = self.state.lock().unwrap();
        if guard.active {
            return Ok(());
        }
        guard.active = true;
        if self.headless_only {
            return Ok(());
        }

        #[cfg(windows)]
        {
            match spawn_privacy_window() {
                Ok(t) => {
                    guard.thread = Some(t);
                }
                Err(err) => {
                    tracing::warn!(%err, "PrivacyScreen Win32 overlay unavailable in current session; tracking logical blackout state");
                }
            }
        }
        Ok(())
    }

    pub fn hide(&self) -> Result<(), HostError> {
        let mut guard = self.state.lock().unwrap();
        guard.active = false;
        #[cfg(windows)]
        {
            guard.thread.take();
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
        SetWindowDisplayAffinity, ShowWindow, TranslateMessage, LWA_ALPHA, MSG,
        SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WM_CLOSE, WM_DESTROY, WNDCLASSW,
        WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
        WS_POPUP,
    };

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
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
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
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
}
