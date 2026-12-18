//! Windows system power/lock actions, lock-screen state detection, UIPI elevated-window
//! detection, and the optional `RelayDesktopService` (`LocalSystem`) helper for:
//! 1. One-tap Windows Lock Screen (`winsta0\Winlogon`) unlock using an E2EE credential
//!    stored hardware-encrypted locally on the user's phone (never persisted on host).
//! 2. UIPI-free input delivery (`SendInput`) when targeting elevated (`HIGH_ADMIN`) windows
//!    such as Task Manager (`Taskmgr.exe`), Registry Editor, UAC prompts, or admin terminals.
//!
//! By default, `relay-host-app.exe` installs and runs completely non-elevated (zero UAC).
//! Users may optionally enable `RelayDesktopService` once via standard Windows UAC consent.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

pub const SERVICE_NAME: &str = "RelayDesktopService";
pub const SERVICE_DISPLAY_NAME: &str = "Relay Desktop Enhancement Service";
pub const SERVICE_PIPE_NAME: &str = r"\\.\pipe\RelayDesktopSvc";

pub(crate) const MAX_LINE_BYTES: usize = 2048;
/// Restricts Named Pipe to LocalSystem (SY), Built-in Admins (BA), and Interactive User (IU),
/// with Medium mandatory integrity label (No-Write-Up) to block Low/AppContainer callers.
pub(crate) const PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)S:(ML;;NW;;;ME)";

const SERVICE_STATUS_CACHE_TTL: Duration = Duration::from_secs(5);
const UNLOCK_RATE_LIMIT: Duration = Duration::from_millis(2500);
const UIPI_PIPE_TIMEOUT: Duration = Duration::from_millis(200);
const DEFAULT_PIPE_TIMEOUT: Duration = Duration::from_millis(1200);
const UIPI_QUEUE_CAP: usize = 64;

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

/// Returns the protected service executable path under `%ProgramData%\RelayDesktop\service\`.
pub fn service_binary_path() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("RelayDesktop")
        .join("service")
        .join("relay-host-app.exe")
}

/// Zeroes a sensitive UTF-8 credential string's backing bytes in place before dropping.
pub fn zeroize_string(s: &mut String) {
    // SAFETY: `zeroize()` replaces every byte in `Vec<u8>`/`String` (including length -> 0).
    // Manually zeroing the active slice via `Zeroize` guarantees volatile zeroing without UB.
    unsafe {
        s.as_bytes_mut().zeroize();
    }
    s.clear();
}

/// Parses a single bounded JSON-line [`ServiceRequest`] from a fixed stack buffer slice
/// (stripping at most one trailing `\r\n` or `\n`).
pub(crate) fn parse_bounded_pipe_request(raw: &[u8]) -> Result<ServiceRequest, &'static str> {
    if raw.len() > MAX_LINE_BYTES {
        return Err("request exceeds max line length");
    }
    let line_end = raw.iter().position(|&b| b == b'\n').unwrap_or(raw.len());
    let text = std::str::from_utf8(&raw[..line_end]).map_err(|_| "non-utf8 request")?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("empty request");
    }
    serde_json::from_str::<ServiceRequest>(trimmed).map_err(|_| "malformed request")
}

/// Reads a single `\n`-terminated line into a fixed stack buffer `[u8; MAX_LINE_BYTES]`,
/// preventing unbounded heap growth (`BufReader::read_line` OOM/DoS).
#[allow(dead_code)]
pub(crate) fn read_bounded_line_sync<R: std::io::Read>(
    reader: &mut R,
    buf: &mut [u8; MAX_LINE_BYTES],
) -> Result<usize, &'static str> {
    let mut total = 0usize;
    while total < MAX_LINE_BYTES {
        let mut byte = [0u8; 1];
        match reader.read(&mut byte) {
            Ok(0) => {
                if total == 0 {
                    return Err("eof before request");
                }
                return Ok(total);
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    return Ok(total);
                }
                buf[total] = byte[0];
                total += 1;
            }
            Err(_) => return Err("pipe read error"),
        }
    }
    Err("line exceeds MAX_LINE_BYTES")
}

/// Returns `true` when `GetKeyState(VK_CAPITAL)` indicates CapsLock toggle bit (`& 1`) is ON.
pub(crate) const fn should_toggle_capslock(key_state: i16) -> bool {
    (key_state & 1) != 0
}

/// Decodes a Win32 `VkKeyScanExW` return value into `(vk, need_shift, need_ctrl, need_alt)`,
/// returning `None` when the character is unmapped (`-1`) or carries unsupported IME shift bits.
pub(crate) const fn decode_vk_key_scan_result(
    vk_and_shift: i16,
) -> Option<(u16, bool, bool, bool)> {
    if vk_and_shift == -1 {
        return None;
    }
    let vk = (vk_and_shift & 0xFF) as u16;
    let shift_state = ((vk_and_shift >> 8) & 0xFF) as u16;
    if vk == 0 || (shift_state & !0x07) != 0 {
        return None;
    }
    Some((
        vk,
        (shift_state & 1) != 0,
        (shift_state & 2) != 0,
        (shift_state & 4) != 0,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WinlogonForeground {
    Curtain,
    LogonUi,
    EmptyOrUnknown,
}

/// Classifies the active foreground executable on `Winlogon` between the Windows 10/11
/// Spotlight lock-screen curtain (`LockApp.exe`) and the sign-in UI (`LogonUI.exe`).
pub(crate) fn classify_winlogon_foreground(exe_name: Option<&str>) -> WinlogonForeground {
    let Some(raw) = exe_name else {
        return WinlogonForeground::EmptyOrUnknown;
    };
    let base = raw.trim().rsplit(['\\', '/']).next().unwrap_or("");
    if base.eq_ignore_ascii_case("lockapp.exe") {
        WinlogonForeground::Curtain
    } else if base.eq_ignore_ascii_case("logonui.exe") {
        WinlogonForeground::LogonUi
    } else {
        WinlogonForeground::EmptyOrUnknown
    }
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

/// Clears the cached service status so the next status poll re-queries Win32 SCM immediately.
pub fn invalidate_service_status_cache() {
    if let Ok(mut guard) = svc_cache_cell().lock() {
        *guard = None;
    }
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

/// Returns `true` when the current host process is non-elevated AND the pointer target window
/// (at `screen_pt` or under the cursor) runs at High/System integrity (UIPI protected),
/// such as Task Manager (`Taskmgr.exe`) or an elevated terminal/IDE.
pub fn is_pointer_target_elevated(screen_pt: Option<(i32, i32)>) -> bool {
    #[cfg(windows)]
    {
        if crate::control::is_process_elevated() {
            return false;
        }
        win_impl::is_pointer_target_elevated(screen_pt)
    }
    #[cfg(not(windows))]
    {
        let _ = screen_pt;
        false
    }
}

/// Returns `true` when the current host process is non-elevated AND the active foreground window
/// (`GetForegroundWindow`) runs at High/System integrity (UIPI protected), used for keyboard/IME.
pub fn is_foreground_window_elevated() -> bool {
    #[cfg(windows)]
    {
        if crate::control::is_process_elevated() {
            return false;
        }
        win_impl::is_foreground_window_elevated()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Backwards-compatible pointer-target elevation check (`is_pointer_target_elevated`).
pub fn is_target_window_elevated(screen_pt: Option<(i32, i32)>) -> bool {
    is_pointer_target_elevated(screen_pt)
}

/// Returns `true` if `RelayDesktopService` is reachable over its local Named Pipe.
pub fn ping_service() -> bool {
    #[cfg(windows)]
    {
        win_impl::send_pipe_request_with_timeout(&ServiceRequest::Ping, DEFAULT_PIPE_TIMEOUT)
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
        let res = win_impl::send_pipe_request_with_timeout(&req, DEFAULT_PIPE_TIMEOUT);
        if let ServiceRequest::Unlock { ref mut credential } = req {
            zeroize_string(credential);
        }
        match res {
            Ok(resp) if resp.ok => {
                // Pipe returned immediate acknowledgement after launching the Winlogon unlock
                // background thread; poll locally until LogonUI finishes unlocking.
                let deadline = Instant::now() + Duration::from_millis(9000);
                while Instant::now() < deadline {
                    if !win_impl::is_session_locked(None) {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(80));
                }
                if !win_impl::is_session_locked(None) {
                    Ok(())
                } else {
                    Err("解锁未成功，请核对 Windows 密码或 PIN 后重试".into())
                }
            }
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

/// Non-blocking UIPI input forwarder: gates on `cached_service_status().pipe_ready` and dispatches
/// onto a dedicated background pipe worker (`sync_channel(64)`, `200ms` pipe timeout) so Tokio's
/// session event loop is never stalled by `WaitNamedPipeW`.
pub fn forward_service_input(req: &ServiceRequest) -> Result<(), String> {
    if !cached_service_status().pipe_ready {
        return Err("service pipe not ready".into());
    }
    #[cfg(windows)]
    {
        win_impl::enqueue_uipi_service_input(req)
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
    use std::fs::File;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::FromRawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::mpsc::{self, SyncSender, TrySendError};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, LocalFree, ERROR_ACCESS_DENIED, ERROR_IO_PENDING,
        ERROR_MORE_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_SERVICE_DOES_NOT_EXIST,
        GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL, HWND, INVALID_HANDLE_VALUE, LPARAM, POINT,
        WAIT_OBJECT_0, WPARAM,
    };
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{
        DuplicateTokenEx, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, SecurityImpersonation,
        SetTokenInformation, TokenIntegrityLevel, TokenPrimary, TokenSessionId, ACL,
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_ALL_ACCESS, TOKEN_MANDATORY_LABEL,
        TOKEN_QUERY,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FlushFileBuffers, ReadFile, WriteFile, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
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
        ChangeServiceConfig2W, CloseServiceHandle, ControlService, OpenSCManagerW, OpenServiceW,
        QueryServiceStatusEx, RegisterServiceCtrlHandlerExW, SetServiceStatus,
        StartServiceCtrlDispatcherW, SC_ACTION, SC_ACTION_NONE, SC_ACTION_RESTART, SC_HANDLE,
        SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
        SERVICE_CHANGE_CONFIG, SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_INTERROGATE,
        SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_FAILURE_ACTIONSW,
        SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START, SERVICE_START_PENDING,
        SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STATUS_PROCESS, SERVICE_STOP,
        SERVICE_STOPPED, SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    };
    use windows::Win32::System::Shutdown::LockWorkStation;
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_ACCESS_FLAGS,
        DESKTOP_READOBJECTS, UOI_NAME,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, CreateProcessAsUserW, GetCurrentProcess, OpenProcess, OpenProcessToken,
        QueryFullProcessImageNameW, ResetEvent, SetEvent, TerminateProcess, WaitForMultipleObjects,
        WaitForSingleObject, CREATE_NO_WINDOW, INFINITE, PROCESS_INFORMATION,
        PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyState, GetKeyboardLayout, MapVirtualKeyExW, SendInput, VkKeyScanExW, HKL, INPUT,
        INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
        MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
        MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
        MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY, VK_A,
        VK_BACK, VK_CAPITAL, VK_CONTROL, VK_MENU, VK_RETURN, VK_SHIFT, VK_SPACE,
    };
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId, PostMessageW,
        WindowFromPoint, GA_ROOT, HWND_BROADCAST, SC_MONITORPOWER, SW_HIDE, WM_SYSCOMMAND,
    };
    use zeroize::Zeroizing;

    use super::*;
    use crate::autostart::decode_command_text;
    use crate::control::mouse_key::{split_extended_scancode, sync_thread_desktop};

    const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;
    const HIGH_INTEGRITY_RID: u32 = 0x3000;
    const PID_ELEVATION_CACHE_TTL: Duration = Duration::from_millis(250);
    const SERVICE_STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
    const PIPE_READ_DEADLINE: Duration = Duration::from_millis(1500);
    const PIPE_WRITE_DEADLINE: Duration = Duration::from_millis(1000);

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    struct HandleGuard(HANDLE);
    impl HandleGuard {
        fn into_raw(mut self) -> HANDLE {
            let h = self.0;
            self.0 = INVALID_HANDLE_VALUE;
            h
        }
    }
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct ScHandleGuard(SC_HANDLE);
    impl Drop for ScHandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseServiceHandle(self.0);
                }
            }
        }
    }

    struct SecurityDescGuard(PSECURITY_DESCRIPTOR);
    impl Drop for SecurityDescGuard {
        fn drop(&mut self) {
            if !self.0 .0.is_null() {
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.0 .0)));
                }
            }
        }
    }

    struct StackZeroizeBuf<const N: usize>([u8; N]);
    impl<const N: usize> Drop for StackZeroizeBuf<N> {
        fn drop(&mut self) {
            self.0.zeroize();
        }
    }

    struct CapsLockRestoreGuard(bool, HKL);
    impl Drop for CapsLockRestoreGuard {
        fn drop(&mut self) {
            if self.0 {
                tap_vk_hkl(VK_CAPITAL.0, self.1);
            }
        }
    }

    struct UnlockInFlightGuard;
    impl Drop for UnlockInFlightGuard {
        fn drop(&mut self) {
            UNLOCK_IN_FLIGHT.store(false, Ordering::Release);
        }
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

    pub fn is_pointer_target_elevated(screen_pt: Option<(i32, i32)>) -> bool {
        unsafe {
            let hwnd: HWND = match screen_pt {
                Some((x, y)) => WindowFromPoint(POINT { x, y }),
                None => {
                    let mut pt = POINT::default();
                    if GetCursorPos(&mut pt).is_ok() {
                        WindowFromPoint(pt)
                    } else {
                        HWND::default()
                    }
                }
            };
            is_hwnd_elevated(hwnd)
        }
    }

    pub fn is_foreground_window_elevated() -> bool {
        unsafe { is_hwnd_elevated(GetForegroundWindow()) }
    }

    unsafe fn is_hwnd_elevated(hwnd: HWND) -> bool {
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
        is_pid_elevated_cached(pid)
    }

    unsafe fn is_pid_elevated_cached(pid: u32) -> bool {
        struct PidCache {
            slots: [Option<(u32, bool, Instant)>; 8],
            next_evict: usize,
        }
        static PID_CACHE: OnceLock<Mutex<PidCache>> = OnceLock::new();
        let cache = PID_CACHE.get_or_init(|| {
            Mutex::new(PidCache {
                slots: [None; 8],
                next_evict: 0,
            })
        });
        if let Ok(guard) = cache.lock() {
            for slot in guard.slots.iter().flatten() {
                if slot.0 == pid && slot.2.elapsed() < PID_ELEVATION_CACHE_TTL {
                    return slot.1;
                }
            }
        }
        let elevated = is_pid_elevated(pid);
        if let Ok(mut guard) = cache.lock() {
            let now = Instant::now();
            if let Some(existing) = guard
                .slots
                .iter_mut()
                .find(|s| s.is_some_and(|e| e.0 == pid))
            {
                *existing = Some((pid, elevated, now));
            } else if let Some(empty) = guard.slots.iter_mut().find(|s| s.is_none()) {
                *empty = Some((pid, elevated, now));
            } else {
                let idx = guard.next_evict % guard.slots.len();
                guard.slots[idx] = Some((pid, elevated, now));
                guard.next_evict = guard.next_evict.wrapping_add(1);
            }
        }
        elevated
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
        let _tok_guard = HandleGuard(token);

        let mut buf = [0u8; 128];
        let mut needed: u32 = 0;
        if GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buf.as_mut_ptr() as *mut _),
            buf.len() as u32,
            &mut needed,
        )
        .is_err()
        {
            return false;
        }
        let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        if label.Label.Sid.is_invalid() {
            return false;
        }
        let count = *GetSidSubAuthorityCount(label.Label.Sid);
        if count > 0 {
            let rid = *GetSidSubAuthority(label.Label.Sid, (count - 1) as u32);
            rid >= HIGH_INTEGRITY_RID
        } else {
            false
        }
    }

    fn query_scm_state() -> (bool, bool) {
        let svc_wide = to_wide_null(SERVICE_NAME);
        unsafe {
            let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else {
                return (false, false);
            };
            let _scm_guard = ScHandleGuard(scm);
            let Ok(svc) = OpenServiceW(scm, PCWSTR(svc_wide.as_ptr()), SERVICE_QUERY_STATUS) else {
                return (false, false);
            };
            let _svc_guard = ScHandleGuard(svc);
            let mut ssp = SERVICE_STATUS_PROCESS::default();
            let mut needed = 0u32;
            let buf = std::slice::from_raw_parts_mut(
                (&mut ssp as *mut SERVICE_STATUS_PROCESS).cast::<u8>(),
                std::mem::size_of::<SERVICE_STATUS_PROCESS>(),
            );
            if QueryServiceStatusEx(svc, SC_STATUS_PROCESS_INFO, Some(buf), &mut needed).is_ok() {
                (true, ssp.dwCurrentState == SERVICE_RUNNING)
            } else {
                (true, false)
            }
        }
    }

    pub fn query_service_status_uncached() -> ServiceStatus {
        let (installed, running) = query_scm_state();
        let pipe_ready = if running {
            send_pipe_request_with_timeout(&ServiceRequest::Ping, UIPI_PIPE_TIMEOUT)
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

    pub fn enqueue_uipi_service_input(req: &ServiceRequest) -> Result<(), String> {
        static UIPI_TX: OnceLock<SyncSender<ServiceRequest>> = OnceLock::new();
        let tx = UIPI_TX.get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<ServiceRequest>(UIPI_QUEUE_CAP);
            let _ = std::thread::Builder::new()
                .name("relay-uipi-fwd".into())
                .spawn(move || {
                    let mut last_err_log: Option<Instant> = None;
                    while let Ok(item) = rx.recv() {
                        if let Err(err) =
                            send_pipe_request_with_timeout(&item, UIPI_PIPE_TIMEOUT)
                        {
                            if last_err_log
                                .is_none_or(|t| t.elapsed() >= Duration::from_secs(3))
                            {
                                last_err_log = Some(Instant::now());
                                tracing::debug!(%err, "UIPI pipe forward failed");
                            }
                            invalidate_service_status_cache();
                        }
                    }
                });
            tx
        });
        match tx.try_send(req.clone()) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err("uipi input queue full".into()),
            Err(TrySendError::Disconnected(_)) => Err("uipi forwarder stopped".into()),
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

    fn stop_and_wait_service_stopped(timeout: Duration) -> Result<(), String> {
        let svc_wide = to_wide_null(SERVICE_NAME);
        unsafe {
            let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else {
                return Ok(());
            };
            let _scm_guard = ScHandleGuard(scm);
            let svc = match OpenServiceW(
                scm,
                PCWSTR(svc_wide.as_ptr()),
                SERVICE_STOP | SERVICE_QUERY_STATUS,
            ) {
                Ok(h) => h,
                Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => return Ok(()),
                Err(_) => return Ok(()),
            };
            let _svc_guard = ScHandleGuard(svc);

            let mut status = SERVICE_STATUS::default();
            let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut status);

            let deadline = Instant::now() + timeout;
            loop {
                let mut ssp = SERVICE_STATUS_PROCESS::default();
                let mut needed = 0u32;
                let buf = std::slice::from_raw_parts_mut(
                    (&mut ssp as *mut SERVICE_STATUS_PROCESS).cast::<u8>(),
                    std::mem::size_of::<SERVICE_STATUS_PROCESS>(),
                );
                if QueryServiceStatusEx(svc, SC_STATUS_PROCESS_INFO, Some(buf), &mut needed).is_ok()
                {
                    if ssp.dwCurrentState == SERVICE_STOPPED {
                        return Ok(());
                    }
                } else {
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err("timed out waiting for RelayDesktopService to stop".into());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    fn wait_for_service_deleted(timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !query_scm_state().0 {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn ensure_not_reparse_point(path: &Path) -> Result<(), String> {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                return Err(format!(
                    "refusing unsafe reparse point at {}",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    fn apply_hardened_acl(path: &Path, is_dir: bool) -> Result<(), String> {
        let sddl = if is_dir {
            "O:BAD:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)(A;OICI;GRGX;;;AU)(A;OICI;GRGX;;;BU)"
        } else {
            "O:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGX;;;AU)(A;;GRGX;;;BU)"
        };
        let sddl_w = to_wide_null(sddl);
        let path_w = to_wide_null(&path.to_string_lossy());
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let sd_ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl_w.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        };
        if sd_ok.is_ok() {
            let _sd_guard = SecurityDescGuard(sd);
            let mut dacl_present = false.into();
            let mut dacl_defaulted = false.into();
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let mut owner: PSID = PSID::default();
            let mut owner_defaulted = false.into();
            let dacl_ok = unsafe {
                GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl, &mut dacl_defaulted)
                    .is_ok()
            };
            let owner_ok = unsafe {
                GetSecurityDescriptorOwner(sd, &mut owner, &mut owner_defaulted).is_ok()
            };
            if dacl_ok && dacl_present.as_bool() {
                let info = if owner_ok && !owner.is_invalid() {
                    OWNER_SECURITY_INFORMATION
                        | DACL_SECURITY_INFORMATION
                        | PROTECTED_DACL_SECURITY_INFORMATION
                } else {
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION
                };
                let status = unsafe {
                    SetNamedSecurityInfoW(
                        PCWSTR(path_w.as_ptr()),
                        SE_FILE_OBJECT,
                        info,
                        if owner_ok && !owner.is_invalid() {
                            Some(owner)
                        } else {
                            None
                        },
                        None,
                        Some(dacl),
                        None,
                    )
                };
                if status.0 == 0 {
                    return Ok(());
                }
            }
        }
        // Fallback via icacls using locale-independent well-known SIDs.
        let path_str = path.to_string_lossy().to_string();
        let _ = Command::new("icacls.exe")
            .args([&path_str, "/setowner", "*S-1-5-32-544"])
            .creation_flags(CREATE_NO_WINDOW_FLAG)
            .output();
        let grant_args: [&str; 4] = if is_dir {
            [
                "*S-1-5-18:(OI)(CI)F",
                "*S-1-5-32-544:(OI)(CI)F",
                "*S-1-5-11:(OI)(CI)RX",
                "*S-1-5-32-545:(OI)(CI)RX",
            ]
        } else {
            [
                "*S-1-5-18:F",
                "*S-1-5-32-544:F",
                "*S-1-5-11:RX",
                "*S-1-5-32-545:RX",
            ]
        };
        let out = Command::new("icacls.exe")
            .args([
                path_str.as_str(),
                "/inheritance:r",
                "/grant:r",
                grant_args[0],
                grant_args[1],
                grant_args[2],
                grant_args[3],
            ])
            .creation_flags(CREATE_NO_WINDOW_FLAG)
            .output()
            .map_err(|e| format!("icacls failed: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "failed to harden ACL on {}: {} {}",
                path.display(),
                decode_command_text(&out.stdout).trim(),
                decode_command_text(&out.stderr).trim()
            ))
        }
    }

    fn configure_service_failure_recovery() {
        let svc_wide = to_wide_null(SERVICE_NAME);
        let native_ok = unsafe {
            if let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) {
                let _scm_guard = ScHandleGuard(scm);
                if let Ok(svc) = OpenServiceW(
                    scm,
                    PCWSTR(svc_wide.as_ptr()),
                    SERVICE_CHANGE_CONFIG | SERVICE_START,
                ) {
                    let _svc_guard = ScHandleGuard(svc);
                    let mut actions = [
                        SC_ACTION {
                            Type: SC_ACTION_RESTART,
                            Delay: 3000,
                        },
                        SC_ACTION {
                            Type: SC_ACTION_RESTART,
                            Delay: 5000,
                        },
                        SC_ACTION {
                            Type: SC_ACTION_NONE,
                            Delay: 0,
                        },
                    ];
                    let fa = SERVICE_FAILURE_ACTIONSW {
                        dwResetPeriod: 86_400,
                        lpRebootMsg: PWSTR::null(),
                        lpCommand: PWSTR::null(),
                        cActions: actions.len() as u32,
                        lpsaActions: actions.as_mut_ptr(),
                    };
                    ChangeServiceConfig2W(
                        svc,
                        SERVICE_CONFIG_FAILURE_ACTIONS,
                        Some((&fa as *const SERVICE_FAILURE_ACTIONSW).cast()),
                    )
                    .is_ok()
                } else {
                    false
                }
            } else {
                false
            }
        };
        if !native_ok {
            let _ = Command::new("sc.exe")
                .args([
                    "failure",
                    SERVICE_NAME,
                    "reset=",
                    "86400",
                    "actions=",
                    "restart/3000/restart/5000//0",
                ])
                .creation_flags(CREATE_NO_WINDOW_FLAG)
                .output();
        }
    }

    fn paths_equal_case_insensitive(a: &Path, b: &Path) -> bool {
        let sa = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
        let sb = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
        sa.to_string_lossy()
            .eq_ignore_ascii_case(&sb.to_string_lossy())
    }

    pub fn run_install_service_cli() -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
        let dst_exe = service_binary_path();
        let svc_dir = dst_exe
            .parent()
            .ok_or_else(|| "invalid service binary path".to_string())?;
        let base_dir = svc_dir
            .parent()
            .ok_or_else(|| "invalid service base directory".to_string())?;

        // Stop cleanly and wait for SERVICE_STOPPED before removing/recreating or replacing exe.
        let _ = stop_and_wait_service_stopped(SERVICE_STOP_WAIT_TIMEOUT);
        let _ = Command::new("sc.exe")
            .args(["delete", SERVICE_NAME])
            .creation_flags(CREATE_NO_WINDOW_FLAG)
            .output();
        wait_for_service_deleted(Duration::from_secs(3));

        ensure_not_reparse_point(base_dir)?;
        ensure_not_reparse_point(svc_dir)?;
        std::fs::create_dir_all(svc_dir)
            .map_err(|e| format!("create service dir {} failed: {e}", svc_dir.display()))?;
        ensure_not_reparse_point(base_dir)?;
        ensure_not_reparse_point(svc_dir)?;
        apply_hardened_acl(base_dir, true)?;
        apply_hardened_acl(svc_dir, true)?;

        if !paths_equal_case_insensitive(&exe, &dst_exe) {
            let tmp_exe = svc_dir.join("relay-host-app.exe.new");
            let _ = std::fs::remove_file(&tmp_exe);
            std::fs::copy(&exe, &tmp_exe).map_err(|e| {
                format!(
                    "failed to copy service binary to {}: {e}",
                    tmp_exe.display()
                )
            })?;
            if let Err(err) = apply_hardened_acl(&tmp_exe, false) {
                let _ = std::fs::remove_file(&tmp_exe);
                return Err(err);
            }
            if let Err(err) = std::fs::rename(&tmp_exe, &dst_exe) {
                let _ = std::fs::remove_file(&tmp_exe);
                return Err(format!(
                    "failed to install protected service binary {}: {err}",
                    dst_exe.display()
                ));
            }
        }
        apply_hardened_acl(&dst_exe, false)?;

        let bin_path = format!("\"{}\" --service", dst_exe.display());
        let create = Command::new("sc.exe")
            .args([
                "create",
                SERVICE_NAME,
                "binPath=",
                &bin_path,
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

        configure_service_failure_recovery();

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
        invalidate_service_status_cache();
        Ok(())
    }

    pub fn run_uninstall_service_cli() -> Result<(), String> {
        let _ = stop_and_wait_service_stopped(SERVICE_STOP_WAIT_TIMEOUT);
        let del = Command::new("sc.exe")
            .args(["delete", SERVICE_NAME])
            .creation_flags(CREATE_NO_WINDOW_FLAG)
            .output()
            .map_err(|e| format!("sc delete failed: {e}"))?;
        if !del.status.success() {
            let msg = decode_command_text(&del.stdout);
            if !msg.contains("1060") {
                return Err(format!("sc delete failed: {}", msg.trim()));
            }
        }
        wait_for_service_deleted(Duration::from_secs(3));

        let dst_exe = service_binary_path();
        if dst_exe.exists() {
            let mut removed = false;
            for _ in 0..15 {
                match std::fs::remove_file(&dst_exe) {
                    Ok(()) => {
                        removed = true;
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        removed = true;
                        break;
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            }
            if !removed {
                let _ = std::fs::remove_file(&dst_exe);
            }
        }
        if let Some(svc_dir) = dst_exe.parent() {
            let _ = std::fs::remove_dir(svc_dir);
            if let Some(base_dir) = svc_dir.parent() {
                let _ = std::fs::remove_dir(base_dir);
            }
        }
        invalidate_service_status_cache();
        Ok(())
    }

    fn pipe_read_bounded_line(
        pipe: HANDLE,
        buf: &mut [u8; MAX_LINE_BYTES],
        stop_event: Option<HANDLE>,
        timeout: Duration,
    ) -> Result<usize, &'static str> {
        let io_event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|_| "CreateEventW failed")?;
        let _ev_guard = HandleGuard(io_event);

        let deadline = Instant::now() + timeout;
        let mut total = 0usize;
        while total < MAX_LINE_BYTES {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("pipe read deadline exceeded");
            }
            unsafe {
                let _ = ResetEvent(io_event);
            }
            let mut ov = OVERLAPPED {
                hEvent: io_event,
                ..Default::default()
            };
            let mut n_now = 0u32;
            let read_res = unsafe {
                ReadFile(
                    pipe,
                    Some(&mut buf[total..]),
                    Some(&mut n_now),
                    Some(&mut ov),
                )
            };
            let got = match read_res {
                Ok(()) => n_now as usize,
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                    let wait_ms = (remaining.as_millis() as u32).max(1);
                    let signaled = unsafe {
                        if let Some(stop_ev) = stop_event {
                            let handles = [io_event, stop_ev];
                            WaitForMultipleObjects(&handles, false, wait_ms) == WAIT_OBJECT_0
                        } else {
                            WaitForSingleObject(io_event, wait_ms) == WAIT_OBJECT_0
                        }
                    };
                    if !signaled {
                        unsafe {
                            let _ = CancelIoEx(pipe, Some(&ov));
                            let mut completed = 0u32;
                            let _ = GetOverlappedResult(pipe, &ov, &mut completed, true);
                        }
                        return Err("pipe read timeout or stopped");
                    }
                    let mut transferred = 0u32;
                    let res = unsafe { GetOverlappedResult(pipe, &ov, &mut transferred, true) };
                    match res {
                        Ok(()) => transferred as usize,
                        Err(err) if err.code() == ERROR_MORE_DATA.to_hresult() => {
                            transferred as usize
                        }
                        Err(_) => return Err("pipe read failed"),
                    }
                }
                Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => n_now as usize,
                Err(_) => return Err("pipe read failed"),
            };

            if got == 0 {
                if total == 0 {
                    return Err("eof before request");
                }
                return Ok(total);
            }
            let prev_total = total;
            total += got;
            if let Some(pos) = buf[prev_total..total].iter().position(|&b| b == b'\n') {
                return Ok(prev_total + pos);
            }
        }
        Err("line exceeds MAX_LINE_BYTES")
    }

    fn pipe_write_all_timeout(
        pipe: HANDLE,
        data: &[u8],
        timeout: Duration,
    ) -> Result<(), String> {
        let io_event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|e| format!("CreateEventW failed: {e}"))?;
        let _ev_guard = HandleGuard(io_event);
        let deadline = Instant::now() + timeout;
        let mut written = 0usize;

        while written < data.len() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("pipe write timeout".into());
            }
            unsafe {
                let _ = ResetEvent(io_event);
            }
            let mut ov = OVERLAPPED {
                hEvent: io_event,
                ..Default::default()
            };
            let mut n_now = 0u32;
            let res = unsafe {
                WriteFile(
                    pipe,
                    Some(&data[written..]),
                    Some(&mut n_now),
                    Some(&mut ov),
                )
            };
            let step = match res {
                Ok(()) => n_now as usize,
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                    let wait_ms = (remaining.as_millis() as u32).max(1);
                    let ok = unsafe { WaitForSingleObject(io_event, wait_ms) == WAIT_OBJECT_0 };
                    if !ok {
                        unsafe {
                            let _ = CancelIoEx(pipe, Some(&ov));
                            let mut completed = 0u32;
                            let _ = GetOverlappedResult(pipe, &ov, &mut completed, true);
                        }
                        return Err("pipe write timeout".into());
                    }
                    let mut transferred = 0u32;
                    unsafe { GetOverlappedResult(pipe, &ov, &mut transferred, true) }
                        .map_err(|e| format!("pipe write failed: {e}"))?;
                    transferred as usize
                }
                Err(e) => return Err(format!("pipe write failed: {e}")),
            };
            if step == 0 {
                return Err("pipe write made zero progress".into());
            }
            written += step;
        }
        Ok(())
    }

    /// Sends one JSON-line request over the hardened local Named Pipe with bounded wait.
    pub fn send_pipe_request_with_timeout(
        req: &ServiceRequest,
        timeout: Duration,
    ) -> Result<ServiceResponse, String> {
        let mut line = Zeroizing::new(Vec::with_capacity(256));
        serde_json::to_writer(&mut *line, req).map_err(|e| e.to_string())?;
        line.push(b'\n');

        let pipe_wide = to_wide_null(SERVICE_PIPE_NAME);
        let deadline = Instant::now() + timeout;
        let pipe_handle = loop {
            let open_res = unsafe {
                CreateFileW(
                    PCWSTR(pipe_wide.as_ptr()),
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
            };
            match open_res {
                Ok(h) if !h.is_invalid() && h != INVALID_HANDLE_VALUE => break h,
                Ok(_) => return Err("service pipe invalid handle".into()),
                Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err("service pipe busy timeout".into());
                    }
                    let wait_ms = (rem.as_millis() as u32).clamp(1, 200);
                    let _ = unsafe { WaitNamedPipeW(PCWSTR(pipe_wide.as_ptr()), wait_ms) };
                }
                Err(e) => return Err(format!("service pipe unavailable: {e}")),
            }
        };
        let _pipe_guard = HandleGuard(pipe_handle);

        let rem_write = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        pipe_write_all_timeout(pipe_handle, &line, rem_write)?;

        let rem_read = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        let mut resp_buf = StackZeroizeBuf([0u8; MAX_LINE_BYTES]);
        let line_len = pipe_read_bounded_line(pipe_handle, &mut resp_buf.0, None, rem_read)
            .map_err(|e| format!("pipe read failed: {e}"))?;
        let text = std::str::from_utf8(&resp_buf.0[..line_len])
            .map_err(|e| format!("invalid utf8 service response: {e}"))?;
        serde_json::from_str(text.trim()).map_err(|e| format!("invalid service response: {e}"))
    }

    // -------------------------------------------------------------------------
    // Windows Service (`LocalSystem`) implementation
    // -------------------------------------------------------------------------

    static SVC_STOP: AtomicBool = AtomicBool::new(false);
    static UNLOCK_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    static SVC_STATUS_HANDLE: OnceLock<Mutex<Option<isize>>> = OnceLock::new();
    static SVC_STOP_EVENT: OnceLock<Mutex<Option<isize>>> = OnceLock::new();
    static SVC_ACTIVE_PIPE: AtomicIsize = AtomicIsize::new(0);

    fn status_handle_cell() -> &'static Mutex<Option<isize>> {
        SVC_STATUS_HANDLE.get_or_init(|| Mutex::new(None))
    }

    fn stop_event_cell() -> &'static Mutex<Option<isize>> {
        SVC_STOP_EVENT.get_or_init(|| Mutex::new(None))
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
                if let Some(ev_raw) = stop_event_cell().lock().ok().and_then(|g| *g) {
                    let _ = SetEvent(HANDLE(ev_raw as *mut _));
                }
                let pipe_raw = SVC_ACTIVE_PIPE.load(Ordering::Acquire);
                if pipe_raw != 0 {
                    let _ = CancelIoEx(HANDLE(pipe_raw as *mut _), None);
                }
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
        let stop_ev = CreateEventW(None, true, false, PCWSTR::null()).ok();
        if let Ok(mut g) = stop_event_cell().lock() {
            *g = stop_ev.map(|h| h.0 as isize);
        }
        report_service_status(SERVICE_START_PENDING.0, 0, 3000);
        report_service_status(SERVICE_RUNNING.0, 0, 0);

        run_service_pipe_loop(stop_ev);

        if let Ok(mut g) = stop_event_cell().lock() {
            *g = None;
        }
        if let Some(ev) = stop_ev {
            let _ = CloseHandle(ev);
        }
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
            let _stdin_read_guard = HandleGuard(stdin_read);
            let stdin_write_guard = HandleGuard(stdin_write);

            let (stdout_read, stdout_write) = create_inheritable_pipe(false)?;
            let stdout_read_guard = HandleGuard(stdout_read);
            let _stdout_write_guard = HandleGuard(stdout_write);

            let proc_handle = spawn_system_in_session(
                session_id,
                "winsta0\\Default",
                &exe.to_string_lossy(),
                "--uipi-input-worker",
                stdin_read,
                Some(stdout_write),
            )?;
            let stdin_file = unsafe { File::from_raw_handle(stdin_write_guard.into_raw().0) };
            let stdout_file = unsafe { File::from_raw_handle(stdout_read_guard.into_raw().0) };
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

    fn precompute_pipe_security_descriptor() -> Option<SecurityDescGuard> {
        let sddl_wide = to_wide_null(PIPE_SDDL);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(sddl_wide.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .is_ok()
        };
        if ok && !sd.0.is_null() {
            Some(SecurityDescGuard(sd))
        } else {
            None
        }
    }

    fn run_service_pipe_loop(stop_event: Option<HANDLE>) {
        let pipe_wide = to_wide_null(SERVICE_PIPE_NAME);
        let mut sd_guard: Option<SecurityDescGuard> = None;
        while !SVC_STOP.load(Ordering::Acquire) {
            if let Some(g) = precompute_pipe_security_descriptor() {
                sd_guard = Some(g);
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        let Some(sd_guard) = sd_guard else {
            return;
        };

        let conn_event = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(h) => h,
            Err(_) => return,
        };
        let _conn_ev_guard = HandleGuard(conn_event);

        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd_guard.0 .0,
            bInheritHandle: false.into(),
        };

        let mut last_unlock_at: Option<Instant> = None;
        let mut uipi_worker: Option<UipiWorkerBridge> = None;
        let mut pipe_handle: Option<HANDLE> = None;
        let mut first_instance = true;

        while !SVC_STOP.load(Ordering::Acquire) {
            let pipe = if let Some(h) = pipe_handle {
                h
            } else {
                let open_mode = if first_instance {
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE
                } else {
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED
                };
                let created = unsafe {
                    CreateNamedPipeW(
                        PCWSTR(pipe_wide.as_ptr()),
                        open_mode,
                        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                        1,
                        4096,
                        4096,
                        0,
                        Some(&sa),
                    )
                };
                if created == INVALID_HANDLE_VALUE || created.is_invalid() {
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
                first_instance = false;
                SVC_ACTIVE_PIPE.store(created.0 as isize, Ordering::Release);
                pipe_handle = Some(created);
                created
            };

            unsafe {
                let _ = ResetEvent(conn_event);
            }
            let mut ov_conn = OVERLAPPED {
                hEvent: conn_event,
                ..Default::default()
            };
            let connected = unsafe {
                match ConnectNamedPipe(pipe, Some(&mut ov_conn)) {
                    Ok(()) => true,
                    Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
                    Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                        let signaled = if let Some(stop_ev) = stop_event {
                            let handles = [conn_event, stop_ev];
                            WaitForMultipleObjects(&handles, false, INFINITE) == WAIT_OBJECT_0
                        } else {
                            WaitForSingleObject(conn_event, INFINITE) == WAIT_OBJECT_0
                        };
                        if !signaled || SVC_STOP.load(Ordering::Acquire) {
                            let _ = CancelIoEx(pipe, Some(&ov_conn));
                            let mut transferred = 0u32;
                            let _ = GetOverlappedResult(pipe, &ov_conn, &mut transferred, true);
                            false
                        } else {
                            let mut transferred = 0u32;
                            GetOverlappedResult(pipe, &ov_conn, &mut transferred, true).is_ok()
                        }
                    }
                    Err(_) => {
                        // Broken pipe handle: close and recreate.
                        SVC_ACTIVE_PIPE.store(0, Ordering::Release);
                        let _ = CloseHandle(pipe);
                        pipe_handle = None;
                        false
                    }
                }
            };
            if SVC_STOP.load(Ordering::Acquire) {
                break;
            }
            if !connected {
                continue;
            }

            // Verify caller belongs to the active console session.
            let active_sid = unsafe { WTSGetActiveConsoleSessionId() };
            let caller_ok = verify_pipe_caller_session(pipe, active_sid);

            let resp = if !caller_ok {
                ServiceResponse::err("unauthorized session")
            } else {
                let mut req_buf = StackZeroizeBuf([0u8; MAX_LINE_BYTES]);
                match pipe_read_bounded_line(pipe, &mut req_buf.0, stop_event, PIPE_READ_DEADLINE)
                {
                    Ok(line_len) => match parse_bounded_pipe_request(&req_buf.0[..line_len]) {
                        Ok(ServiceRequest::Ping) => ServiceResponse::ok(),
                        Ok(ServiceRequest::Unlock { credential }) => {
                            let cred = Zeroizing::new(credential);
                            spawn_service_unlock(active_sid, cred, &mut last_unlock_at)
                        }
                        Ok(input_req) => {
                            handle_service_uipi_input(active_sid, &input_req, &mut uipi_worker)
                        }
                        Err(msg) => ServiceResponse::err(msg),
                    },
                    Err(msg) => ServiceResponse::err(msg),
                }
            };

            let _ = write_json_line_pipe(pipe, &resp);
            unsafe {
                let _ = FlushFileBuffers(pipe);
                if DisconnectNamedPipe(pipe).is_err() {
                    SVC_ACTIVE_PIPE.store(0, Ordering::Release);
                    let _ = CloseHandle(pipe);
                    pipe_handle = None;
                }
            }
        }

        SVC_ACTIVE_PIPE.store(0, Ordering::Release);
        if let Some(h) = pipe_handle.take() {
            unsafe {
                let _ = DisconnectNamedPipe(h);
                let _ = CloseHandle(h);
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

    fn write_json_line_pipe(pipe: HANDLE, resp: &ServiceResponse) -> Result<(), String> {
        let mut s = serde_json::to_string(resp).unwrap_or_else(|_| "{\"ok\":false}".into());
        s.push('\n');
        pipe_write_all_timeout(pipe, s.as_bytes(), PIPE_WRITE_DEADLINE)
    }

    fn spawn_service_unlock(
        active_sid: u32,
        credential: Zeroizing<String>,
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
        if UNLOCK_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return ServiceResponse::err("解锁正在进行中，请稍候重试");
        }
        *last_unlock_at = Some(Instant::now());

        let spawned = std::thread::Builder::new()
            .name("relay-svc-unlock".into())
            .spawn(move || {
                let _guard = UnlockInFlightGuard;
                let _ = run_unlock_job(active_sid, credential);
            });
        match spawned {
            Ok(_) => ServiceResponse::ok(),
            Err(e) => {
                UNLOCK_IN_FLIGHT.store(false, Ordering::Release);
                ServiceResponse::err(format!("启动解锁线程失败: {e}"))
            }
        }
    }

    fn run_unlock_job(active_sid: u32, credential: Zeroizing<String>) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| format!("cannot locate exe: {e}"))?;
        let (stdin_read, stdin_write) = create_inheritable_pipe(true)?;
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
                return Err(format!("启动锁屏解锁进程失败: {e}"));
            }
        };
        unsafe {
            let _ = CloseHandle(stdin_read);
        }
        {
            let mut stdin_file = unsafe { File::from_raw_handle(stdin_write.0) };
            let mut payload = Zeroizing::new(Vec::with_capacity(credential.len() + 2));
            payload.extend_from_slice(credential.as_bytes());
            payload.push(b'\n');
            let _ = stdin_file.write_all(&payload);
            let _ = stdin_file.flush();
        }

        unsafe {
            let _ = WaitForSingleObject(proc, 9500);
            let _ = CloseHandle(proc);
        }
        Ok(())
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
            Some(ref mut w) => w.send(req).unwrap_or_else(ServiceResponse::err),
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

    fn foreground_hkl() -> HKL {
        unsafe {
            let fg_hwnd = GetForegroundWindow();
            let fg_tid = if !fg_hwnd.0.is_null() {
                GetWindowThreadProcessId(fg_hwnd, None)
            } else {
                0
            };
            GetKeyboardLayout(fg_tid)
        }
    }

    fn foreground_exe_lowercase() -> Option<String> {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return None;
            }
            let mut pid: u32 = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 {
                return None;
            }
            let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let _proc_guard = HandleGuard(proc);
            let mut buf = [0u16; 260];
            let mut len = buf.len() as u32;
            QueryFullProcessImageNameW(
                proc,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .ok()?;
            let path = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
            let base = path.rsplit(['\\', '/']).next()?.trim();
            if base.is_empty() {
                None
            } else {
                Some(base.to_ascii_lowercase())
            }
        }
    }

    fn poll_until_unlocked(timeout: Duration, step: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if !is_session_locked(None) {
                return true;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            std::thread::sleep(step.min(rem));
        }
    }

    fn ensure_logonui_ready() {
        unsafe {
            let _ = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        }
        send_rel_nudge();
        unsafe {
            let _ = PostMessageW(
                Some(HWND_BROADCAST),
                WM_SYSCOMMAND,
                WPARAM(SC_MONITORPOWER as usize),
                LPARAM(-1),
            );
        }

        if classify_winlogon_foreground(foreground_exe_lowercase().as_deref())
            == WinlogonForeground::LogonUi
        {
            std::thread::sleep(Duration::from_millis(60));
            return;
        }

        let started = Instant::now();
        let deadline = Duration::from_millis(1800);
        let mut first_dismiss_sent = false;
        let mut second_dismiss_sent = false;
        while started.elapsed() < deadline {
            if !is_session_locked(None) {
                return;
            }
            let state = classify_winlogon_foreground(foreground_exe_lowercase().as_deref());
            if state == WinlogonForeground::LogonUi {
                std::thread::sleep(Duration::from_millis(220));
                return;
            }
            let elapsed = started.elapsed();
            if !first_dismiss_sent {
                first_dismiss_sent = true;
                let hkl = foreground_hkl();
                tap_vk_hkl(VK_SPACE.0, hkl);
                send_rel_nudge();
            } else if !second_dismiss_sent && elapsed >= Duration::from_millis(450) {
                second_dismiss_sent = true;
                let hkl = foreground_hkl();
                tap_vk_hkl(VK_SPACE.0, hkl);
                send_rel_nudge();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn run_unlock_winlogon_worker() -> Result<(), String> {
        const MAX_CRED_STDIN_BUF: usize = core_proto::MAX_UNLOCK_CREDENTIAL_LEN + 32;
        let mut cred_buf = StackZeroizeBuf([0u8; MAX_CRED_STDIN_BUF]);
        let mut len = 0usize;
        {
            let mut stdin = std::io::stdin().lock();
            while len < MAX_CRED_STDIN_BUF {
                match stdin.read(&mut cred_buf.0[len..]) {
                    Ok(0) => break,
                    Ok(n) => len += n,
                    Err(e) => return Err(format!("stdin read failed: {e}")),
                }
            }
        }
        while len > 0 && matches!(cred_buf.0[len - 1], b'\r' | b'\n') {
            len -= 1;
        }
        if len == 0 {
            return Ok(());
        }
        if len > core_proto::MAX_UNLOCK_CREDENTIAL_LEN {
            return Err("unlock credential exceeds maximum length".into());
        }

        let credential = std::str::from_utf8(&cred_buf.0[..len])
            .map_err(|_| "invalid UTF-8 credential".to_string())?;
        let _ = sync_thread_desktop();

        for attempt in 0..2 {
            if !is_session_locked(None) {
                return Ok(());
            }
            ensure_logonui_ready();
            if !is_session_locked(None) {
                return Ok(());
            }

            let _ = sync_thread_desktop();
            let fg_hkl = foreground_hkl();
            // Clear any stray characters if the password/PIN box was already focused.
            send_ctrl_a_hkl(fg_hkl);
            std::thread::sleep(Duration::from_millis(30));
            tap_vk_hkl(VK_BACK.0, fg_hkl);
            std::thread::sleep(Duration::from_millis(50));

            let fg_hkl = foreground_hkl();
            let capslock_was_on =
                unsafe { should_toggle_capslock(GetKeyState(VK_CAPITAL.0 as i32)) };
            if capslock_was_on {
                tap_vk_hkl(VK_CAPITAL.0, fg_hkl);
                std::thread::sleep(Duration::from_millis(20));
            }
            {
                let _caps_restore = CapsLockRestoreGuard(capslock_was_on, fg_hkl);
                for ch in credential.chars() {
                    type_credential_char(ch, fg_hkl);
                    std::thread::sleep(Duration::from_millis(10));
                }
            }

            // Return immediately as soon as Windows Hello PIN auto-submits and unlocks.
            if poll_until_unlocked(Duration::from_millis(450), Duration::from_millis(50)) {
                return Ok(());
            }

            let submit_hkl = foreground_hkl();
            tap_vk_hkl(VK_RETURN.0, submit_hkl);
            if poll_until_unlocked(Duration::from_millis(1500), Duration::from_millis(75)) {
                return Ok(());
            }

            if attempt == 0 {
                std::thread::sleep(Duration::from_millis(200));
            }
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

    fn send_input_checked(inputs: &[INPUT]) -> ServiceResponse {
        if inputs.is_empty() {
            return ServiceResponse::ok();
        }
        let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent > 0 {
            ServiceResponse::ok()
        } else {
            let err = std::io::Error::last_os_error();
            ServiceResponse::err(format!("SendInput returned 0: {err}"))
        }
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
                send_input_checked(&[inp])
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
                send_input_checked(&[inp])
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
                send_input_checked(&[inp])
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
                send_input_checked(&inputs)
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
                send_input_checked(&inputs)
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
                send_input_checked(&[inp])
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
                send_input_checked(&inputs)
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

    fn vk_input_hkl(vk: u16, up: bool, fg_hkl: HKL) -> INPUT {
        let hkl_opt = (!fg_hkl.0.is_null()).then_some(fg_hkl);
        let scan = unsafe { MapVirtualKeyExW(vk as u32, MAPVK_VK_TO_VSC, hkl_opt) } as u16;
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: scan,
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

    fn tap_vk_hkl(vk: u16, fg_hkl: HKL) {
        let inputs = [vk_input_hkl(vk, false, fg_hkl), vk_input_hkl(vk, true, fg_hkl)];
        unsafe {
            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn send_ctrl_a_hkl(fg_hkl: HKL) {
        let inputs = [
            vk_input_hkl(VK_CONTROL.0, false, fg_hkl),
            vk_input_hkl(VK_A.0, false, fg_hkl),
            vk_input_hkl(VK_A.0, true, fg_hkl),
            vk_input_hkl(VK_CONTROL.0, true, fg_hkl),
        ];
        unsafe {
            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }

    fn type_credential_char(ch: char, fg_hkl: HKL) {
        if let Ok(code_unit) = u16::try_from(ch as u32) {
            let vk_and_shift = unsafe { VkKeyScanExW(code_unit, fg_hkl) };
            if let Some((vk, need_shift, need_ctrl, need_alt)) =
                decode_vk_key_scan_result(vk_and_shift)
            {
                let mut inputs = Vec::with_capacity(8);
                if need_shift {
                    inputs.push(vk_input_hkl(VK_SHIFT.0, false, fg_hkl));
                }
                if need_ctrl {
                    inputs.push(vk_input_hkl(VK_CONTROL.0, false, fg_hkl));
                }
                if need_alt {
                    inputs.push(vk_input_hkl(VK_MENU.0, false, fg_hkl));
                }
                inputs.push(vk_input_hkl(vk, false, fg_hkl));
                inputs.push(vk_input_hkl(vk, true, fg_hkl));
                if need_alt {
                    inputs.push(vk_input_hkl(VK_MENU.0, true, fg_hkl));
                }
                if need_ctrl {
                    inputs.push(vk_input_hkl(VK_CONTROL.0, true, fg_hkl));
                }
                if need_shift {
                    inputs.push(vk_input_hkl(VK_SHIFT.0, true, fg_hkl));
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
    use std::io::Cursor;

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

    #[test]
    fn pipe_sddl_includes_medium_integrity_no_write_up() {
        assert_eq!(
            PIPE_SDDL,
            "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)S:(ML;;NW;;;ME)"
        );
        #[cfg(windows)]
        {
            use windows::core::PCWSTR;
            use windows::Win32::Foundation::{LocalFree, HLOCAL};
            use windows::Win32::Security::Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            };
            use windows::Win32::Security::PSECURITY_DESCRIPTOR;

            let wide: Vec<u16> = PIPE_SDDL.encode_utf16().chain(Some(0)).collect();
            let mut sd = PSECURITY_DESCRIPTOR::default();
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(wide.as_ptr()),
                    SDDL_REVISION_1,
                    &mut sd,
                    None,
                )
                .expect("PIPE_SDDL must parse cleanly on Windows");
                assert!(!sd.0.is_null());
                let _ = LocalFree(Some(HLOCAL(sd.0)));
            }
        }
    }

    #[test]
    fn bounded_pipe_parser_enforces_max_line_and_zeroizes_stack_buf() {
        let valid = b"{\"cmd\":\"ping\"}\n";
        let mut buf = [0u8; MAX_LINE_BYTES];
        let mut cur = Cursor::new(&valid[..]);
        let n = read_bounded_line_sync(&mut cur, &mut buf).unwrap();
        assert!(matches!(
            parse_bounded_pipe_request(&buf[..n]),
            Ok(ServiceRequest::Ping)
        ));
        buf.zeroize();
        assert!(buf.iter().all(|&b| b == 0));

        // Oversized line without newline must fail cleanly at MAX_LINE_BYTES.
        let oversized = vec![b'a'; MAX_LINE_BYTES + 16];
        let mut cur_over = Cursor::new(&oversized[..]);
        assert!(read_bounded_line_sync(&mut cur_over, &mut buf).is_err());
        buf.zeroize();
        assert!(buf.iter().all(|&b| b == 0));

        // Direct slice > MAX_LINE_BYTES rejected.
        assert!(parse_bounded_pipe_request(&oversized).is_err());
        assert!(parse_bounded_pipe_request(b"   \r\n").is_err());
        assert!(parse_bounded_pipe_request(b"{not-json}\n").is_err());
    }

    #[test]
    fn capslock_and_vk_key_scan_helpers_decode_cleanly() {
        assert!(!should_toggle_capslock(0));
        assert!(!should_toggle_capslock(-128i16)); // only high bit (key down), toggle bit 0 is off
        assert!(should_toggle_capslock(1));
        assert!(should_toggle_capslock(-127i16)); // down + toggled

        assert_eq!(decode_vk_key_scan_result(-1), None);
        assert_eq!(decode_vk_key_scan_result(0x0041), Some((0x41, false, false, false))); // 'a'
        assert_eq!(decode_vk_key_scan_result(0x0141), Some((0x41, true, false, false))); // 'A'
        assert_eq!(decode_vk_key_scan_result(0x0632), Some((0x32, false, true, true))); // AltGr+'2'
        assert_eq!(decode_vk_key_scan_result(0x0841), None); // unsupported Hankaku bit
        assert_eq!(decode_vk_key_scan_result(0x0100), None); // vk == 0 invalid
    }

    #[test]
    fn classify_winlogon_foreground_handles_curtain_logonui_and_others() {
        assert_eq!(
            classify_winlogon_foreground(Some("LockApp.exe")),
            WinlogonForeground::Curtain
        );
        assert_eq!(
            classify_winlogon_foreground(Some("LOCKAPP.EXE")),
            WinlogonForeground::Curtain
        );
        assert_eq!(
            classify_winlogon_foreground(Some(
                r"C:\Windows\SystemApps\Microsoft.LockApp_cw5n1h2txyewy\LockApp.exe"
            )),
            WinlogonForeground::Curtain
        );
        assert_eq!(
            classify_winlogon_foreground(Some("LogonUI.exe")),
            WinlogonForeground::LogonUi
        );
        assert_eq!(
            classify_winlogon_foreground(Some(r"C:\Windows\System32\LogonUI.exe")),
            WinlogonForeground::LogonUi
        );
        assert_eq!(
            classify_winlogon_foreground(None),
            WinlogonForeground::EmptyOrUnknown
        );
        assert_eq!(
            classify_winlogon_foreground(Some("explorer.exe")),
            WinlogonForeground::EmptyOrUnknown
        );
    }
}
