//! Windows system power/lock actions, lock-screen state detection, UIPI elevated-window
//! detection, and the optional `RelayDesktopService` (`LocalSystem`) helper for:
//! 1. One-tap Windows Lock Screen (`winsta0\Winlogon`) unlock using an E2EE credential
//!    stored hardware-encrypted locally on the user's phone (never persisted on host).
//! 2. UIPI-free input delivery (`SendInput`) when targeting elevated (`HIGH_ADMIN`) windows
//!    such as Task Manager (`Taskmgr.exe`), Registry Editor, UAC prompts, or admin terminals.
//!
//! By default, `relay-host-app.exe` installs and runs completely non-elevated (zero UAC).
//! Users may optionally enable `RelayDesktopService` once via standard Windows UAC consent.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub const SERVICE_NAME: &str = "RelayDesktopService";
pub const SERVICE_DISPLAY_NAME: &str = "Relay Desktop Enhancement Service";
pub const SERVICE_PIPE_NAME: &str = r"\\.\pipe\RelayDesktopSvc";

const SERVICE_STATUS_CACHE_TTL: Duration = Duration::from_secs(5);
const UNLOCK_RATE_LIMIT: Duration = Duration::from_millis(2500);

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub installed: bool,
    pub running: bool,
    pub pipe_ready: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ServiceRequest {
    Ping,
    Unlock { credential: String },
    MouseMoveAbs { vdx: i32, vdy: i32 },
    MouseMoveRel { dx: i32, dy: i32 },
    MouseButton { button: u8, pressed: bool },
    MouseWheel { dx: i16, dy: i16 },
    KeyEvent { scancode: u16, vk: u16, pressed: bool },
    UnicodeText { text: String },
    ClickAbs { vdx: i32, vdy: i32, button: u8 },
}

impl std::fmt::Debug for ServiceRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ping => f.write_str("ServiceRequest::Ping"),
            Self::Unlock { .. } => f.write_str("ServiceRequest::Unlock([REDACTED])"),
            Self::MouseMoveAbs { vdx, vdy } => {
                f.debug_struct("MouseMoveAbs").field("vdx", vdx).field("vdy", vdy).finish()
            }
            Self::MouseMoveRel { dx, dy } => {
                f.debug_struct("MouseMoveRel").field("dx", dx).field("dy", dy).finish()
            }
            Self::MouseButton { button, pressed } => f
                .debug_struct("MouseButton")
                .field("button", button)
                .field("pressed", pressed)
                .finish(),
            Self::MouseWheel { dx, dy } => {
                f.debug_struct("MouseWheel").field("dx", dx).field("dy", dy).finish()
            }
            Self::KeyEvent {
                scancode,
                vk,
                pressed,
            } => f
                .debug_struct("KeyEvent")
                .field("scancode", scancode)
                .field("vk", vk)
                .field("pressed", pressed)
                .finish(),
            Self::UnicodeText { text } => f
                .debug_struct("UnicodeText")
                .field("len", &text.len())
                .finish(),
            Self::ClickAbs { vdx, vdy, button } => f
                .debug_struct("ClickAbs")
                .field("vdx", vdx)
                .field("vdy", vdy)
                .field("button", button)
                .finish(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceResponse {
    pub ok: bool,
    #[serde(default)]
    pub message: Option<String>,
}

impl ServiceResponse {
    pub fn ok() -> Self {
        Self {
            ok: true,
            message: None,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: Some(msg.into()),
        }
    }
}

/// Zeroes a sensitive UTF-8 credential string's backing bytes in place before dropping.
pub fn zeroize_string(s: &mut String) {
    // SAFETY: writing zeros to every byte produces valid UTF-8 (all NULs) before `clear()`.
    unsafe {
        let bytes = s.as_bytes_mut();
        for b in bytes.iter_mut() {
            std::ptr::write_volatile(b, 0);
        }
    }
    s.clear();
}

static SVC_CACHE: OnceLock<Mutex<Option<(Instant, ServiceStatus)>>> = OnceLock::new();
static SVC_PROBE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

fn svc_cache_cell() -> &'static Mutex<Option<(Instant, ServiceStatus)>> {
    SVC_CACHE.get_or_init(|| Mutex::new(None))
}

fn store_svc_cache(status: ServiceStatus) -> ServiceStatus {
    if let Ok(mut guard) = svc_cache_cell().lock() {
        *guard = Some((Instant::now(), status.clone()));
    }
    status
}

/// Non-blocking cached service status for hot IPC `/host/state` polls.
pub fn cached_service_status() -> ServiceStatus {
    let (cached, needs_refresh) = match svc_cache_cell().lock() {
        Ok(guard) => match guard.as_ref() {
            Some((ts, st)) => (st.clone(), ts.elapsed() >= SERVICE_STATUS_CACHE_TTL),
            None => (ServiceStatus::default(), true),
        },
        Err(_) => (ServiceStatus::default(), false),
    };
    if needs_refresh
        && SVC_PROBE_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        let _ = std::thread::Builder::new()
            .name("relay-svc-probe".into())
            .spawn(|| {
                let st = query_service_status_uncached();
                store_svc_cache(st);
                SVC_PROBE_IN_FLIGHT.store(false, Ordering::Release);
            });
    }
    cached
}

/// Synchronously refreshes and caches the optional `RelayDesktopService` status.
pub fn refresh_service_status() -> ServiceStatus {
    store_svc_cache(query_service_status_uncached())
}

/// Immediately locks the Windows workstation (`LockWorkStation()`, works non-elevated).
pub fn lock_workstation() -> Result<(), String> {
    #[cfg(windows)]
    {
        win_impl::lock_workstation()
    }
    #[cfg(not(windows))]
    {
        Err("lock_workstation is only supported on Windows".into())
    }
}

/// Immediately restarts Windows (`shutdown.exe /r /t 0`, works non-elevated).
pub fn restart_computer() -> Result<(), String> {
    #[cfg(windows)]
    {
        win_impl::run_shutdown_exe(&["/r", "/t", "0"])
    }
    #[cfg(not(windows))]
    {
        Err("restart_computer is only supported on Windows".into())
    }
}

/// Immediately shuts down Windows (`shutdown.exe /s /t 0`, works non-elevated).
pub fn shutdown_computer() -> Result<(), String> {
    #[cfg(windows)]
    {
        win_impl::run_shutdown_exe(&["/s", "/t", "0"])
    }
    #[cfg(not(windows))]
    {
        Err("shutdown_computer is only supported on Windows".into())
    }
}

/// Returns `true` when the active Windows interactive session is locked (`Winlogon` / lock screen).
pub fn is_session_locked() -> bool {
    #[cfg(windows)]
    {
        win_impl::is_session_locked(None)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Returns `true` when the current host process is non-elevated AND the target window
/// (at `screen_pt` or the foreground window) runs at High/System integrity (UIPI protected),
/// such as Task Manager (`Taskmgr.exe`) or an elevated terminal/IDE.
pub fn is_target_window_elevated(screen_pt: Option<(i32, i32)>) -> bool {
    #[cfg(windows)]
    {
        if crate::control::is_process_elevated() {
            return false;
        }
        win_impl::is_target_window_elevated(screen_pt)
    }
    #[cfg(not(windows))]
    {
        let _ = screen_pt;
        false
    }
}

/// Returns `true` if `RelayDesktopService` is reachable over its local Named Pipe.
pub fn ping_service() -> bool {
    #[cfg(windows)]
    {
        win_impl::send_pipe_request(&ServiceRequest::Ping)
            .map(|r| r.ok)
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Requests `RelayDesktopService` to unlock the locked Windows console session using `credential`.
pub fn request_service_unlock(credential: &str) -> Result<(), String> {
    if credential.is_empty() || credential.len() > core_proto::MAX_UNLOCK_CREDENTIAL_LEN {
        return Err("无效的解锁密码长度".into());
    }
    #[cfg(windows)]
    {
        let mut req = ServiceRequest::Unlock {
            credential: credential.to_owned(),
        };
        let res = win_impl::send_pipe_request(&req);
        if let ServiceRequest::Unlock { ref mut credential } = req {
            zeroize_string(credential);
        }
        match res {
            Ok(resp) if resp.ok => Ok(()),
            Ok(resp) => Err(resp.message.unwrap_or_else(|| "解锁失败，请重试".into())),
            Err(_) => Err("请先在电脑端开启「系统增强服务」后再一键解锁".into()),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = credential;
        Err("仅支持 Windows 主机".into())
    }
}

/// Forwards a UIPI-protected input event through `RelayDesktopService` (`< 0.2 ms` local pipe).
pub fn forward_service_input(req: &ServiceRequest) -> Result<(), String> {
    #[cfg(windows)]
    {
        let resp = win_impl::send_pipe_request(req)?;
        if resp.ok {
            Ok(())
        } else {
            Err(resp.message.unwrap_or_else(|| "service rejected input".into()))
        }
    }
    #[cfg(not(windows))]
    {
        let _ = req;
        Err("unsupported platform".into())
    }
}

pub fn query_service_status_uncached() -> ServiceStatus {
    #[cfg(windows)]
    {
        win_impl::query_service_status_uncached()
    }
    #[cfg(not(windows))]
    {
        ServiceStatus::default()
    }
}

/// Launches `relay-host-app.exe --install-service` via standard Windows UAC consent (`runas`).
pub fn prompt_install_service() -> Result<(), String> {
    #[cfg(windows)]
    {
        win_impl::shell_execute_self_elevated("--install-service")
    }
    #[cfg(not(windows))]
    {
        Err("only supported on Windows".into())
    }
}

/// Launches `relay-host-app.exe --uninstall-service` via standard Windows UAC consent (`runas`).
pub fn prompt_uninstall_service() -> Result<(), String> {
    #[cfg(windows)]
    {
        win_impl::shell_execute_self_elevated("--uninstall-service")
    }
    #[cfg(not(windows))]
    {
        Err("only supported on Windows".into())
    }
}

/// Installs and starts `RelayDesktopService` (`LocalSystem`, Auto-Start). Must run elevated.
pub fn run_install_service_cli() -> Result<(), String> {
    #[cfg(windows)]
    {
        win_impl::run_install_service_cli()
    }
    #[cfg(not(windows))]
    {
        Err("only supported on Windows".into())
    }
}

/// Stops and removes `RelayDesktopService`. Must run elevated.
pub fn run_uninstall_service_cli() -> Result<(), String> {
    #[cfg(windows)]
    {
        win_impl::run_uninstall_service_cli()
    }
    #[cfg(not(windows))]
    {
        Err("only supported on Windows".into())
    }
}

/// Runs as the Windows Service (`LocalSystem`) entrypoint (`--service`).
pub fn run_windows_service() -> Result<(), String> {
    #[cfg(windows)]
    {
        win_impl::run_windows_service()
    }
    #[cfg(not(windows))]
    {
        Err("only supported on Windows".into())
    }
}

/// Internal `SYSTEM` helper executed on `winsta0\Winlogon` (`--unlock-winlogon-worker`).
pub fn run_unlock_winlogon_worker() -> Result<(), String> {
    #[cfg(windows)]
    {
        win_impl::run_unlock_winlogon_worker()
    }
    #[cfg(not(windows))]
    {
        Err("only supported on Windows".into())
    }
}

/// Internal `SYSTEM` helper executed in the active console session on `winsta0\Default`
/// (`--uipi-input-worker`) to deliver UIPI-free input to elevated windows like Task Manager.
pub fn run_uipi_input_worker() -> Result<(), String> {
    #[cfg(windows)]
    {
        win_impl::run_uipi_input_worker()
    }
    #[cfg(not(windows))]
    {
        Err("only supported on Windows".into())
    }
}

#[cfg(windows)]
mod win_impl {
    use std::ffi::OsStr;
    use std::fs::{File, OpenOptions};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_ACCESS_DENIED, ERROR_PIPE_CONNECTED, HANDLE,
        HLOCAL, HWND, INVALID_HANDLE_VALUE, POINT,
    };
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{
        DuplicateTokenEx, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
        SecurityImpersonation, SetTokenInformation, TokenIntegrityLevel, TokenPrimary,
        TokenSessionId, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_ALL_ACCESS,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
    };
    use windows::Win32::Storage::FileSystem::{
        FlushFileBuffers, PIPE_ACCESS_DUPLEX,
    };
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, CreatePipe, DisconnectNamedPipe,
        GetNamedPipeClientProcessId, WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
        PIPE_WAIT,
    };
    use windows::Win32::System::Power::{
        SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    };
    use windows::Win32::System::RemoteDesktop::{
        ProcessIdToSessionId, WTSFreeMemory, WTSGetActiveConsoleSessionId,
        WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW, WTS_CURRENT_SERVER_HANDLE,
        WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK,
    };
    use windows::Win32::System::Services::{
        RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
        SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE,
        SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING, SERVICE_START_PENDING,
        SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOPPED, SERVICE_STOP_PENDING,
        SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    };
    use windows::Win32::System::Shutdown::LockWorkStation;
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_ACCESS_FLAGS,
        DESKTOP_READOBJECTS, UOI_NAME,
    };
    use windows::Win32::System::Threading::{
        CreateProcessAsUserW, GetCurrentProcess, OpenProcess, OpenProcessToken, TerminateProcess,
        WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_INFORMATION,
        PROCESS_QUERY_LIMITED_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, VkKeyScanW, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
        KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
        KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
        MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
        MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY, VK_A,
        VK_BACK, VK_CONTROL, VK_MENU, VK_RETURN, VK_SHIFT, VK_SPACE,
    };
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId, WindowFromPoint,
        GA_ROOT, SW_HIDE,
    };

    use super::*;
    use crate::autostart::decode_command_text;
    use crate::control::mouse_key::{split_extended_scancode, sync_thread_desktop};

    const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;
    const HIGH_INTEGRITY_RID: u32 = 0x3000;
    /// Restricts Named Pipe to LocalSystem (SY), Built-in Admins (BA), and Interactive User (IU).
    const PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)";

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub fn lock_workstation() -> Result<(), String> {
        unsafe { LockWorkStation().map_err(|e| format!("LockWorkStation failed: {e}")) }
    }

    pub fn run_shutdown_exe(args: &[&str]) -> Result<(), String> {
        let out = Command::new("shutdown.exe")
            .args(args)
            .creation_flags(CREATE_NO_WINDOW_FLAG)
            .output()
            .map_err(|e| format!("failed to launch shutdown.exe: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            let msg = decode_command_text(&out.stderr);
            Err(format!("shutdown.exe failed: {}", msg.trim()))
        }
    }

    pub fn is_session_locked(session_id: Option<u32>) -> bool {
        let sid = session_id.unwrap_or(WTS_CURRENT_SESSION);
        unsafe {
            let mut ptr: PWSTR = PWSTR::null();
            let mut bytes: u32 = 0;
            if WTSQuerySessionInformationW(
                Some(WTS_CURRENT_SERVER_HANDLE),
                sid,
                WTSSessionInfoEx,
                &mut ptr,
                &mut bytes,
            )
            .is_ok()
                && !ptr.is_null()
                && (bytes as usize) >= std::mem::size_of::<WTSINFOEXW>()
            {
                let info = &*(ptr.0 as *const WTSINFOEXW);
                let locked = if info.Level == 1 {
                    let flags = info.Data.WTSInfoExLevel1.SessionFlags;
                    (flags as u32) == WTS_SESSIONSTATE_LOCK
                } else {
                    false
                };
                WTSFreeMemory(ptr.0 as *mut _);
                return locked;
            }
            if !ptr.is_null() {
                WTSFreeMemory(ptr.0 as *mut _);
            }
            // Fallback: check if input desktop is inaccessible or named "Winlogon".
            if session_id.is_none() {
                match OpenInputDesktop(
                    Default::default(),
                    false,
                    DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0),
                ) {
                    Ok(hdesk) => {
                        let mut name_buf = [0u16; 128];
                        let mut needed = 0u32;
                        let is_winlogon = GetUserObjectInformationW(
                            HANDLE(hdesk.0),
                            UOI_NAME,
                            Some(name_buf.as_mut_ptr() as *mut _),
                            (name_buf.len() * 2) as u32,
                            Some(&mut needed),
                        )
                        .is_ok()
                            && {
                                let len = (needed as usize / 2).min(name_buf.len());
                                let s = String::from_utf16_lossy(&name_buf[..len]);
                                s.trim_end_matches('\0').eq_ignore_ascii_case("Winlogon")
                            };
                        let _ = CloseDesktop(hdesk);
                        return is_winlogon;
                    }
                    Err(_) => return true,
                }
            }
            false
        }
    }

    pub fn is_target_window_elevated(screen_pt: Option<(i32, i32)>) -> bool {
        unsafe {
            let hwnd: HWND = match screen_pt {
                Some((x, y)) => WindowFromPoint(POINT { x, y }),
                None => {
                    let mut pt = POINT::default();
                    if GetCursorPos(&mut pt).is_ok() {
                        let h = WindowFromPoint(pt);
                        if !h.0.is_null() {
                            h
                        } else {
                            GetForegroundWindow()
                        }
                    } else {
                        GetForegroundWindow()
                    }
                }
            };
            if hwnd.0.is_null() {
                return false;
            }
            let root = GetAncestor(hwnd, GA_ROOT);
            let target = if root.0.is_null() { hwnd } else { root };
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(target, Some(&mut pid));
            if pid == 0 {
                return false;
            }
            is_pid_elevated(pid)
        }
    }

    unsafe fn is_pid_elevated(pid: u32) -> bool {
        let proc = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            Err(e) => {
                // Access Denied on PROCESS_QUERY_LIMITED_INFORMATION means protected/SYSTEM process.
                return e.code() == ERROR_ACCESS_DENIED.to_hresult();
            }
        };
        let mut token = HANDLE::default();
        let tok_ok = OpenProcessToken(proc, TOKEN_QUERY, &mut token);
        let _ = CloseHandle(proc);
        if tok_ok.is_err() {
            return true;
        }
        let mut needed: u32 = 0;
        let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut needed);
        if needed == 0 || needed > 4096 {
            let _ = CloseHandle(token);
            return false;
        }
        let mut buf = vec![0u8; needed as usize];
        let elevated = if GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buf.as_mut_ptr() as *mut _),
            needed,
            &mut needed,
        )
        .is_ok()
        {
            let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
            if label.Label.Sid.is_invalid() {
                false
            } else {
                let count = *GetSidSubAuthorityCount(label.Label.Sid);
                if count > 0 {
                    let rid = *GetSidSubAuthority(label.Label.Sid, (count - 1) as u32);
                    rid >= HIGH_INTEGRITY_RID
                } else {
                    false
                }
            }
        } else {
            false
        };
        let _ = CloseHandle(token);
        elevated
    }

    pub fn query_service_status_uncached() -> ServiceStatus {
        let out = Command::new("sc.exe")
            .args(["query", SERVICE_NAME])
            .creation_flags(CREATE_NO_WINDOW_FLAG)
            .output();
        let (installed, running) = match out {
            Ok(o) if o.status.success() => {
                let text = decode_command_text(&o.stdout);
                let is_running = text.contains("RUNNING") || text.contains("4  ");
                (true, is_running)
            }
            _ => (false, false),
        };
        let pipe_ready = if running {
            send_pipe_request(&ServiceRequest::Ping)
                .map(|r| r.ok)
                .unwrap_or(false)
        } else {
            false
        };
        ServiceStatus {
            installed,
            running,
            pipe_ready,
        }
    }

    pub fn shell_execute_self_elevated(args: &str) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
        let verb = to_wide_null("runas");
        let file = to_wide_null(&exe.to_string_lossy());
        let params = to_wide_null(args);
        let hinst = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(file.as_ptr()),
                PCWSTR(params.as_ptr()),
                PCWSTR::null(),
                SW_HIDE,
            )
        };
        if (hinst.0 as isize) <= 32 {
            return Err("未获得管理员授权，操作已取消".into());
        }
        Ok(())
    }

    pub fn run_install_service_cli() -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
        let bin_path = format!("\"{}\" --service", exe.display());
        let _ = Command::new("sc.exe")
            .args(["stop", SERVICE_NAME])
            .creation_flags(CREATE_NO_WINDOW_FLAG)
            .output();
        std::thread::sleep(Duration::from_millis(300));
        let _ = Command::new("sc.exe")
            .args(["delete", SERVICE_NAME])
            .creation_flags(CREATE_NO_WINDOW_FLAG)
            .output();
        std::thread::sleep(Duration::from_millis(300));

        let create = Command::new("sc.exe")
            .args([
                "create",
                SERVICE_NAME,
                &format!("binPath= {bin_path}"),
                "start=",
                "auto",
                "DisplayName=",
                SERVICE_DISPLAY_NAME,
            ])
            .creation_flags(CREATE_NO_WINDOW_FLAG)
            .output()
            .map_err(|e| format!("sc create failed: {e}"))?;
        if !create.status.success() {
            return Err(format!(
                "sc create failed: {} {}",
                decode_command_text(&create.stdout).trim(),
                decode_command_text(&create.stderr).trim()
            ));
        }

        let _ = Command::new("sc.exe")
            .args([
                "description",
                SERVICE_NAME,
                "Enables Windows lock-screen one-tap unlock and elevated window control for Relay Desktop.",
            ])
            .creation_flags(CREATE_NO_WINDOW_FLAG)
            .output();

        let start = Command::new("sc.exe")
            .args(["start", SERVICE_NAME])
            .creation_flags(CREATE_NO_WINDOW_FLAG)
            .output()
            .map_err(|e| format!("sc start failed: {e}"))?;
        if !start.status.success() {
            let txt = decode_command_text(&start.stdout);
            if !txt.contains("RUNNING") {
                return Err(format!(
                    "sc start failed: {} {}",
                    txt.trim(),
                    decode_command_text(&start.stderr).trim()
                ));
            }
        }
        Ok(())
    }

    pub fn run_uninstall_service_cli() -> Result<(), String> {
        let _ = Command::new("sc.exe")
            .args(["stop", SERVICE_NAME])
            .creation_flags(CREATE_NO_WINDOW_FLAG)
            .output();
        std::thread::sleep(Duration::from_millis(350));
        let del = Command::new("sc.exe")
            .args(["delete", SERVICE_NAME])
            .creation_flags(CREATE_NO_WINDOW_FLAG)
            .output()
            .map_err(|e| format!("sc delete failed: {e}"))?;
        if del.status.success() {
            Ok(())
        } else {
            let msg = decode_command_text(&del.stdout);
            if msg.contains("1060") {
                Ok(())
            } else {
                Err(format!("sc delete failed: {}", msg.trim()))
            }
        }
    }

    /// Sends one JSON-line request over the hardened local Named Pipe with bounded wait.
    pub fn send_pipe_request(req: &ServiceRequest) -> Result<ServiceResponse, String> {
        let mut line = serde_json::to_string(req).map_err(|e| e.to_string())?;
        line.push('\n');

        let pipe_wide = to_wide_null(SERVICE_PIPE_NAME);
        let _ = unsafe { WaitNamedPipeW(PCWSTR(pipe_wide.as_ptr()), 1200) };

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(SERVICE_PIPE_NAME)
            .map_err(|e| format!("service pipe unavailable: {e}"))?;

        let write_res = file.write_all(line.as_bytes()).and_then(|_| file.flush());
        if matches!(req, ServiceRequest::Unlock { .. }) {
            zeroize_string(&mut line);
        }
        write_res.map_err(|e| format!("pipe write failed: {e}"))?;

        let mut reader = BufReader::new(file);
        let mut resp_line = String::new();
        reader
            .read_line(&mut resp_line)
            .map_err(|e| format!("pipe read failed: {e}"))?;
        serde_json::from_str(resp_line.trim())
            .map_err(|e| format!("invalid service response: {e}"))
    }

    // -------------------------------------------------------------------------
    // Windows Service (`LocalSystem`) implementation
    // -------------------------------------------------------------------------

    static SVC_STOP: AtomicBool = AtomicBool::new(false);
    static SVC_STATUS_HANDLE: OnceLock<Mutex<Option<isize>>> = OnceLock::new();

    fn status_handle_cell() -> &'static Mutex<Option<isize>> {
        SVC_STATUS_HANDLE.get_or_init(|| Mutex::new(None))
    }

    fn report_service_status(current_state: u32, exit_code: u32, wait_hint_ms: u32) {
        let raw = status_handle_cell().lock().ok().and_then(|g| *g);
        let Some(raw) = raw else { return };
        let controls = if current_state == SERVICE_RUNNING.0 {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE(
                current_state,
            ),
            dwControlsAccepted: controls,
            dwWin32ExitCode: exit_code,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: wait_hint_ms,
        };
        unsafe {
            let _ = SetServiceStatus(SERVICE_STATUS_HANDLE(raw as *mut _), &status);
        }
    }

    unsafe extern "system" fn service_ctrl_handler(
        control: u32,
        _event_type: u32,
        _event_data: *mut std::ffi::c_void,
        _context: *mut std::ffi::c_void,
    ) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                SVC_STOP.store(true, Ordering::Release);
                report_service_status(SERVICE_STOP_PENDING.0, 0, 3000);
                // Unblock ConnectNamedPipe by briefly touching the pipe.
                let _ = OpenOptions::new().read(true).write(true).open(SERVICE_PIPE_NAME);
                0
            }
            SERVICE_CONTROL_INTERROGATE => 0,
            _ => 0,
        }
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
        SVC_STOP.store(false, Ordering::Release);
        let name_wide = to_wide_null(SERVICE_NAME);
        let handle = match RegisterServiceCtrlHandlerExW(
            PCWSTR(name_wide.as_ptr()),
            Some(service_ctrl_handler),
            None,
        ) {
            Ok(h) => h,
            Err(_) => return,
        };
        if let Ok(mut g) = status_handle_cell().lock() {
            *g = Some(handle.0 as isize);
        }
        report_service_status(SERVICE_START_PENDING.0, 0, 3000);
        report_service_status(SERVICE_RUNNING.0, 0, 0);

        run_service_pipe_loop();

        report_service_status(SERVICE_STOPPED.0, 0, 0);
    }

    pub fn run_windows_service() -> Result<(), String> {
        let mut name_wide = to_wide_null(SERVICE_NAME);
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: PWSTR(name_wide.as_mut_ptr()),
                lpServiceProc: Some(service_main),
            },
            SERVICE_TABLE_ENTRYW {
                lpServiceName: PWSTR::null(),
                lpServiceProc: None,
            },
        ];
        unsafe {
            StartServiceCtrlDispatcherW(table.as_ptr())
                .map_err(|e| format!("StartServiceCtrlDispatcherW failed: {e}"))
        }
    }

    struct UipiWorkerBridge {
        session_id: u32,
        process_handle: HANDLE,
        stdin_write: File,
        stdout_read: BufReader<File>,
    }

    impl UipiWorkerBridge {
        fn spawn(session_id: u32) -> Result<Self, String> {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let (stdin_read, stdin_write) = create_inheritable_pipe(true)?;
            let (stdout_read, stdout_write) = create_inheritable_pipe(false)?;
            let proc_handle = spawn_system_in_session(
                session_id,
                "winsta0\\Default",
                &exe.to_string_lossy(),
                "--uipi-input-worker",
                stdin_read,
                Some(stdout_write),
            )?;
            unsafe {
                let _ = CloseHandle(stdin_read);
                let _ = CloseHandle(stdout_write);
            }
            let stdin_file = unsafe { File::from_raw_handle(stdin_write.0) };
            let stdout_file = unsafe { File::from_raw_handle(stdout_read.0) };
            Ok(Self {
                session_id,
                process_handle: proc_handle,
                stdin_write: stdin_file,
                stdout_read: BufReader::new(stdout_file),
            })
        }

        fn send(&mut self, req: &ServiceRequest) -> Result<ServiceResponse, String> {
            let mut line = serde_json::to_string(req).map_err(|e| e.to_string())?;
            line.push('\n');
            self.stdin_write
                .write_all(line.as_bytes())
                .and_then(|_| self.stdin_write.flush())
                .map_err(|e| format!("worker stdin write failed: {e}"))?;
            let mut resp = String::new();
            let n = self
                .stdout_read
                .read_line(&mut resp)
                .map_err(|e| format!("worker stdout read failed: {e}"))?;
            if n == 0 {
                return Err("worker exited".into());
            }
            serde_json::from_str(resp.trim()).map_err(|e| e.to_string())
        }
    }

    impl Drop for UipiWorkerBridge {
        fn drop(&mut self) {
            unsafe {
                let _ = TerminateProcess(self.process_handle, 0);
                let _ = CloseHandle(self.process_handle);
            }
        }
    }

    fn run_service_pipe_loop() {
        let pipe_wide = to_wide_null(SERVICE_PIPE_NAME);
        let sddl_wide = to_wide_null(PIPE_SDDL);
        let mut last_unlock_at: Option<Instant> = None;
        let mut uipi_worker: Option<UipiWorkerBridge> = None;

        while !SVC_STOP.load(Ordering::Acquire) {
            let mut sd = PSECURITY_DESCRIPTOR::default();
            let sd_ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(sddl_wide.as_ptr()),
                    SDDL_REVISION_1,
                    &mut sd,
                    None,
                )
                .is_ok()
            };
            if !sd_ok {
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: false.into(),
            };
            let pipe = unsafe {
                CreateNamedPipeW(
                    PCWSTR(pipe_wide.as_ptr()),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    4,
                    4096,
                    4096,
                    0,
                    Some(&sa),
                )
            };
            unsafe {
                let _ = LocalFree(Some(HLOCAL(sd.0)));
            }
            if pipe == INVALID_HANDLE_VALUE || pipe.is_invalid() {
                std::thread::sleep(Duration::from_millis(250));
                continue;
            }

            let connected = unsafe {
                match ConnectNamedPipe(pipe, None) {
                    Ok(()) => true,
                    Err(_) => GetLastError() == ERROR_PIPE_CONNECTED,
                }
            };
            if !connected || SVC_STOP.load(Ordering::Acquire) {
                unsafe {
                    let _ = CloseHandle(pipe);
                }
                continue;
            }

            // Verify caller belongs to the active console session.
            let active_sid = unsafe { WTSGetActiveConsoleSessionId() };
            let caller_ok = verify_pipe_caller_session(pipe, active_sid);
            let mut pipe_file = unsafe { File::from_raw_handle(pipe.0) };

            if !caller_ok {
                let _ = write_json_line(&mut pipe_file, &ServiceResponse::err("unauthorized session"));
                unsafe {
                    let _ = DisconnectNamedPipe(HANDLE(pipe_file.as_raw_handle()));
                }
                continue;
            }

            let mut raw_line = String::new();
            let read_ok = {
                let mut reader = BufReader::new(&pipe_file);
                reader.read_line(&mut raw_line).is_ok()
            };
            let resp = if !read_ok || raw_line.len() > 2048 {
                ServiceResponse::err("invalid request")
            } else {
                match serde_json::from_str::<ServiceRequest>(raw_line.trim()) {
                    Ok(ServiceRequest::Ping) => ServiceResponse::ok(),
                    Ok(ServiceRequest::Unlock { mut credential }) => {
                        let r = handle_service_unlock(active_sid, &credential, &mut last_unlock_at);
                        zeroize_string(&mut credential);
                        r
                    }
                    Ok(input_req) => handle_service_uipi_input(active_sid, &input_req, &mut uipi_worker),
                    Err(_) => ServiceResponse::err("malformed request"),
                }
            };
            zeroize_string(&mut raw_line);
            let _ = write_json_line(&mut pipe_file, &resp);
            unsafe {
                let _ = FlushFileBuffers(HANDLE(pipe_file.as_raw_handle()));
                let _ = DisconnectNamedPipe(HANDLE(pipe_file.as_raw_handle()));
            }
        }
    }

    fn verify_pipe_caller_session(pipe: HANDLE, active_sid: u32) -> bool {
        if active_sid == u32::MAX {
            return false;
        }
        unsafe {
            let mut pid: u32 = 0;
            if GetNamedPipeClientProcessId(pipe, &mut pid).is_err() || pid == 0 {
                return false;
            }
            let mut client_sid: u32 = u32::MAX;
            if ProcessIdToSessionId(pid, &mut client_sid).is_err() {
                return false;
            }
            client_sid == active_sid
        }
    }

    fn write_json_line(file: &mut File, resp: &ServiceResponse) -> std::io::Result<()> {
        let mut s = serde_json::to_string(resp).unwrap_or_else(|_| "{\"ok\":false}".into());
        s.push('\n');
        file.write_all(s.as_bytes())?;
        file.flush()
    }

    fn handle_service_unlock(
        active_sid: u32,
        credential: &str,
        last_unlock_at: &mut Option<Instant>,
    ) -> ServiceResponse {
        if active_sid == u32::MAX {
            return ServiceResponse::err("当前没有活跃的本地桌面会话");
        }
        if !is_session_locked(Some(active_sid)) {
            return ServiceResponse::ok();
        }
        if let Some(prev) = *last_unlock_at {
            if prev.elapsed() < UNLOCK_RATE_LIMIT {
                return ServiceResponse::err("解锁请求过于频繁，请稍候重试");
            }
        }
        *last_unlock_at = Some(Instant::now());

        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => return ServiceResponse::err(format!("cannot locate exe: {e}")),
        };
        let (stdin_read, stdin_write) = match create_inheritable_pipe(true) {
            Ok(p) => p,
            Err(e) => return ServiceResponse::err(e),
        };
        let proc = match spawn_system_in_session(
            active_sid,
            "winsta0\\Winlogon",
            &exe.to_string_lossy(),
            "--unlock-winlogon-worker",
            stdin_read,
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                unsafe {
                    let _ = CloseHandle(stdin_read);
                    let _ = CloseHandle(stdin_write);
                }
                return ServiceResponse::err(format!("启动锁屏解锁进程失败: {e}"));
            }
        };
        unsafe {
            let _ = CloseHandle(stdin_read);
        }
        {
            let mut stdin_file = unsafe { File::from_raw_handle(stdin_write.0) };
            let mut payload = format!("{credential}\n");
            let _ = stdin_file.write_all(payload.as_bytes());
            let _ = stdin_file.flush();
            zeroize_string(&mut payload);
        }

        unsafe {
            let _ = WaitForSingleObject(proc, 6000);
            let _ = CloseHandle(proc);
        }

        // Poll up to 2.2 s for Windows LogonUI to finish unlocking.
        let deadline = Instant::now() + Duration::from_millis(2200);
        while Instant::now() < deadline {
            if !is_session_locked(Some(active_sid)) {
                return ServiceResponse::ok();
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        if !is_session_locked(Some(active_sid)) {
            ServiceResponse::ok()
        } else {
            ServiceResponse::err("解锁未成功，请核对 Windows 密码或 PIN 后重试")
        }
    }

    fn handle_service_uipi_input(
        active_sid: u32,
        req: &ServiceRequest,
        worker_slot: &mut Option<UipiWorkerBridge>,
    ) -> ServiceResponse {
        if active_sid == u32::MAX {
            return ServiceResponse::err("no active console session");
        }
        let needs_spawn = match worker_slot {
            Some(w) => w.session_id != active_sid,
            None => true,
        };
        if needs_spawn {
            *worker_slot = UipiWorkerBridge::spawn(active_sid).ok();
        }
        if let Some(ref mut w) = worker_slot {
            if let Ok(r) = w.send(req) {
                return r;
            }
        }
        // Retry once after respawning in case the previous worker died on desktop switch.
        *worker_slot = UipiWorkerBridge::spawn(active_sid).ok();
        match worker_slot {
            Some(ref mut w) => w
                .send(req)
                .unwrap_or_else(ServiceResponse::err),
            None => ServiceResponse::err("failed to start UIPI input worker"),
        }
    }

    fn create_inheritable_pipe(inherit_read: bool) -> Result<(HANDLE, HANDLE), String> {
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: true.into(),
        };
        let mut r = HANDLE::default();
        let mut w = HANDLE::default();
        unsafe {
            CreatePipe(&mut r, &mut w, Some(&sa), 4096)
                .map_err(|e| format!("CreatePipe failed: {e}"))?;
            let non_inherit = if inherit_read { w } else { r };
            let _ = windows::Win32::Foundation::SetHandleInformation(
                non_inherit,
                windows::Win32::Foundation::HANDLE_FLAG_INHERIT.0,
                windows::Win32::Foundation::HANDLE_FLAGS(0),
            );
        }
        Ok((r, w))
    }

    fn spawn_system_in_session(
        session_id: u32,
        desktop_name: &str,
        exe_path: &str,
        arg: &str,
        stdin_handle: HANDLE,
        stdout_handle: Option<HANDLE>,
    ) -> Result<HANDLE, String> {
        unsafe {
            let mut self_tok = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut self_tok)
                .map_err(|e| format!("OpenProcessToken failed: {e}"))?;
            let mut dup_tok = HANDLE::default();
            let dup_res = DuplicateTokenEx(
                self_tok,
                TOKEN_ALL_ACCESS,
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut dup_tok,
            );
            let _ = CloseHandle(self_tok);
            dup_res.map_err(|e| format!("DuplicateTokenEx failed: {e}"))?;

            let set_res = SetTokenInformation(
                dup_tok,
                TokenSessionId,
                &session_id as *const u32 as *const _,
                std::mem::size_of::<u32>() as u32,
            );
            if let Err(e) = set_res {
                let _ = CloseHandle(dup_tok);
                return Err(format!("SetTokenInformation(TokenSessionId) failed: {e}"));
            }

            let mut desktop_wide = to_wide_null(desktop_name);
            let mut cmd_wide = to_wide_null(&format!("\"{exe_path}\" {arg}"));
            let si = STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(desktop_wide.as_mut_ptr()),
                dwFlags: STARTF_USESTDHANDLES,
                hStdInput: stdin_handle,
                hStdOutput: stdout_handle.unwrap_or_default(),
                hStdError: HANDLE::default(),
                ..Default::default()
            };
            let mut pi = PROCESS_INFORMATION::default();
            let created = CreateProcessAsUserW(
                Some(dup_tok),
                PCWSTR::null(),
                Some(PWSTR(cmd_wide.as_mut_ptr())),
                None,
                None,
                true,
                CREATE_NO_WINDOW,
                None,
                PCWSTR::null(),
                &si,
                &mut pi,
            );
            let _ = CloseHandle(dup_tok);
            created.map_err(|e| format!("CreateProcessAsUserW failed: {e}"))?;
            let _ = CloseHandle(pi.hThread);
            Ok(pi.hProcess)
        }
    }

    // -------------------------------------------------------------------------
    // In-Session `SYSTEM` Workers (`--unlock-winlogon-worker` & `--uipi-input-worker`)
    // -------------------------------------------------------------------------

    pub fn run_unlock_winlogon_worker() -> Result<(), String> {
        let mut credential = String::new();
        std::io::stdin()
            .read_to_string(&mut credential)
            .map_err(|e| e.to_string())?;
        let trimmed_len = credential.trim_end_matches(&['\r', '\n'][..]).len();
        credential.truncate(trimmed_len);
        if credential.is_empty() {
            return Ok(());
        }

        let _ = sync_thread_desktop();
        unsafe {
            let _ = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        }

        // Wake monitor + dismiss Windows 10/11 Lock Screen spotlight curtain.
        send_rel_nudge();
        std::thread::sleep(Duration::from_millis(80));
        tap_vk(VK_SPACE.0);
        std::thread::sleep(Duration::from_millis(450));

        // Clear any stray space if the password/PIN box was already focused before Space.
        send_ctrl_a();
        std::thread::sleep(Duration::from_millis(40));
        tap_vk(VK_BACK.0);
        std::thread::sleep(Duration::from_millis(80));

        // Type credential character by character so LogonUI never drops keystrokes.
        for ch in credential.chars() {
            type_credential_char(ch);
            std::thread::sleep(Duration::from_millis(14));
        }
        zeroize_string(&mut credential);

        // Wait briefly to see if Windows Hello PIN auto-submitted and unlocked the session!
        // Only press Enter if Windows is STILL locked (regular password login).
        std::thread::sleep(Duration::from_millis(380));
        if is_session_locked(None) {
            tap_vk(VK_RETURN.0);
        }
        Ok(())
    }

    pub fn run_uipi_input_worker() -> Result<(), String> {
        let stdin = std::io::stdin();
        let mut stdout = std::io::stdout();
        let mut line = String::new();
        loop {
            line.clear();
            let n = stdin.read_line(&mut line).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            let _ = sync_thread_desktop();
            let resp = match serde_json::from_str::<ServiceRequest>(line.trim()) {
                Ok(req) => execute_uipi_input(&req),
                Err(e) => ServiceResponse::err(e.to_string()),
            };
            let out = serde_json::to_string(&resp).unwrap_or_else(|_| "{\"ok\":false}".into());
            writeln!(stdout, "{out}").map_err(|e| e.to_string())?;
            stdout.flush().map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn execute_uipi_input(req: &ServiceRequest) -> ServiceResponse {
        match req {
            ServiceRequest::MouseMoveAbs { vdx, vdy } => {
                let inp = INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: *vdx,
                            dy: *vdy,
                            mouseData: 0,
                            dwFlags: MOUSEEVENTF_MOVE
                                | MOUSEEVENTF_ABSOLUTE
                                | MOUSEEVENTF_VIRTUALDESK,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                unsafe {
                    SendInput(&[inp], std::mem::size_of::<INPUT>() as i32);
                }
                ServiceResponse::ok()
            }
            ServiceRequest::MouseMoveRel { dx, dy } => {
                let inp = INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: *dx,
                            dy: *dy,
                            mouseData: 0,
                            dwFlags: MOUSEEVENTF_MOVE,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                unsafe {
                    SendInput(&[inp], std::mem::size_of::<INPUT>() as i32);
                }
                ServiceResponse::ok()
            }
            ServiceRequest::MouseButton { button, pressed } => {
                let (flags, data) = button_flags(*button, *pressed);
                let inp = INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: 0,
                            dy: 0,
                            mouseData: data,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                unsafe {
                    SendInput(&[inp], std::mem::size_of::<INPUT>() as i32);
                }
                ServiceResponse::ok()
            }
            ServiceRequest::ClickAbs { vdx, vdy, button } => {
                let (down_flags, down_data) = button_flags(*button, true);
                let (up_flags, up_data) = button_flags(*button, false);
                let inputs = [
                    INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: *vdx,
                                dy: *vdy,
                                mouseData: 0,
                                dwFlags: MOUSEEVENTF_MOVE
                                    | MOUSEEVENTF_ABSOLUTE
                                    | MOUSEEVENTF_VIRTUALDESK,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    },
                    INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: 0,
                                dy: 0,
                                mouseData: down_data,
                                dwFlags: down_flags,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    },
                    INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: 0,
                                dy: 0,
                                mouseData: up_data,
                                dwFlags: up_flags,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    },
                ];
                unsafe {
                    SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
                }
                ServiceResponse::ok()
            }
            ServiceRequest::MouseWheel { dx, dy } => {
                let mut inputs = Vec::with_capacity(2);
                if *dy != 0 {
                    inputs.push(INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: 0,
                                dy: 0,
                                mouseData: (*dy as i32) as u32,
                                dwFlags: MOUSEEVENTF_WHEEL,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    });
                }
                if *dx != 0 {
                    inputs.push(INPUT {
                        r#type: INPUT_MOUSE,
                        Anonymous: INPUT_0 {
                            mi: MOUSEINPUT {
                                dx: 0,
                                dy: 0,
                                mouseData: (*dx as i32) as u32,
                                dwFlags: MOUSEEVENTF_HWHEEL,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    });
                }
                if !inputs.is_empty() {
                    unsafe {
                        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
                    }
                }
                ServiceResponse::ok()
            }
            ServiceRequest::KeyEvent {
                scancode,
                vk,
                pressed,
            } => {
                let (scan, is_ext) = split_extended_scancode(*scancode);
                let mut flags = if scan != 0 {
                    KEYEVENTF_SCANCODE
                } else {
                    KEYBD_EVENT_FLAGS(0)
                };
                if is_ext {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                if !pressed {
                    flags |= KEYEVENTF_KEYUP;
                }
                let inp = INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: if scan != 0 {
                                VIRTUAL_KEY(0)
                            } else {
                                VIRTUAL_KEY(*vk)
                            },
                            wScan: scan,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                unsafe {
                    SendInput(&[inp], std::mem::size_of::<INPUT>() as i32);
                }
                ServiceResponse::ok()
            }
            ServiceRequest::UnicodeText { text } => {
                let mut inputs = Vec::with_capacity(text.len() * 2);
                for unit in text.encode_utf16() {
                    inputs.push(INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(0),
                                wScan: unit,
                                dwFlags: KEYEVENTF_UNICODE,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    });
                    inputs.push(INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(0),
                                wScan: unit,
                                dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                                time: 0,
                                dwExtraInfo: 0,
                            },
                        },
                    });
                }
                if !inputs.is_empty() {
                    unsafe {
                        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
                    }
                }
                ServiceResponse::ok()
            }
            _ => ServiceResponse::err("unsupported worker command"),
        }
    }

    fn button_flags(button: u8, pressed: bool) -> (MOUSE_EVENT_FLAGS, u32) {
        match (button, pressed) {
            (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (0, false) => (MOUSEEVENTF_LEFTUP, 0),
            (1, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (1, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (3, true) => (MOUSEEVENTF_XDOWN, 0x0001),
            (3, false) => (MOUSEEVENTF_XUP, 0x0001),
            (4, true) => (MOUSEEVENTF_XDOWN, 0x0002),
            (4, false) => (MOUSEEVENTF_XUP, 0x0002),
            _ => (MOUSEEVENTF_LEFTDOWN, 0),
        }
    }

    fn send_rel_nudge() {
        let inp = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 2,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe {
            SendInput(&[inp], std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn vk_input(vk: u16, up: bool) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: 0,
                    dwFlags: if up {
                        KEYEVENTF_KEYUP
                    } else {
                        KEYBD_EVENT_FLAGS(0)
                    },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn tap_vk(vk: u16) {
        let inputs = [vk_input(vk, false), vk_input(vk, true)];
        unsafe {
            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn send_ctrl_a() {
        let inputs = [
            vk_input(VK_CONTROL.0, false),
            vk_input(VK_A.0, false),
            vk_input(VK_A.0, true),
            vk_input(VK_CONTROL.0, true),
        ];
        unsafe {
            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn type_credential_char(ch: char) {
        if ch.is_ascii() {
            let vk_and_shift = unsafe { VkKeyScanW(ch as u16) };
            if vk_and_shift != -1 {
                let vk = (vk_and_shift & 0xFF) as u16;
                let shift_state = ((vk_and_shift >> 8) & 0xFF) as u16;
                let need_shift = (shift_state & 1) != 0;
                let need_ctrl = (shift_state & 2) != 0;
                let need_alt = (shift_state & 4) != 0;
                let mut inputs = Vec::with_capacity(8);
                if need_shift {
                    inputs.push(vk_input(VK_SHIFT.0, false));
                }
                if need_ctrl {
                    inputs.push(vk_input(VK_CONTROL.0, false));
                }
                if need_alt {
                    inputs.push(vk_input(VK_MENU.0, false));
                }
                inputs.push(vk_input(vk, false));
                inputs.push(vk_input(vk, true));
                if need_alt {
                    inputs.push(vk_input(VK_MENU.0, true));
                }
                if need_ctrl {
                    inputs.push(vk_input(VK_CONTROL.0, true));
                }
                if need_shift {
                    inputs.push(vk_input(VK_SHIFT.0, true));
                }
                unsafe {
                    SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
                }
                return;
            }
        }
        let mut units = [0u16; 2];
        for &u in ch.encode_utf16(&mut units).iter() {
            let inputs = [
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: u,
                            dwFlags: KEYEVENTF_UNICODE,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                },
                INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: u,
                            dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                },
            ];
            unsafe {
                SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_request_debug_redacts_unlock_credential() {
        let req = ServiceRequest::Unlock {
            credential: "SuperSecretPin9999".to_owned(),
        };
        let dbg = format!("{req:?}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains("SuperSecretPin9999"));
    }

    #[test]
    fn zeroize_string_clears_buffer() {
        let mut secret = "MyWinPassword123!".to_owned();
        zeroize_string(&mut secret);
        assert!(secret.is_empty());
    }

    #[test]
    fn service_request_json_roundtrip() {
        let req = ServiceRequest::ClickAbs {
            vdx: 12345,
            vdy: 6789,
            button: 0,
        };
        let s = serde_json::to_string(&req).unwrap();
        let dec: ServiceRequest = serde_json::from_str(&s).unwrap();
        match dec {
            ServiceRequest::ClickAbs { vdx, vdy, button } => {
                assert_eq!((vdx, vdy, button), (12345, 6789, 0));
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }
}
