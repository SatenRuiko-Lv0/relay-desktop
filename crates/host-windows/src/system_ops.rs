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
/// Restricts Named Pipe to LocalSystem owner (O:SY), LocalSystem (SY), Built-in Admins (BA),
/// and Interactive User (IU), with Medium mandatory integrity label (No-Write-Up) to block
/// Low/AppContainer callers.
pub(crate) const PIPE_SDDL: &str = "O:SYD:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)S:(ML;;NW;;;ME)";

const SERVICE_STATUS_CACHE_TTL: Duration = Duration::from_secs(5);
const UNLOCK_RATE_LIMIT: Duration = Duration::from_millis(1500);
const UIPI_PIPE_TIMEOUT: Duration = Duration::from_millis(200);
const DEFAULT_PIPE_TIMEOUT: Duration = Duration::from_millis(1200);
#[cfg_attr(not(windows), allow(dead_code))]
const WINLOGON_CAPTURE_PIPE_TIMEOUT: Duration = Duration::from_millis(600);
const UIPI_QUEUE_CAP: usize = 64;
#[cfg_attr(not(windows), allow(dead_code))]
const UNLOCK_DIAG_MAX_BYTES: u64 = 65_536;

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const UNLOCK_POLL_INTERVAL: Duration = Duration::from_millis(120);
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const UNLOCK_TOTAL_TIMEOUT: Duration = Duration::from_millis(16_000);
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const UNLOCK_FAILURE_GRACE: Duration = Duration::from_millis(600);
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const UNLOCK_WORKER_WAIT_MS: u32 = 14_000;
pub(crate) const LOGONUI_ALREADY_READY_WAIT: Duration = Duration::from_millis(220);
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const LOGONUI_GUI_FOCUS_EXTRA_WAIT: Duration = Duration::from_millis(250);
pub(crate) const LOGONUI_TRANSITION_FOCUS_WAIT: Duration = Duration::from_millis(600);
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const LOGONUI_CURTAIN_SECOND_DISMISS_AFTER: Duration = Duration::from_millis(650);
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const LOGONUI_CURTAIN_THIRD_DISMISS_AFTER: Duration = Duration::from_millis(1350);
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const LOGONUI_CURTAIN_TIMEOUT: Duration = Duration::from_millis(2800);
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const LOGONUI_UIA_POST_CLICK_WAIT: Duration = Duration::from_millis(450);
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const LOGONUI_PWD_FOCUS_WAIT: Duration = Duration::from_millis(160);
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const WINLOGON_MOD_DELAY: Duration = Duration::from_millis(12);
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const WINLOGON_KEY_PRESS_HOLD: Duration = Duration::from_millis(25);
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const WINLOGON_INTER_CHAR_DELAY: Duration = Duration::from_millis(25);
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const WINLOGON_AUTOSUBMIT_WAIT: Duration = Duration::from_millis(2200);
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const WINLOGON_RETURN_SUBMIT_WAIT: Duration = Duration::from_millis(2600);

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
    UnlockStatus,
    MouseMoveAbs { vdx: i32, vdy: i32 },
    MouseMoveRel { dx: i32, dy: i32 },
    MouseButton { button: u8, pressed: bool },
    MouseWheel { dx: i16, dy: i16 },
    KeyEvent { scancode: u16, vk: u16, pressed: bool },
    UnicodeText { text: String },
    ClickAbs { vdx: i32, vdy: i32, button: u8 },
    StartWinlogonCapture,
    StopWinlogonCapture,
}

impl std::fmt::Debug for ServiceRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ping => f.write_str("ServiceRequest::Ping"),
            Self::Unlock { .. } => f.write_str("ServiceRequest::Unlock([REDACTED])"),
            Self::UnlockStatus => f.write_str("ServiceRequest::UnlockStatus"),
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
            Self::StartWinlogonCapture => f.write_str("ServiceRequest::StartWinlogonCapture"),
            Self::StopWinlogonCapture => f.write_str("ServiceRequest::StopWinlogonCapture"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnlockJobState {
    Idle,
    InFlight,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceResponse {
    pub ok: bool,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlock_state: Option<UnlockJobState>,
}

impl ServiceResponse {
    pub fn ok() -> Self {
        Self {
            ok: true,
            message: None,
            unlock_state: None,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: Some(msg.into()),
            unlock_state: None,
        }
    }

    pub fn with_unlock_state(ok: bool, message: Option<String>, state: UnlockJobState) -> Self {
        Self {
            ok,
            message,
            unlock_state: Some(state),
        }
    }
}

/// Zero-PII structured diagnostic record emitted by `--unlock-winlogon-worker` as a single
/// JSON line on stdout. Strictly NEVER contains credential bytes, chars, hashes, or usernames.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UnlockDiag {
    #[serde(default)]
    pub initial_desktop: String,
    #[serde(default)]
    pub phase1_fg: String,
    #[serde(default)]
    pub phase1_steps: u8,
    pub desktop: String,
    pub set_desk_err: u32,
    pub fg_before: String,
    pub uia_ok: bool,
    pub uia_pwd_box: bool,
    pub uia_clicked_ok: bool,
    pub uia_clicked_signin: bool,
    pub uia_blocker: String,
    pub curtain_steps: u8,
    pub fg_after: String,
    pub typed_len: usize,
    pub send_ok: u32,
    pub send_fail: u32,
    pub last_err: i32,
    pub post_auto_locked: bool,
    pub ret_sent: bool,
    pub post_ret_locked: bool,
    pub reason: String,
    pub elapsed_ms: u64,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl UnlockDiag {
    pub(crate) fn to_bounded_json_line(&self) -> String {
        let mut s = serde_json::to_string(self).unwrap_or_else(|_| "{\"reason\":\"ser_err\"}".into());
        if s.len() > 1536 {
            let mut shrunk = self.clone();
            shrunk.initial_desktop.truncate(32);
            shrunk.phase1_fg.truncate(32);
            shrunk.desktop.truncate(32);
            shrunk.fg_before.truncate(32);
            shrunk.fg_after.truncate(32);
            shrunk.uia_blocker.truncate(32);
            shrunk.reason.truncate(48);
            s = serde_json::to_string(&shrunk)
                .unwrap_or_else(|_| "{\"reason\":\"truncated\"}".into());
        }
        s.replace(['\r', '\n'], " ")
    }
}

/// Maps structured zero-PII diagnostic reason/blocker codes into concise Chinese user hints.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn unlock_diag_user_message(reason: &str, blocker: &str) -> String {
    match (reason, blocker) {
        ("challenge_a1b2c3", _) | (_, "challenge_a1b2c3") => {
            "检测到锁屏安全验证提示（如 A1B2C3），请直接在锁屏画面上操作".into()
        }
        ("biometric_pending", _) | (_, "biometric_pending") => {
            "检测到锁屏验证提示/人脸识别，请直接在画面上操作".into()
        }
        ("lockout_wait", _) | (_, "lockout_wait") => {
            "锁屏验证尝试过多已暂时锁定，请稍后再试或直接在画面上操作".into()
        }
        ("no_password_box", _) => "未找到密码输入框，请直接在锁屏画面上点击".into(),
        ("curtain_not_dismissed", _) => "锁屏界面未能唤醒密码框，请直接在锁屏画面上点击".into(),
        ("desktop_mismatch", _) | ("attach_failed", _) => {
            "无法连接到系统锁屏桌面，请直接在锁屏画面上操作".into()
        }
        ("send_input_failed", _) => "系统拒绝了锁屏按键注入，请直接在画面上输入".into(),
        _ => "密码或 PIN 校验未通过，请核对后重试".into(),
    }
}

/// Classifies visible `LogonUI` static text into fixed zero-PII blocker codes without retaining
/// any raw text from the screen.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn classify_uia_blocker_text(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("a1b2c3") {
        return Some("challenge_a1b2c3");
    }
    if lower.contains("try again later")
        || lower.contains("too many times")
        || lower.contains("restart your device")
        || lower.contains("sign-in option is disabled")
        || raw.contains("请稍后再试")
        || raw.contains("次数过多")
        || raw.contains("重启设备")
        || raw.contains("已禁用此登录选项")
    {
        return Some("lockout_wait");
    }
    if lower.contains("looking for you")
        || lower.contains("make sure your face")
        || lower.contains("touch the fingerprint")
        || lower.contains("scan your face")
        || lower.contains("scan your finger")
        || raw.contains("正在查找你")
        || raw.contains("请轻触指纹")
        || raw.contains("请看向摄像头")
        || raw.contains("将手指放在")
    {
        return Some("biometric_pending");
    }
    None
}

/// Path to the size-capped zero-PII unlock diagnostic log under the protected service directory.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn unlock_diag_log_path() -> PathBuf {
    let dir = service_binary_path()
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData\RelayDesktop\service"));
    dir.join("unlock_diag.log")
}

/// Appends one JSON-line record to `path`, rotating/trimming old lines so total size stays
/// strictly `<= max_bytes`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn append_diag_log_capped(path: &std::path::Path, line: &str, max_bytes: u64) {
    use std::io::Write;
    let mut entry = line.replace(['\r', '\n'], " ");
    entry.push('\n');
    let max_len = max_bytes as usize;
    if max_len == 0 || entry.len() > max_len {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let existing = std::fs::read(path).unwrap_or_default();
    if existing.len() + entry.len() <= max_len {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = f.write_all(entry.as_bytes());
        }
        return;
    }
    // Keep only the newest tail aligned to a newline boundary so total size stays <= max_len.
    let keep_budget = max_len.saturating_sub(entry.len());
    let start_min = existing.len().saturating_sub(keep_budget);
    let tail_start = existing[start_min..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(existing.len(), |p| start_min + p + 1);
    let mut combined = Vec::with_capacity((existing.len() - tail_start) + entry.len());
    combined.extend_from_slice(&existing[tail_start..]);
    combined.extend_from_slice(entry.as_bytes());
    let _ = std::fs::write(path, combined);
}

/// Fallback US-English Set-1 scancode + shift table for printable ASCII characters when
/// `VkKeyScanExW` / `MapVirtualKeyExW` cannot map under the active `LogonUI` layout.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const fn ascii_us_scancode_fallback(ch: char) -> Option<(u16, bool)> {
    match ch {
        'a' => Some((0x1E, false)),
        'b' => Some((0x30, false)),
        'c' => Some((0x2E, false)),
        'd' => Some((0x20, false)),
        'e' => Some((0x12, false)),
        'f' => Some((0x21, false)),
        'g' => Some((0x22, false)),
        'h' => Some((0x23, false)),
        'i' => Some((0x17, false)),
        'j' => Some((0x24, false)),
        'k' => Some((0x25, false)),
        'l' => Some((0x26, false)),
        'm' => Some((0x32, false)),
        'n' => Some((0x31, false)),
        'o' => Some((0x18, false)),
        'p' => Some((0x19, false)),
        'q' => Some((0x10, false)),
        'r' => Some((0x13, false)),
        's' => Some((0x1F, false)),
        't' => Some((0x14, false)),
        'u' => Some((0x16, false)),
        'v' => Some((0x2F, false)),
        'w' => Some((0x11, false)),
        'x' => Some((0x2D, false)),
        'y' => Some((0x15, false)),
        'z' => Some((0x2C, false)),
        'A' => Some((0x1E, true)),
        'B' => Some((0x30, true)),
        'C' => Some((0x2E, true)),
        'D' => Some((0x20, true)),
        'E' => Some((0x12, true)),
        'F' => Some((0x21, true)),
        'G' => Some((0x22, true)),
        'H' => Some((0x23, true)),
        'I' => Some((0x17, true)),
        'J' => Some((0x24, true)),
        'K' => Some((0x25, true)),
        'L' => Some((0x26, true)),
        'M' => Some((0x32, true)),
        'N' => Some((0x31, true)),
        'O' => Some((0x18, true)),
        'P' => Some((0x19, true)),
        'Q' => Some((0x10, true)),
        'R' => Some((0x13, true)),
        'S' => Some((0x1F, true)),
        'T' => Some((0x14, true)),
        'U' => Some((0x16, true)),
        'V' => Some((0x2F, true)),
        'W' => Some((0x11, true)),
        'X' => Some((0x2D, true)),
        'Y' => Some((0x15, true)),
        'Z' => Some((0x2C, true)),
        '1' => Some((0x02, false)),
        '2' => Some((0x03, false)),
        '3' => Some((0x04, false)),
        '4' => Some((0x05, false)),
        '5' => Some((0x06, false)),
        '6' => Some((0x07, false)),
        '7' => Some((0x08, false)),
        '8' => Some((0x09, false)),
        '9' => Some((0x0A, false)),
        '0' => Some((0x0B, false)),
        '!' => Some((0x02, true)),
        '@' => Some((0x03, true)),
        '#' => Some((0x04, true)),
        '$' => Some((0x05, true)),
        '%' => Some((0x06, true)),
        '^' => Some((0x07, true)),
        '&' => Some((0x08, true)),
        '*' => Some((0x09, true)),
        '(' => Some((0x0A, true)),
        ')' => Some((0x0B, true)),
        '-' => Some((0x0C, false)),
        '_' => Some((0x0C, true)),
        '=' => Some((0x0D, false)),
        '+' => Some((0x0D, true)),
        '[' => Some((0x1A, false)),
        '{' => Some((0x1A, true)),
        ']' => Some((0x1B, false)),
        '}' => Some((0x1B, true)),
        '\\' => Some((0x2B, false)),
        '|' => Some((0x2B, true)),
        ';' => Some((0x27, false)),
        ':' => Some((0x27, true)),
        '\'' => Some((0x28, false)),
        '"' => Some((0x28, true)),
        '`' => Some((0x29, false)),
        '~' => Some((0x29, true)),
        ',' => Some((0x33, false)),
        '<' => Some((0x33, true)),
        '.' => Some((0x34, false)),
        '>' => Some((0x34, true)),
        '/' => Some((0x35, false)),
        '?' => Some((0x35, true)),
        ' ' => Some((0x39, false)),
        _ => None,
    }
}

/// Resolves the Windows System32 directory via `GetSystemDirectoryW` (never trusts CWD/PATH).
pub fn system_directory() -> PathBuf {
    #[cfg(windows)]
    {
        win_impl::get_system_directory()
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(r"C:\Windows\System32")
    }
}

/// Resolves an executable strictly inside the OS System32 directory (e.g., `sc.exe`, `netsh.exe`).
pub fn system_exe_path(name: &str) -> PathBuf {
    system_directory().join(name)
}

/// Resolves the OS `%ProgramData%` directory via `SHGetKnownFolderPath(FOLDERID_ProgramData)`
/// so elevated operations never trust mutable environment variables.
pub fn known_program_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        win_impl::get_program_data_dir()
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("ProgramData")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
    }
}

/// Returns the protected service executable path under `<ProgramData>\RelayDesktop\service\`.
pub fn service_binary_path() -> PathBuf {
    known_program_data_dir()
        .join("RelayDesktop")
        .join("service")
        .join("relay-host-app.exe")
}

/// Rejects reparse points (symlinks/junctions) at `path`.
#[cfg(windows)]
pub fn ensure_not_reparse_point_pub(path: &std::path::Path) -> Result<(), String> {
    win_impl::ensure_not_reparse_point(path)
}

/// Applies a hardened `O:BA` / `SY+BA:F`, `AU+BU:RX` DACL (no non-admin write/delete-child).
#[cfg(windows)]
pub fn apply_hardened_acl_pub(path: &std::path::Path, is_dir: bool) -> Result<(), String> {
    win_impl::apply_hardened_acl(path, is_dir)
}

/// Applies an `O:BA` / `SY+BA` full-control-only DACL (no user write/read) to a file or directory.
#[cfg(windows)]
pub fn apply_admin_only_acl(path: &std::path::Path, is_dir: bool) -> Result<(), String> {
    win_impl::apply_admin_only_acl(path, is_dir)
}

/// Computes a dynamic worker/pipe timeout so long `UnicodeText` injections on credential dialogs
/// are not prematurely killed mid-typing while keeping pointer/key timeouts tight.
pub(crate) fn worker_timeout_for_request(req: &ServiceRequest) -> Duration {
    match req {
        ServiceRequest::UnicodeText { text } => {
            let chars = text.chars().count() as u64;
            Duration::from_millis(800u64.saturating_add(chars.saturating_mul(85)).min(10_000))
        }
        _ => Duration::from_millis(800),
    }
}

/// Returns `true` only for requests that are safe to retry on a respawned worker after an
/// ambiguous write/read error (never retry non-idempotent text/key/click/button commands).
pub(crate) const fn is_idempotent_input_request(req: &ServiceRequest) -> bool {
    matches!(req, ServiceRequest::MouseMoveAbs { .. })
}

/// Validates that a pipe client executable path belongs to a known Relay Desktop binary name
/// and is not located in a temporary or network directory.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn is_allowed_pipe_caller_path(path: &str, service_dir: Option<&std::path::Path>) -> bool {
    let trimmed = path.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if trimmed.is_empty() {
        return false;
    }
    let normalized = trimmed.replace('/', "\\").to_ascii_lowercase();
    if normalized.starts_with(r"\\") || normalized.split('\\').any(|seg| seg == "..") {
        return false;
    }
    if let Some(svc_dir) = service_dir {
        let svc_norm = svc_dir
            .to_string_lossy()
            .replace('/', "\\")
            .to_ascii_lowercase();
        let svc_prefix = format!("{}\\", svc_norm.trim_end_matches('\\'));
        if svc_prefix.len() > 1 && normalized.starts_with(&svc_prefix) {
            return true;
        }
    }
    let base = normalized.rsplit('\\').next().unwrap_or("");
    matches!(base, "relay-host-app.exe" | "host-daemon.exe")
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

/// Returns `true` when a Win32 desktop object name (`UOI_NAME`) identifies the secure
/// `Winlogon` lock-screen desktop (case-insensitive, ignoring trailing NULs/whitespace).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn is_winlogon_desktop_name(name: &str) -> bool {
    name.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace())
        .eq_ignore_ascii_case("winlogon")
}

/// Returns `true` when a Win32 desktop object name (`UOI_NAME`) can host the Windows 10/11
/// lock curtain (`LockApp.exe` on `Default`) or screen saver while `WTS_SESSIONSTATE_LOCK` is set.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const MEDIUM_INTEGRITY_RID: u32 = 0x2000;
pub(crate) const HIGH_INTEGRITY_RID: u32 = 0x3000;
pub(crate) const SYSTEM_INTEGRITY_RID: u32 = 0x4000;

/// Full Win32 desktop access mask (`DESKTOP_READOBJECTS | CREATEWINDOW | CREATEMENU |
/// HOOKCONTROL | JOURNALRECORD | JOURNALPLAYBACK | ENUMERATE | WRITEOBJECTS | SWITCHDESKTOP`).
/// On Windows 11 Build 26300, `0x0181` allows `SetThreadDesktop` yet causes `SendInput` to fail
/// with `ERROR_ACCESS_DENIED (5)` on the lock screen; `0x01FF` + `DF_ALLOWOTHERACCOUNTHOOK` works.
pub(crate) const DESKTOP_INPUT_ATTACH_ACCESS: u32 = 0x01FF;

/// Returns `true` when Windows UIPI blocks `SendInput` from `(self_rid, self_uiaccess)` to
/// `(target_rid, target_uiaccess)`. Notably catches `CredentialUIBroker.exe` (`0x200A`, Medium+10)
/// and same-integrity `UIAccess` targets when the caller does not hold `UIAccess`.
pub(crate) const fn is_target_uipi_protected(
    self_rid: u32,
    self_uiaccess: bool,
    target_rid: u32,
    target_uiaccess: bool,
) -> bool {
    target_rid > self_rid || (target_rid == self_rid && target_uiaccess && !self_uiaccess)
}

/// Returns `true` for Windows credential/secure XAML dialogs where ASCII text should be typed
/// with hardware scancodes (`KEYEVENTF_SCANCODE`) instead of `KEYEVENTF_UNICODE` (`VK_PACKET`).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn is_secure_credential_exe_name(exe_lowercase: &str) -> bool {
    matches!(
        exe_lowercase,
        "credentialuibroker.exe" | "logonui.exe" | "consent.exe" | "lockapp.exe"
    )
}

pub(crate) fn is_lock_curtain_desktop_name(name: &str) -> bool {
    let trimmed = name.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    trimmed.eq_ignore_ascii_case("default") || trimmed.eq_ignore_ascii_case("screen-saver")
}

/// Returns `true` strictly when a full executable path identifies `...\Windows\System32\LogonUI.exe`
/// (normalizing `/` -> `\`, trimming NULs/whitespace, rejecting `..` traversal components).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn is_system32_logonui_path(path: &str) -> bool {
    let trimmed = path.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if trimmed.is_empty() {
        return false;
    }
    let normalized = trimmed.replace('/', "\\").to_ascii_lowercase();
    if normalized.split('\\').any(|seg| seg == "..") {
        return false;
    }
    normalized.ends_with(r"\windows\system32\logonui.exe")
}

/// Returns the calibrated XAML `LogonUI.exe` focus settle delay:
/// - `220ms` when `LogonUI.exe` was already foreground before curtain dismissal;
/// - `600ms` when transitioning from `LockApp.exe` curtain / unknown foreground into `LogonUI.exe`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const fn logonui_focus_settle_delay(was_already_logonui: bool) -> Duration {
    if was_already_logonui {
        LOGONUI_ALREADY_READY_WAIT
    } else {
        LOGONUI_TRANSITION_FOCUS_WAIT
    }
}

static SVC_CACHE: OnceLock<Mutex<Option<(Instant, ServiceStatus)>>> = OnceLock::new();
static SVC_PROBE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

fn svc_cache_cell() -> &'static Mutex<Option<(Instant, ServiceStatus)>> {
    SVC_CACHE.get_or_init(|| Mutex::new(None))
}

fn store_svc_cache(status: ServiceStatus) -> ServiceStatus {
    let mut guard = svc_cache_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = Some((Instant::now(), status.clone()));
    status
}

/// Clears the cached service status so the next status poll re-queries Win32 SCM immediately.
pub fn invalidate_service_status_cache() {
    let mut guard = svc_cache_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

/// Non-blocking cached service status for hot IPC `/host/state` polls.
pub fn cached_service_status() -> ServiceStatus {
    let (cached, needs_refresh) = {
        let guard = svc_cache_cell()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some((ts, st)) => (st.clone(), ts.elapsed() >= SERVICE_STATUS_CACHE_TTL),
            None => (ServiceStatus::default(), true),
        }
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

/// Returns `true` when the pointer target window (at `screen_pt` or under the cursor) is UIPI
/// protected relative to the current host process token (e.g., `CredentialUIBroker.exe` at
/// `Medium + 10`, `UIAccess` windows, Task Manager, elevated terminals, or `SYSTEM` windows).
pub fn is_pointer_target_elevated(screen_pt: Option<(i32, i32)>) -> bool {
    #[cfg(windows)]
    {
        win_impl::is_pointer_target_elevated(screen_pt)
    }
    #[cfg(not(windows))]
    {
        let _ = screen_pt;
        false
    }
}

/// Returns `true` when the active foreground window (`GetForegroundWindow`) is UIPI protected
/// relative to the current host process token, used for keyboard/IME routing.
pub fn is_foreground_window_elevated() -> bool {
    #[cfg(windows)]
    {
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
                // background thread; poll both local lock state and service `UnlockStatus`.
                let deadline = Instant::now() + UNLOCK_TOTAL_TIMEOUT;
                let mut unlock_status_supported = true;
                let mut poll_step: u32 = 0;
                while Instant::now() < deadline {
                    if !win_impl::is_session_locked(None) {
                        return Ok(());
                    }
                    // Query service UnlockStatus every ~120ms (every 2nd 60ms lock-state tick)
                    // so unlock detection stays <= 60ms while pipe polling remains lightweight.
                    if unlock_status_supported && poll_step.is_multiple_of(2) {
                        if let Ok(st_resp) = win_impl::send_pipe_request_with_timeout(
                            &ServiceRequest::UnlockStatus,
                            UIPI_PIPE_TIMEOUT,
                        ) {
                            match st_resp.unlock_state {
                                Some(UnlockJobState::Failed) => {
                                    let reason = st_resp.message.unwrap_or_else(|| {
                                        "解锁未成功，请核对 Windows 密码或 PIN 后重试".into()
                                    });
                                    // Grace window in case WTS lock-state lags worker exit slightly.
                                    let grace_deadline = Instant::now() + UNLOCK_FAILURE_GRACE;
                                    while Instant::now() < grace_deadline {
                                        if !win_impl::is_session_locked(None) {
                                            return Ok(());
                                        }
                                        std::thread::sleep(Duration::from_millis(60));
                                    }
                                    if !win_impl::is_session_locked(None) {
                                        return Ok(());
                                    }
                                    return Err(reason);
                                }
                                Some(UnlockJobState::Succeeded) => {
                                    if !win_impl::is_session_locked(None) {
                                        return Ok(());
                                    }
                                }
                                Some(UnlockJobState::InFlight | UnlockJobState::Idle) => {}
                                None => {
                                    // Backwards compatibility with an older installed service binary.
                                    unlock_status_supported = false;
                                }
                            }
                        }
                    }
                    poll_step = poll_step.wrapping_add(1);
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    let step = (UNLOCK_POLL_INTERVAL / 2).max(Duration::from_millis(40));
                    std::thread::sleep(step.min(rem));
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

/// Best-effort drain of any queued async UIPI input requests before process shutdown.
pub fn flush_uipi_input_queue(timeout: Duration) {
    #[cfg(windows)]
    {
        win_impl::flush_uipi_input_queue(timeout);
    }
    #[cfg(not(windows))]
    {
        let _ = timeout;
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

/// Strictly verifies the active input desktop is `Winlogon` and optionally attaches the calling
/// thread — NEVER attaches to `winsta0\Default`.
#[allow(dead_code)]
pub(crate) fn verify_winlogon_desktop_strict(attach_thread: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        win_impl::verify_winlogon_desktop(attach_thread)
    }
    #[cfg(not(windows))]
    {
        let _ = attach_thread;
        Err("unsupported platform".into())
    }
}

/// Returns `true` strictly when `WTSSessionInfoEx` explicitly reports `WTS_SESSIONSTATE_LOCK`
/// for the current interactive console session.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn is_explicitly_wts_locked() -> bool {
    #[cfg(windows)]
    {
        win_impl::is_explicitly_wts_locked()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Queries the active input desktop's `UOI_NAME` (`"Default"`, `"Winlogon"`, `"Screen-saver"`, ...).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn query_active_input_desktop_name() -> Option<String> {
    #[cfg(windows)]
    {
        win_impl::query_active_input_desktop_name()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Attaches the calling thread to the active input desktop (`Winlogon`, or `Default`/`Screen-saver`
/// for Windows 11 `LockApp.exe`) STRICTLY while `is_explicitly_wts_locked()` is `true`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn attach_locked_input_desktop_strict() -> Result<String, String> {
    #[cfg(windows)]
    {
        win_impl::attach_locked_input_desktop_for_worker()
    }
    #[cfg(not(windows))]
    {
        Err("unsupported platform".into())
    }
}

/// Requests `RelayDesktopService` to start or renew the on-demand `Winlogon` capture worker lease.
pub fn ensure_winlogon_capture_active() -> bool {
    if !cached_service_status().pipe_ready {
        return false;
    }
    #[cfg(windows)]
    {
        win_impl::send_pipe_request_with_timeout(
            &ServiceRequest::StartWinlogonCapture,
            WINLOGON_CAPTURE_PIPE_TIMEOUT,
        )
        .map(|r| r.ok)
        .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Signals `RelayDesktopService` to stop the on-demand `Winlogon` capture worker immediately.
pub fn stop_winlogon_capture() {
    #[cfg(windows)]
    {
        if !cached_service_status().pipe_ready {
            return;
        }
        let _ = win_impl::send_pipe_request_with_timeout(
            &ServiceRequest::StopWinlogonCapture,
            UIPI_PIPE_TIMEOUT,
        );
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

/// Internal `SYSTEM` helper executed in the active console session strictly on `winsta0\Winlogon`
/// (`--winlogon-input-worker`) to route manual remote clicks/keys to the live lock screen.
pub fn run_winlogon_input_worker() -> Result<(), String> {
    #[cfg(windows)]
    {
        win_impl::run_winlogon_input_worker()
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
    use std::io::{Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::FromRawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
    use std::sync::mpsc::{self, SyncSender, TrySendError};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, LocalFree, ERROR_ACCESS_DENIED, ERROR_IO_PENDING, ERROR_MORE_DATA,
        ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_SERVICE_DOES_NOT_EXIST, GENERIC_READ,
        GENERIC_WRITE, HANDLE, HLOCAL, HWND, INVALID_HANDLE_VALUE, POINT, RECT, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    };
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
        SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT, SE_KERNEL_OBJECT,
    };
    use windows::Win32::Security::{
        DuplicateTokenEx, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
        GetSidIdentifierAuthority, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
        SecurityImpersonation, SetTokenInformation, TokenIntegrityLevel, TokenPrimary,
        TokenSessionId, TokenUIAccess, TokenUser, ACL, DACL_SECURITY_INFORMATION,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        PSID, SECURITY_ATTRIBUTES, TOKEN_ALL_ACCESS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
        TOKEN_USER,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, WriteFile, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, CreatePipe, DisconnectNamedPipe,
        GetNamedPipeClientProcessId, GetNamedPipeServerProcessId, PeekNamedPipe, WaitNamedPipeW,
        PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows::Win32::System::Power::{
        SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    };
    use windows::Win32::System::RemoteDesktop::{
        ProcessIdToSessionId, WTSFreeMemory, WTSGetActiveConsoleSessionId,
        WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW, WTS_CURRENT_SERVER_HANDLE,
        WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK,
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
        CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
        DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
        DF_ALLOWOTHERACCOUNTHOOK, UOI_NAME,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, CreateProcessAsUserW, DeleteProcThreadAttributeList, GetCurrentProcess,
        GetExitCodeProcess, InitializeProcThreadAttributeList, OpenProcess, OpenProcessToken,
        QueryFullProcessImageNameW, ResetEvent, SetEvent, TerminateProcess,
        UpdateProcThreadAttribute, WaitForMultipleObjects, WaitForSingleObject, CREATE_NO_WINDOW,
        EXTENDED_STARTUPINFO_PRESENT, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
        PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
        STARTF_USESTDHANDLES, STARTUPINFOEXW,
    };
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationElement, TreeScope_Descendants,
        UIA_ButtonControlTypeId, UIA_ControlTypePropertyId, UIA_EditControlTypeId,
        UIA_TextControlTypeId,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyState, GetKeyboardLayout, MapVirtualKeyExW, SendInput, VkKeyScanExW, HKL, INPUT,
        INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
        MAPVK_VK_TO_VSC_EX, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
        MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
        MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY, VK_A,
        VK_BACK, VK_CAPITAL, VK_CONTROL, VK_MENU, VK_RETURN, VK_SHIFT, VK_SPACE,
    };
    use windows::Win32::UI::Shell::{
        FOLDERID_ProgramData, SHGetKnownFolderPath, ShellExecuteW, KF_FLAG_DEFAULT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetSystemMetrics,
        GetWindowThreadProcessId, WindowFromPoint, GA_ROOT, GUITHREADINFO, SM_CXSCREEN,
        SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        SW_HIDE,
    };
    use zeroize::Zeroizing;

    use super::*;
    use crate::autostart::decode_command_text;
    use crate::capture::CaptureBounds;
    use crate::control::mouse_key::{split_extended_scancode, sync_thread_desktop};
    use crate::winlogon_capture::{WinlogonShmHost, WINLOGON_LEASE_MS};

    const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;
    const PID_ELEVATION_CACHE_TTL: Duration = Duration::from_millis(250);
    const SERVICE_STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
    const PIPE_READ_DEADLINE: Duration = Duration::from_millis(1500);
    const PIPE_WRITE_DEADLINE: Duration = Duration::from_millis(1000);

    // Declared directly so we do not need an extra Cargo feature for `Win32_System_SystemInformation`.
    #[link(name = "kernel32")]
    extern "system" {
        fn GetSystemDirectoryW(lp_buffer: *mut u16, u_size: u32) -> u32;
    }

    pub(crate) fn get_system_directory() -> PathBuf {
        let mut buf = [0u16; 260];
        let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if len > 0 && len < buf.len() {
            return PathBuf::from(String::from_utf16_lossy(&buf[..len]));
        }
        if len >= buf.len() {
            let mut large = vec![0u16; len + 1];
            let written =
                unsafe { GetSystemDirectoryW(large.as_mut_ptr(), large.len() as u32) } as usize;
            if written > 0 && written < large.len() {
                return PathBuf::from(String::from_utf16_lossy(&large[..written]));
            }
        }
        PathBuf::from(r"C:\Windows\System32")
    }

    pub(crate) fn get_program_data_dir() -> PathBuf {
        unsafe {
            if let Ok(pwstr) =
                SHGetKnownFolderPath(&FOLDERID_ProgramData, KF_FLAG_DEFAULT, None)
            {
                let mut len = 0usize;
                while *pwstr.0.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(pwstr.0, len);
                let path = PathBuf::from(String::from_utf16_lossy(slice));
                CoTaskMemFree(Some(pwstr.0.cast()));
                if !path.as_os_str().is_empty() {
                    return path;
                }
            }
        }
        PathBuf::from(r"C:\ProgramData")
    }

    unsafe fn is_local_system_sid(sid: PSID) -> bool {
        if sid.is_invalid() {
            return false;
        }
        let count = *GetSidSubAuthorityCount(sid);
        if count != 1 {
            return false;
        }
        let auth = &*GetSidIdentifierAuthority(sid);
        auth.Value == [0, 0, 0, 0, 0, 5] && *GetSidSubAuthority(sid, 0) == 18
    }

    unsafe fn is_builtin_admins_sid(sid: PSID) -> bool {
        if sid.is_invalid() {
            return false;
        }
        let count = *GetSidSubAuthorityCount(sid);
        if count != 2 {
            return false;
        }
        let auth = &*GetSidIdentifierAuthority(sid);
        auth.Value == [0, 0, 0, 0, 0, 5]
            && *GetSidSubAuthority(sid, 0) == 32
            && *GetSidSubAuthority(sid, 1) == 544
    }

    fn query_service_running_pid() -> Option<u32> {
        let svc_wide = to_wide_null(SERVICE_NAME);
        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT).ok()?;
            let _scm_guard = ScHandleGuard(scm);
            let svc = OpenServiceW(scm, PCWSTR(svc_wide.as_ptr()), SERVICE_QUERY_STATUS).ok()?;
            let _svc_guard = ScHandleGuard(svc);
            let mut ssp = SERVICE_STATUS_PROCESS::default();
            let mut needed = 0u32;
            let buf = std::slice::from_raw_parts_mut(
                (&mut ssp as *mut SERVICE_STATUS_PROCESS).cast::<u8>(),
                std::mem::size_of::<SERVICE_STATUS_PROCESS>(),
            );
            if QueryServiceStatusEx(svc, SC_STATUS_PROCESS_INFO, Some(buf), &mut needed).is_ok()
                && ssp.dwCurrentState == SERVICE_RUNNING
                && ssp.dwProcessId != 0
            {
                Some(ssp.dwProcessId)
            } else {
                None
            }
        }
    }

    /// Verifies that the named pipe server is genuinely `LocalSystem` (`S-1-5-18`) (or the live
    /// running `RelayDesktopService` SCM process when a pre-`O:SY` legacy service owns the pipe
    /// under `BUILTIN\Administrators`) BEFORE any bytes (including plaintext unlock credentials)
    /// are written to the pipe.
    fn verify_pipe_server_is_system(pipe: HANDLE) -> Result<(), String> {
        unsafe {
            let mut server_pid: u32 = 0;
            if GetNamedPipeServerProcessId(pipe, &mut server_pid).is_err() || server_pid == 0 {
                return Err("failed to verify pipe server process id".into());
            }

            // 1. Check pipe kernel object owner SID via GetSecurityInfo.
            let mut owner_sid = PSID::default();
            let mut sd = PSECURITY_DESCRIPTOR::default();
            let owner_err = GetSecurityInfo(
                pipe,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                Some(&mut owner_sid),
                None,
                None,
                None,
                Some(&mut sd),
            );
            let _sd_guard = SecurityDescGuard(sd);
            if owner_err.0 != 0 || owner_sid.is_invalid() {
                return Err("failed to read pipe server owner SID".into());
            }
            let owner_is_sy = is_local_system_sid(owner_sid);
            let owner_is_ba = is_builtin_admins_sid(owner_sid);
            if !owner_is_sy && !owner_is_ba {
                return Err("refusing pipe server not owned by LocalSystem".into());
            }

            // 2. If server process token is queryable, strictly require TokenUser == S-1-5-18.
            if let Ok(proc_h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, server_pid) {
                let _proc_guard = HandleGuard(proc_h);
                let mut tok = HANDLE::default();
                if OpenProcessToken(proc_h, TOKEN_QUERY, &mut tok).is_ok() {
                    let _tok_guard = HandleGuard(tok);
                    let mut buf = [0u8; 128];
                    let mut needed = 0u32;
                    if GetTokenInformation(
                        tok,
                        TokenUser,
                        Some(buf.as_mut_ptr().cast()),
                        buf.len() as u32,
                        &mut needed,
                    )
                    .is_ok()
                    {
                        let user = &*(buf.as_ptr() as *const TOKEN_USER);
                        if !is_local_system_sid(user.User.Sid) {
                            return Err("refusing pipe server not running as LocalSystem".into());
                        }
                        return Ok(());
                    }
                }
            }

            // 3. When token cannot be inspected from a lower-integrity client, require the server
            //    PID to match the live SCM PID for `RelayDesktopService` (also preserving
            //    compatibility with pre-`O:SY` legacy `RelayDesktopService` binaries owned by BA).
            if let Some(svc_pid) = query_service_running_pid() {
                if server_pid == svc_pid {
                    return Ok(());
                }
                return Err("refusing pipe server PID mismatch with RelayDesktopService".into());
            }
            if owner_is_sy {
                return Err("cannot confirm RelayDesktopService is running for pipe server".into());
            }
            Err("refusing unverified pipe server".into())
        }
    }

    static SPAWN_PIPE_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();
    fn spawn_pipe_lock() -> &'static Mutex<()> {
        SPAWN_PIPE_MUTEX.get_or_init(|| Mutex::new(()))
    }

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

    struct CapsLockRestoreGuard(bool, HKL, bool);
    impl Drop for CapsLockRestoreGuard {
        fn drop(&mut self) {
            if self.0 && is_credential_target_still_safe(self.2) {
                let mut ok = 0u32;
                let mut fail = 0u32;
                let mut err = 0i32;
                tap_vk_scancode(VK_CAPITAL.0, self.1, &mut ok, &mut fail, &mut err);
            }
        }
    }

    struct SimpleCapsLockRestoreGuard(bool, HKL);
    impl Drop for SimpleCapsLockRestoreGuard {
        fn drop(&mut self) {
            if self.0 {
                let mut ok = 0u32;
                let mut fail = 0u32;
                let mut err = 0i32;
                tap_vk_scancode(VK_CAPITAL.0, self.1, &mut ok, &mut fail, &mut err);
            }
        }
    }

    struct ComGuard(bool);
    impl ComGuard {
        fn init_mta() -> Self {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            // Both S_OK and S_FALSE require a matching CoUninitialize(); RPC_E_CHANGED_MODE does not.
            Self(hr.is_ok())
        }
    }
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    struct UnlockInFlightGuard {
        completed: bool,
    }
    impl Drop for UnlockInFlightGuard {
        fn drop(&mut self) {
            if !self.completed {
                set_unlock_job_status(UnlockJobStatus::Failed("解锁任务异常中断，请重试".into()));
            }
            UNLOCK_IN_FLIGHT.store(false, Ordering::Release);
        }
    }

    pub fn lock_workstation() -> Result<(), String> {
        unsafe { LockWorkStation().map_err(|e| format!("LockWorkStation failed: {e}")) }
    }

    pub fn run_shutdown_exe(args: &[&str]) -> Result<(), String> {
        let out = Command::new(system_exe_path("shutdown.exe"))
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

    /// Reads the `UOI_NAME` of an open desktop handle trimmed of trailing NULs/whitespace.
    fn query_desktop_name(hdesk: windows::Win32::System::StationsAndDesktops::HDESK) -> String {
        let mut name_buf = [0u16; 128];
        let mut needed = 0u32;
        let ok = unsafe {
            GetUserObjectInformationW(
                HANDLE(hdesk.0),
                UOI_NAME,
                Some(name_buf.as_mut_ptr() as *mut _),
                (name_buf.len() * 2) as u32,
                Some(&mut needed),
            )
            .is_ok()
        };
        if !ok {
            return String::new();
        }
        let len = (needed as usize / 2).min(name_buf.len());
        String::from_utf16_lossy(&name_buf[..len])
            .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace())
            .to_owned()
    }

    /// Queries the active input desktop's `UOI_NAME` (`"Default"`, `"Winlogon"`, etc.).
    pub(crate) fn query_active_input_desktop_name() -> Option<String> {
        let access = DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0);
        let hdesk = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) }.ok()?;
        let name = query_desktop_name(hdesk);
        unsafe {
            let _ = CloseDesktop(hdesk);
        }
        if name.is_empty() {
            None
        } else {
            Some(name)
        }
    }

    /// Returns `true` strictly when `WTSSessionInfoEx` explicitly reports `WTS_SESSIONSTATE_LOCK`.
    pub(crate) fn is_explicitly_wts_locked() -> bool {
        query_wts_session_lock_state(WTS_CURRENT_SESSION) == Some(true)
    }

    /// Attaches the calling thread to the active input desktop (`Winlogon`, or `Default` /
    /// `Screen-saver` for Windows 11 `LockApp.exe`) STRICTLY while `is_explicitly_wts_locked()`.
    pub(crate) fn attach_locked_input_desktop_for_worker() -> Result<String, String> {
        if !is_explicitly_wts_locked() {
            return Err("session_unlocked".into());
        }
        let access = DESKTOP_ACCESS_FLAGS(DESKTOP_INPUT_ATTACH_ACCESS);
        let hdesk = unsafe { OpenInputDesktop(DF_ALLOWOTHERACCOUNTHOOK, false, access) }
            .map_err(|e| format!("open_input_desktop_err={:#x}", e.code().0 as u32))?;
        let name = query_desktop_name(hdesk);
        if !is_winlogon_desktop_name(&name) && !is_lock_curtain_desktop_name(&name) {
            unsafe {
                let _ = CloseDesktop(hdesk);
            }
            return Err(format!("desktop={name}"));
        }
        if !is_explicitly_wts_locked() {
            unsafe {
                let _ = CloseDesktop(hdesk);
            }
            return Err("session_unlocked".into());
        }
        if let Err(e) = unsafe { SetThreadDesktop(hdesk) } {
            let code = e.code().0 as u32;
            unsafe {
                let _ = CloseDesktop(hdesk);
            }
            return Err(format!("set_thread_desktop_err={code:#x}"));
        }
        unsafe {
            let _ = CloseDesktop(hdesk);
        }
        Ok(name)
    }

    /// Fast single-shot check returning `true` strictly when the active input desktop is `Winlogon`.
    fn check_input_desktop_winlogon_once() -> bool {
        query_active_input_desktop_name().is_some_and(|n| is_winlogon_desktop_name(&n))
    }

    /// Returns `true` strictly when credential injection remains safe:
    /// - session is locked, AND
    /// - either active input desktop is `Winlogon`, OR (only if verified during Phase 2)
    ///   `WTS_SESSIONSTATE_LOCK` is explicitly set and foreground is System32 `LogonUI.exe`.
    fn is_credential_target_still_safe(allow_system32_logonui_on_default: bool) -> bool {
        if !is_session_locked(None) {
            return false;
        }
        if check_input_desktop_winlogon_once() {
            return true;
        }
        if allow_system32_logonui_on_default && is_explicitly_wts_locked() {
            return foreground_full_image_path()
                .as_deref()
                .is_some_and(is_system32_logonui_path);
        }
        false
    }

    /// Verifies the active input desktop is `Winlogon` (retrying up to `8 x 50ms` if `Screen-saver`
    /// or transient `OpenInputDesktop` errors occur while locked, sending a relative mouse nudge to
    /// wake `Screen-saver`) and optionally attaches the calling thread strictly to `Winlogon`.
    /// NEVER attaches to `winsta0\Default`.
    ///
    /// Returns `(result, observed_desktop_name, set_thread_desktop_err_code)`.
    fn attach_winlogon_desktop_diag(attach_thread: bool) -> (Result<(), String>, String, u32) {
        let mut last_desktop = String::new();
        let mut last_err = String::new();
        for attempt in 0..8 {
            if !is_session_locked(None) {
                return (Err("session_unlocked".into()), last_desktop, 0);
            }
            let (desk_flags, access) = if attach_thread {
                (
                    DF_ALLOWOTHERACCOUNTHOOK,
                    DESKTOP_ACCESS_FLAGS(DESKTOP_INPUT_ATTACH_ACCESS),
                )
            } else {
                (
                    DESKTOP_CONTROL_FLAGS(0),
                    DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0),
                )
            };
            match unsafe { OpenInputDesktop(desk_flags, false, access) } {
                Ok(hdesk) => {
                    let name = query_desktop_name(hdesk);
                    last_desktop = name.clone();
                    if is_winlogon_desktop_name(&name) {
                        if attach_thread {
                            if let Err(e) = unsafe { SetThreadDesktop(hdesk) } {
                                let code = e.code().0 as u32;
                                unsafe {
                                    let _ = CloseDesktop(hdesk);
                                }
                                return (
                                    Err(format!("set_thread_desktop_err={code:#x}")),
                                    name,
                                    code,
                                );
                            }
                        }
                        unsafe {
                            let _ = CloseDesktop(hdesk);
                        }
                        return (Ok(()), name, 0);
                    }
                    unsafe {
                        let _ = CloseDesktop(hdesk);
                    }
                    if name.eq_ignore_ascii_case("screen-saver") {
                        unsafe {
                            let _ =
                                SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
                        }
                        send_rel_nudge();
                        last_err = format!("desktop={name}");
                        if attempt < 7 {
                            std::thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                        return (Err(last_err), name, 0);
                    }
                    // NEVER attach to `Default` or any unknown desktop.
                    return (Err(format!("desktop={name}")), name, 0);
                }
                Err(e) => {
                    let code = e.code().0 as u32;
                    last_err = format!("open_input_desktop_err={code:#x}");
                    if attempt < 7 {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            }
        }
        (Err(last_err), last_desktop, 0)
    }

    #[allow(dead_code)]
    pub(crate) fn verify_winlogon_desktop(attach_thread: bool) -> Result<(), String> {
        attach_winlogon_desktop_diag(attach_thread).0
    }

    /// Queries `WTSSessionInfoEx` for `session_id`:
    /// - `Some(true)` on `WTS_SESSIONSTATE_LOCK`
    /// - `Some(false)` ONLY on `WTS_SESSIONSTATE_UNLOCK`
    /// - `None` on API error, unexpected level, or `WTS_SESSIONSTATE_UNKNOWN`.
    fn query_wts_session_lock_state(session_id: u32) -> Option<bool> {
        unsafe {
            let mut ptr: PWSTR = PWSTR::null();
            let mut bytes: u32 = 0;
            let res = WTSQuerySessionInformationW(
                Some(WTS_CURRENT_SERVER_HANDLE),
                session_id,
                WTSSessionInfoEx,
                &mut ptr,
                &mut bytes,
            );
            let state = if res.is_ok()
                && !ptr.is_null()
                && (bytes as usize) >= std::mem::size_of::<WTSINFOEXW>()
            {
                let info = &*(ptr.0 as *const WTSINFOEXW);
                if info.Level == 1 {
                    let flags = info.Data.WTSInfoExLevel1.SessionFlags as u32;
                    if flags == WTS_SESSIONSTATE_LOCK {
                        Some(true)
                    } else if flags == WTS_SESSIONSTATE_UNLOCK {
                        Some(false)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            if !ptr.is_null() {
                WTSFreeMemory(ptr.0 as *mut _);
            }
            state
        }
    }

    pub fn is_session_locked(session_id: Option<u32>) -> bool {
        let sid = session_id.unwrap_or(WTS_CURRENT_SESSION);
        if let Some(locked) = query_wts_session_lock_state(sid) {
            return locked;
        }
        // Fallback only for in-session checks (`session_id.is_none()`): check active input desktop.
        if session_id.is_none() {
            return match unsafe {
                OpenInputDesktop(
                    DESKTOP_CONTROL_FLAGS(0),
                    false,
                    DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0),
                )
            } {
                Ok(hdesk) => {
                    let name = query_desktop_name(hdesk);
                    unsafe {
                        let _ = CloseDesktop(hdesk);
                    }
                    is_winlogon_desktop_name(&name)
                }
                Err(_) => true,
            };
        }
        false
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

    unsafe fn query_token_integrity_and_uiaccess(token: HANDLE) -> Option<(u32, bool)> {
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
            return None;
        }
        let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        if label.Label.Sid.is_invalid() {
            return None;
        }
        let count = *GetSidSubAuthorityCount(label.Label.Sid);
        if count == 0 {
            return None;
        }
        let rid = *GetSidSubAuthority(label.Label.Sid, (count - 1) as u32);

        let mut uiaccess_val = 0u32;
        let mut uiaccess_needed = 0u32;
        let uiaccess = GetTokenInformation(
            token,
            TokenUIAccess,
            Some((&mut uiaccess_val as *mut u32).cast()),
            std::mem::size_of::<u32>() as u32,
            &mut uiaccess_needed,
        )
        .is_ok()
            && uiaccess_val != 0;

        Some((rid, uiaccess))
    }

    fn self_integrity_and_uiaccess() -> (u32, bool) {
        static SELF_TOKEN_INFO: OnceLock<(u32, bool)> = OnceLock::new();
        *SELF_TOKEN_INFO.get_or_init(|| unsafe {
            let fallback_rid = if crate::control::is_process_elevated() {
                HIGH_INTEGRITY_RID
            } else {
                MEDIUM_INTEGRITY_RID
            };
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return (fallback_rid, false);
            }
            let _tok_guard = HandleGuard(token);
            query_token_integrity_and_uiaccess(token).unwrap_or((fallback_rid, false))
        })
    }

    unsafe fn is_pid_elevated(pid: u32) -> bool {
        let (self_rid, self_uiaccess) = self_integrity_and_uiaccess();
        if self_rid >= SYSTEM_INTEGRITY_RID {
            return false;
        }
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

        let Some((target_rid, target_uiaccess)) = query_token_integrity_and_uiaccess(token) else {
            return false;
        };
        is_target_uipi_protected(self_rid, self_uiaccess, target_rid, target_uiaccess)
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

    static UIPI_PENDING: AtomicUsize = AtomicUsize::new(0);

    pub fn enqueue_uipi_service_input(req: &ServiceRequest) -> Result<(), String> {
        static UIPI_TX: OnceLock<SyncSender<ServiceRequest>> = OnceLock::new();
        let tx = UIPI_TX.get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<ServiceRequest>(UIPI_QUEUE_CAP);
            let _ = std::thread::Builder::new()
                .name("relay-uipi-fwd".into())
                .spawn(move || {
                    let mut last_err_log: Option<Instant> = None;
                    while let Ok(item) = rx.recv() {
                        let req_timeout = match item {
                            ServiceRequest::UnicodeText { .. } => {
                                worker_timeout_for_request(&item)
                                    .saturating_add(Duration::from_millis(250))
                            }
                            _ => UIPI_PIPE_TIMEOUT,
                        };
                        if let Err(err) = send_pipe_request_with_timeout(&item, req_timeout) {
                            if last_err_log
                                .is_none_or(|t| t.elapsed() >= Duration::from_secs(3))
                            {
                                last_err_log = Some(Instant::now());
                                tracing::debug!(%err, "UIPI pipe forward failed");
                            }
                            invalidate_service_status_cache();
                        }
                        UIPI_PENDING.fetch_sub(1, Ordering::AcqRel);
                    }
                });
            tx
        });
        UIPI_PENDING.fetch_add(1, Ordering::AcqRel);
        match tx.try_send(req.clone()) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                UIPI_PENDING.fetch_sub(1, Ordering::AcqRel);
                Err("uipi input queue full".into())
            }
            Err(TrySendError::Disconnected(_)) => {
                UIPI_PENDING.fetch_sub(1, Ordering::AcqRel);
                Err("uipi forwarder stopped".into())
            }
        }
    }

    pub fn flush_uipi_input_queue(timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while UIPI_PENDING.load(Ordering::Acquire) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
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

    pub(crate) fn ensure_not_reparse_point(path: &Path) -> Result<(), String> {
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

    pub(crate) fn apply_admin_only_acl(path: &Path, is_dir: bool) -> Result<(), String> {
        let sddl = if is_dir {
            "O:BAD:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)"
        } else {
            "O:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)"
        };
        apply_sddl_acl(path, sddl, is_dir, true)
    }

    pub(crate) fn apply_hardened_acl(path: &Path, is_dir: bool) -> Result<(), String> {
        let sddl = if is_dir {
            "O:BAD:P(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)(A;OICI;GRGX;;;AU)(A;OICI;GRGX;;;BU)"
        } else {
            "O:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGX;;;AU)(A;;GRGX;;;BU)"
        };
        apply_sddl_acl(path, sddl, is_dir, false)
    }

    fn apply_sddl_acl(path: &Path, sddl: &str, is_dir: bool, admin_only: bool) -> Result<(), String> {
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
        // Fallback via System32\icacls.exe using locale-independent well-known SIDs.
        let icacls_exe = system_exe_path("icacls.exe");
        let path_str = path.to_string_lossy().to_string();
        let _ = Command::new(&icacls_exe)
            .args([&path_str, "/setowner", "*S-1-5-32-544"])
            .creation_flags(CREATE_NO_WINDOW_FLAG)
            .output();
        let mut args = vec![path_str.as_str(), "/inheritance:r", "/grant:r"];
        if admin_only {
            if is_dir {
                args.extend(["*S-1-5-18:(OI)(CI)F", "*S-1-5-32-544:(OI)(CI)F"]);
            } else {
                args.extend(["*S-1-5-18:F", "*S-1-5-32-544:F"]);
            }
        } else if is_dir {
            args.extend([
                "*S-1-5-18:(OI)(CI)F",
                "*S-1-5-32-544:(OI)(CI)F",
                "*S-1-5-11:(OI)(CI)RX",
                "*S-1-5-32-545:(OI)(CI)RX",
            ]);
        } else {
            args.extend([
                "*S-1-5-18:F",
                "*S-1-5-32-544:F",
                "*S-1-5-11:RX",
                "*S-1-5-32-545:RX",
            ]);
        }
        let out = Command::new(&icacls_exe)
            .args(args)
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
            let _ = Command::new(system_exe_path("sc.exe"))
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

        let sc_exe = system_exe_path("sc.exe");

        // Stop cleanly and wait for SERVICE_STOPPED before removing/recreating or replacing exe.
        let _ = stop_and_wait_service_stopped(SERVICE_STOP_WAIT_TIMEOUT);
        let _ = Command::new(&sc_exe)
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
        let create = Command::new(&sc_exe)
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

        let _ = Command::new(&sc_exe)
            .args([
                "description",
                SERVICE_NAME,
                "Enables Windows lock-screen one-tap unlock and elevated window control for Relay Desktop.",
            ])
            .creation_flags(CREATE_NO_WINDOW_FLAG)
            .output();

        configure_service_failure_recovery();

        let start = Command::new(&sc_exe)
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
        let sc_exe = system_exe_path("sc.exe");
        let _ = stop_and_wait_service_stopped(SERVICE_STOP_WAIT_TIMEOUT);
        let del = Command::new(&sc_exe)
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
        let diag_log = unlock_diag_log_path();
        let _ = std::fs::remove_file(&diag_log);
        if let Some(svc_dir) = dst_exe.parent() {
            let _ = std::fs::remove_file(svc_dir.join("relay-host-app.exe.new"));
            let _ = std::fs::remove_dir(svc_dir);
            if let Some(base_dir) = svc_dir.parent() {
                let _ = std::fs::remove_dir(base_dir.join("tmp"));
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

        // Mutual auth: verify the pipe server is LocalSystem (or the live RelayDesktopService SCM
        // PID for pre-`O:SY` legacy services) BEFORE writing any bytes or unlock credentials.
        verify_pipe_server_is_system(pipe_handle)?;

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

    #[derive(Debug, Clone)]
    enum UnlockJobStatus {
        InFlight {
            #[allow(dead_code)]
            started: Instant,
        },
        Succeeded,
        Failed(String),
    }

    static SVC_STOP: AtomicBool = AtomicBool::new(false);
    static UNLOCK_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    static UNLOCK_JOB_STATUS: OnceLock<Mutex<Option<UnlockJobStatus>>> = OnceLock::new();
    static SVC_STATUS_HANDLE: OnceLock<Mutex<Option<isize>>> = OnceLock::new();
    static SVC_STOP_EVENT: OnceLock<Mutex<Option<isize>>> = OnceLock::new();
    static SVC_ACTIVE_PIPE: AtomicIsize = AtomicIsize::new(0);

    fn unlock_job_status_cell() -> &'static Mutex<Option<UnlockJobStatus>> {
        UNLOCK_JOB_STATUS.get_or_init(|| Mutex::new(None))
    }

    fn set_unlock_job_status(status: UnlockJobStatus) {
        if let Ok(mut g) = unlock_job_status_cell().lock() {
            *g = Some(status);
        }
    }

    fn query_unlock_job_status() -> ServiceResponse {
        let guard = unlock_job_status_cell().lock().ok();
        match guard.as_deref().and_then(|opt| opt.as_ref()) {
            Some(UnlockJobStatus::InFlight { .. }) => {
                ServiceResponse::with_unlock_state(true, None, UnlockJobState::InFlight)
            }
            Some(UnlockJobStatus::Succeeded) => {
                ServiceResponse::with_unlock_state(true, None, UnlockJobState::Succeeded)
            }
            Some(UnlockJobStatus::Failed(reason)) => ServiceResponse::with_unlock_state(
                false,
                Some(reason.clone()),
                UnlockJobState::Failed,
            ),
            None => ServiceResponse::with_unlock_state(true, None, UnlockJobState::Idle),
        }
    }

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

        run_service_pipe_loop(stop_ev, || {
            report_service_status(SERVICE_RUNNING.0, 0, 0);
        });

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
        stdout_read: File,
    }

    impl UipiWorkerBridge {
        fn spawn_on_desktop(
            session_id: u32,
            desktop_name: &str,
            arg: &str,
        ) -> Result<Self, String> {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let (proc_handle, stdin_write, stdout_read) = spawn_system_with_stdio(
                session_id,
                desktop_name,
                &exe.to_string_lossy(),
                arg,
                true,
            )?;
            let proc_guard = HandleGuard(proc_handle);
            let stdin_guard = HandleGuard(stdin_write);
            let stdout_handle = stdout_read
                .ok_or_else(|| "missing worker stdout handle".to_string())?;
            let stdin_file = unsafe { File::from_raw_handle(stdin_guard.into_raw().0) };
            let stdout_file = unsafe { File::from_raw_handle(stdout_handle.0) };
            Ok(Self {
                session_id,
                process_handle: proc_guard.into_raw(),
                stdin_write: stdin_file,
                stdout_read: stdout_file,
            })
        }

        fn send(&mut self, req: &ServiceRequest) -> Result<ServiceResponse, (bool, String)> {
            let mut line = serde_json::to_string(req).map_err(|e| (false, e.to_string()))?;
            line.push('\n');
            if let Err(e) = self
                .stdin_write
                .write_all(line.as_bytes())
                .and_then(|_| self.stdin_write.flush())
            {
                // Write failed: safe to respawn/retry only for idempotent commands or if write
                // failed immediately (BrokenPipe before partial delivery).
                let safe = is_idempotent_input_request(req)
                    || e.kind() == std::io::ErrorKind::BrokenPipe;
                return Err((safe, format!("worker stdin write failed: {e}")));
            }
            // Wait up to a request-scaled timeout using non-blocking pipe polling + bounded reads
            // so a wedged UIPI/Winlogon helper or partial line can never hang the service loop.
            use std::os::windows::io::AsRawHandle;
            let timeout = worker_timeout_for_request(req);
            let deadline = Instant::now() + timeout;
            let pipe_handle = HANDLE(self.stdout_read.as_raw_handle());
            let mut resp_buf = [0u8; MAX_LINE_BYTES];
            let mut total = 0usize;
            loop {
                let mut avail = 0u32;
                let peek_ok = unsafe {
                    PeekNamedPipe(pipe_handle, None, 0, None, Some(&mut avail), None).is_ok()
                };
                if !peek_ok {
                    return Err((
                        is_idempotent_input_request(req),
                        "worker exited".into(),
                    ));
                }
                if avail > 0 {
                    let rem_space = MAX_LINE_BYTES - total;
                    if rem_space == 0 {
                        return Err((false, "worker response exceeded MAX_LINE_BYTES".into()));
                    }
                    let want = (avail as usize).min(rem_space);
                    match self.stdout_read.read(&mut resp_buf[total..total + want]) {
                        Ok(0) => {
                            return Err((
                                is_idempotent_input_request(req),
                                "worker exited".into(),
                            ));
                        }
                        Ok(n) => {
                            let prev = total;
                            total += n;
                            if let Some(pos) = resp_buf[prev..total].iter().position(|&b| b == b'\n')
                            {
                                let line_end = prev + pos;
                                let text = std::str::from_utf8(&resp_buf[..line_end])
                                    .map_err(|e| (false, e.to_string()))?;
                                return serde_json::from_str(text.trim())
                                    .map_err(|e| (false, e.to_string()));
                            }
                        }
                        Err(e) => return Err((false, format!("worker stdout read failed: {e}"))),
                    }
                } else {
                    if Instant::now() >= deadline {
                        return Err((false, "worker stdout read timed out".into()));
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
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

    struct WinlogonCaptureBridge {
        session_id: u32,
        process_handle: HANDLE,
        shm_host: WinlogonShmHost,
    }

    impl WinlogonCaptureBridge {
        fn is_alive(&self, active_sid: u32) -> bool {
            self.session_id == active_sid
                && unsafe { WaitForSingleObject(self.process_handle, 0) } == WAIT_TIMEOUT
        }

        fn ensure_active(
            slot: &mut Option<Self>,
            active_sid: u32,
        ) -> ServiceResponse {
            if active_sid == u32::MAX {
                return ServiceResponse::err("no active console session");
            }
            if query_wts_session_lock_state(active_sid) != Some(true) {
                *slot = None;
                return ServiceResponse::err("session not locked");
            }
            if let Some(ref existing) = slot {
                if existing.is_alive(active_sid) {
                    existing.shm_host.renew_lease(WINLOGON_LEASE_MS);
                    return ServiceResponse::ok();
                }
            }
            *slot = None;
            let shm_host = match WinlogonShmHost::create_or_open() {
                Ok(h) => h,
                Err(e) => return ServiceResponse::err(format!("winlogon shm init failed: {e}")),
            };
            let exe = match std::env::current_exe() {
                Ok(p) => p,
                Err(e) => return ServiceResponse::err(e.to_string()),
            };
            match spawn_system_with_stdio(
                active_sid,
                "winsta0\\Winlogon",
                &exe.to_string_lossy(),
                "--winlogon-capture-worker",
                false,
            ) {
                Ok((proc_handle, stdin_write, _)) => {
                    unsafe {
                        let _ = CloseHandle(stdin_write);
                    }
                    *slot = Some(Self {
                        session_id: active_sid,
                        process_handle: proc_handle,
                        shm_host,
                    });
                    ServiceResponse::ok()
                }
                Err(e) => {
                    shm_host.signal_stop_and_clear();
                    ServiceResponse::err(format!("winlogon capture spawn failed: {e}"))
                }
            }
        }
    }

    impl Drop for WinlogonCaptureBridge {
        fn drop(&mut self) {
            self.shm_host.signal_stop_and_clear();
            unsafe {
                if WaitForSingleObject(self.process_handle, 500) != WAIT_OBJECT_0 {
                    let _ = TerminateProcess(self.process_handle, 0);
                }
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

    const PIPE_DRAIN_TIMEOUT: Duration = Duration::from_millis(300);

    /// Waits briefly after writing a pipe reply for the client to finish reading and close its
    /// handle (normally <0.1ms via `ERROR_BROKEN_PIPE`) without hanging forever on a silent client.
    /// Avoids both the NPFS response-discard race of immediate `DisconnectNamedPipe()` and the
    /// indefinite local DoS hang of blocking `FlushFileBuffers()`.
    fn drain_pipe_before_disconnect(
        pipe: HANDLE,
        stop_event: Option<HANDLE>,
        timeout: Duration,
    ) {
        let Ok(ev) = (unsafe { CreateEventW(None, true, false, PCWSTR::null()) }) else {
            return;
        };
        let _ev_guard = HandleGuard(ev);
        let mut dummy = [0u8; 1];
        let mut n_now = 0u32;
        let mut ov = OVERLAPPED {
            hEvent: ev,
            ..Default::default()
        };
        let res = unsafe { ReadFile(pipe, Some(&mut dummy), Some(&mut n_now), Some(&mut ov)) };
        if let Err(e) = res {
            if e.code() == ERROR_IO_PENDING.to_hresult() {
                let wait_ms = (timeout.as_millis() as u32).max(1);
                let signaled = unsafe {
                    if let Some(stop_ev) = stop_event {
                        let handles = [ev, stop_ev];
                        WaitForMultipleObjects(&handles, false, wait_ms) == WAIT_OBJECT_0
                    } else {
                        WaitForSingleObject(ev, wait_ms) == WAIT_OBJECT_0
                    }
                };
                if !signaled {
                    unsafe {
                        let _ = CancelIoEx(pipe, Some(&ov));
                    }
                }
                let mut completed = 0u32;
                unsafe {
                    let _ = GetOverlappedResult(pipe, &ov, &mut completed, true);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn drain_pipe_before_disconnect_for_test(pipe: HANDLE, timeout: Duration) {
        drain_pipe_before_disconnect(pipe, None, timeout);
    }

    fn run_service_pipe_loop(stop_event: Option<HANDLE>, mut on_pipe_ready: impl FnMut()) {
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
        let mut winlogon_input_worker: Option<UipiWorkerBridge> = None;
        let mut winlogon_capture: Option<WinlogonCaptureBridge> = None;
        let mut pipe_handle: Option<HANDLE> = None;
        let mut first_instance = true;
        let mut reported_running = false;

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
                        PIPE_TYPE_BYTE
                            | PIPE_READMODE_BYTE
                            | PIPE_WAIT
                            | PIPE_REJECT_REMOTE_CLIENTS,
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
                if !reported_running {
                    reported_running = true;
                    on_pipe_ready();
                }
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
                        // Broken pipe handle: close and recreate with FIRST_PIPE_INSTANCE so no
                        // squatter can capture the pipe name across handle recreation.
                        SVC_ACTIVE_PIPE.store(0, Ordering::Release);
                        let _ = CloseHandle(pipe);
                        pipe_handle = None;
                        first_instance = true;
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

            // Verify caller belongs to the active console session and an allowed Relay binary.
            let active_sid = unsafe { WTSGetActiveConsoleSessionId() };
            // Immediately tear down Winlogon workers as soon as WTS confirms the session unlocked.
            if active_sid != u32::MAX && query_wts_session_lock_state(active_sid) == Some(false) {
                winlogon_input_worker = None;
                winlogon_capture = None;
            }
            let caller_ok = verify_pipe_caller_session_and_image(pipe, active_sid);

            let resp = if !caller_ok {
                ServiceResponse::err("unauthorized caller")
            } else {
                let mut req_buf = StackZeroizeBuf([0u8; MAX_LINE_BYTES]);
                match pipe_read_bounded_line(pipe, &mut req_buf.0, stop_event, PIPE_READ_DEADLINE)
                {
                    Ok(line_len) => match parse_bounded_pipe_request(&req_buf.0[..line_len]) {
                        Ok(ServiceRequest::Ping) => ServiceResponse::ok(),
                        Ok(ServiceRequest::UnlockStatus) => query_unlock_job_status(),
                        Ok(ServiceRequest::Unlock { credential }) => {
                            let cred = Zeroizing::new(credential);
                            spawn_service_unlock(active_sid, cred, &mut last_unlock_at)
                        }
                        Ok(ServiceRequest::StartWinlogonCapture) => {
                            WinlogonCaptureBridge::ensure_active(&mut winlogon_capture, active_sid)
                        }
                        Ok(ServiceRequest::StopWinlogonCapture) => {
                            winlogon_capture = None;
                            if active_sid != u32::MAX
                                && query_wts_session_lock_state(active_sid) == Some(false)
                            {
                                winlogon_input_worker = None;
                            }
                            ServiceResponse::ok()
                        }
                        Ok(input_req) => handle_service_uipi_input(
                            active_sid,
                            &input_req,
                            &mut uipi_worker,
                            &mut winlogon_input_worker,
                        ),
                        Err(msg) => ServiceResponse::err(msg),
                    },
                    Err(msg) => ServiceResponse::err(msg),
                }
            };

            let _ = write_json_line_pipe(pipe, &resp);
            drain_pipe_before_disconnect(pipe, stop_event, PIPE_DRAIN_TIMEOUT);
            unsafe {
                if DisconnectNamedPipe(pipe).is_err() {
                    SVC_ACTIVE_PIPE.store(0, Ordering::Release);
                    let _ = CloseHandle(pipe);
                    pipe_handle = None;
                    first_instance = true;
                }
            }
        }

        drop(winlogon_capture);
        drop(winlogon_input_worker);
        drop(uipi_worker);
        SVC_ACTIVE_PIPE.store(0, Ordering::Release);
        if let Some(h) = pipe_handle.take() {
            unsafe {
                let _ = DisconnectNamedPipe(h);
                let _ = CloseHandle(h);
            }
        }
    }

    fn verify_pipe_caller_session_and_image(pipe: HANDLE, active_sid: u32) -> bool {
        if active_sid == u32::MAX {
            return false;
        }
        unsafe {
            let mut pid: u32 = 0;
            if GetNamedPipeClientProcessId(pipe, &mut pid).is_err() || pid == 0 {
                return false;
            }
            let mut client_sid: u32 = u32::MAX;
            if ProcessIdToSessionId(pid, &mut client_sid).is_err() || client_sid != active_sid {
                return false;
            }
            // Also verify caller image path is an allowed Relay binary (preserving compatibility
            // with user-mode `%LOCALAPPDATA%\RelayDesktop\relay-host-app.exe` installs).
            // NOTE: Full cryptographic/same-user protection against malicious local processes
            // requires reinstalling the updated service binary and keeping app updates aligned.
            let Ok(proc_h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return false;
            };
            let _proc_guard = HandleGuard(proc_h);
            let mut buf = [0u16; 520];
            let mut len = buf.len() as u32;
            if QueryFullProcessImageNameW(
                proc_h,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_err()
            {
                return false;
            }
            let path = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
            let svc_bin = service_binary_path();
            is_allowed_pipe_caller_path(&path, svc_bin.parent())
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
        // ONLY short-circuit Succeeded when WTS explicitly reports WTS_SESSIONSTATE_UNLOCK.
        // Never treat UNKNOWN/error (`None`) as unlocked in Session 0.
        if query_wts_session_lock_state(active_sid) == Some(false) {
            set_unlock_job_status(UnlockJobStatus::Succeeded);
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
        let now = Instant::now();
        *last_unlock_at = Some(now);
        set_unlock_job_status(UnlockJobStatus::InFlight { started: now });

        let spawned = std::thread::Builder::new()
            .name("relay-svc-unlock".into())
            .spawn(move || {
                let mut guard = UnlockInFlightGuard { completed: false };
                match run_unlock_job(active_sid, credential) {
                    Ok(()) => set_unlock_job_status(UnlockJobStatus::Succeeded),
                    Err(reason) => set_unlock_job_status(UnlockJobStatus::Failed(reason)),
                }
                guard.completed = true;
            });
        match spawned {
            Ok(_) => ServiceResponse::ok(),
            Err(e) => {
                let reason = format!("启动解锁线程失败: {e}");
                set_unlock_job_status(UnlockJobStatus::Failed(reason.clone()));
                UNLOCK_IN_FLIGHT.store(false, Ordering::Release);
                ServiceResponse::err(reason)
            }
        }
    }

    fn run_unlock_job(active_sid: u32, credential: Zeroizing<String>) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| format!("cannot locate exe: {e}"))?;
        let (proc, stdin_write, stdout_opt) = spawn_system_with_stdio(
            active_sid,
            "winsta0\\Winlogon",
            &exe.to_string_lossy(),
            "--unlock-winlogon-worker",
            true,
        )
        .map_err(|e| format!("启动锁屏解锁进程失败: {e}"))?;
        let stdout_read = stdout_opt.ok_or_else(|| {
            unsafe {
                let _ = CloseHandle(stdin_write);
                let _ = TerminateProcess(proc, 1);
                let _ = CloseHandle(proc);
            }
            "missing unlock worker stdout handle".to_string()
        })?;
        let _proc_guard = HandleGuard(proc);

        // Drain bounded stdout (up to 2 KB) concurrently so the worker can never block on pipe write.
        let stdout_raw = stdout_read.0 as isize;
        let reader_thread = std::thread::Builder::new()
            .name("relay-unlock-diag-read".into())
            .spawn(move || -> Vec<u8> {
                let mut f = unsafe { File::from_raw_handle(stdout_raw as *mut _) };
                let mut out = Vec::with_capacity(512);
                let mut chunk = [0u8; 256];
                while out.len() < MAX_LINE_BYTES {
                    let rem = MAX_LINE_BYTES - out.len();
                    let read_len = chunk.len().min(rem);
                    match f.read(&mut chunk[..read_len]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => out.extend_from_slice(&chunk[..n]),
                    }
                }
                out
            })
            .ok();
        if reader_thread.is_none() {
            unsafe {
                let _ = CloseHandle(stdout_read);
            }
        }

        {
            let mut stdin_file = unsafe { File::from_raw_handle(stdin_write.0) };
            let mut payload = Zeroizing::new(Vec::with_capacity(credential.len() + 2));
            payload.extend_from_slice(credential.as_bytes());
            payload.push(b'\n');
            let _ = stdin_file.write_all(&payload);
            let _ = stdin_file.flush();
        }

        let wait_res = unsafe { WaitForSingleObject(proc, UNLOCK_WORKER_WAIT_MS) };
        let timed_out = wait_res != WAIT_OBJECT_0;
        if timed_out {
            unsafe {
                let _ = TerminateProcess(proc, 1);
            }
        }
        let raw_stdout = reader_thread
            .and_then(|t| t.join().ok())
            .unwrap_or_default();
        let parsed_diag: Option<UnlockDiag> = std::str::from_utf8(&raw_stdout)
            .ok()
            .and_then(|s| s.lines().find(|l| !l.trim().is_empty()))
            .and_then(|line| serde_json::from_str::<UnlockDiag>(line.trim()).ok());

        let ts_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let diag_json = parsed_diag
            .as_ref()
            .map(UnlockDiag::to_bounded_json_line)
            .unwrap_or_else(|| {
                if timed_out {
                    "{\"reason\":\"worker_timeout\"}".into()
                } else {
                    "{\"reason\":\"no_diag\"}".into()
                }
            });
        let log_line = format!("{{\"ts_unix\":{ts_unix},\"diag\":{diag_json}}}");
        append_diag_log_capped(&unlock_diag_log_path(), &log_line, UNLOCK_DIAG_MAX_BYTES);

        if query_wts_session_lock_state(active_sid) == Some(false) {
            return Ok(());
        }
        if timed_out {
            return Err("解锁超时，请核对 Windows 密码或 PIN 后重试".into());
        }

        let mut exit_code: u32 = 1;
        let got_exit = unsafe { GetExitCodeProcess(proc, &mut exit_code).is_ok() };
        if got_exit && exit_code == 0 {
            // Worker exited cleanly (e.g. session transitioning out of Winlogon);
            // give WTS a short settle window before concluding failure.
            let settle_deadline = Instant::now() + Duration::from_millis(300);
            while Instant::now() < settle_deadline {
                if query_wts_session_lock_state(active_sid) == Some(false) {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        if let Some(diag) = parsed_diag {
            Err(unlock_diag_user_message(&diag.reason, &diag.uia_blocker))
        } else {
            Err("密码或 PIN 校验未通过，请核对后重试".into())
        }
    }

    fn handle_service_uipi_input(
        active_sid: u32,
        req: &ServiceRequest,
        uipi_worker_slot: &mut Option<UipiWorkerBridge>,
        winlogon_worker_slot: &mut Option<UipiWorkerBridge>,
    ) -> ServiceResponse {
        if active_sid == u32::MAX {
            return ServiceResponse::err("no active console session");
        }
        let is_locked = query_wts_session_lock_state(active_sid) == Some(true);
        let (worker_slot, desktop, arg) = if is_locked {
            (winlogon_worker_slot, "winsta0\\Winlogon", "--winlogon-input-worker")
        } else {
            // Ensure the Winlogon input worker never lingers after unlock.
            *winlogon_worker_slot = None;
            (uipi_worker_slot, "winsta0\\Default", "--uipi-input-worker")
        };
        let needs_spawn = match worker_slot {
            Some(w) => w.session_id != active_sid,
            None => true,
        };
        if needs_spawn {
            *worker_slot = UipiWorkerBridge::spawn_on_desktop(active_sid, desktop, arg).ok();
        }
        if let Some(ref mut w) = worker_slot {
            match w.send(req) {
                Ok(r) => return r,
                Err((false, msg)) => {
                    // Never retry non-idempotent input commands (prevents double-typing UnicodeText).
                    *worker_slot = None;
                    return ServiceResponse::err(msg);
                }
                Err((true, _)) => {}
            }
        }
        // Retry once after respawning only when the command was safe to retry.
        *worker_slot = UipiWorkerBridge::spawn_on_desktop(active_sid, desktop, arg).ok();
        match worker_slot {
            Some(ref mut w) => w.send(req).unwrap_or_else(|(_, msg)| ServiceResponse::err(msg)),
            None => ServiceResponse::err("failed to start input worker"),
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

    /// Serializes child pipe creation, `CreateProcessAsUserW` (with `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`
    /// restricting inherited handles strictly to the child's stdio pipes), and parent-end handle
    /// closure under `SPAWN_PIPE_MUTEX` so concurrent spawns can never leak credential pipes across
    /// threads or deadlock `reader_thread.join()`.
    fn spawn_system_with_stdio(
        session_id: u32,
        desktop_name: &str,
        exe_path: &str,
        arg: &str,
        with_stdout: bool,
    ) -> Result<(HANDLE, HANDLE, Option<HANDLE>), String> {
        let _spawn_guard = spawn_pipe_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (stdin_read, stdin_write) = create_inheritable_pipe(true)?;
        let stdin_read_guard = HandleGuard(stdin_read);
        let stdin_write_guard = HandleGuard(stdin_write);

        let (stdout_read_guard, stdout_write_guard) = if with_stdout {
            let (sr, sw) = create_inheritable_pipe(false)?;
            (Some(HandleGuard(sr)), Some(HandleGuard(sw)))
        } else {
            (None, None)
        };

        let proc_handle = spawn_system_in_session(
            session_id,
            desktop_name,
            exe_path,
            arg,
            stdin_read_guard.0,
            stdout_write_guard.as_ref().map(|g| g.0),
        )?;
        // Child ends (`stdin_read_guard`, `stdout_write_guard`) close here while SPAWN_PIPE_MUTEX
        // is still held, guaranteeing zero leak window to other spawning threads.
        drop(stdin_read_guard);
        drop(stdout_write_guard);
        Ok((
            proc_handle,
            stdin_write_guard.into_raw(),
            stdout_read_guard.map(HandleGuard::into_raw),
        ))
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
            let _self_tok_guard = HandleGuard(self_tok);
            let mut dup_tok = HANDLE::default();
            DuplicateTokenEx(
                self_tok,
                TOKEN_ALL_ACCESS,
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut dup_tok,
            )
            .map_err(|e| format!("DuplicateTokenEx failed: {e}"))?;
            let _dup_tok_guard = HandleGuard(dup_tok);

            SetTokenInformation(
                dup_tok,
                TokenSessionId,
                &session_id as *const u32 as *const _,
                std::mem::size_of::<u32>() as u32,
            )
            .map_err(|e| format!("SetTokenInformation(TokenSessionId) failed: {e}"))?;
            let ui_access: u32 = 1;
            let _ = SetTokenInformation(
                dup_tok,
                TokenUIAccess,
                &ui_access as *const u32 as *const _,
                std::mem::size_of::<u32>() as u32,
            );

            let mut handle_list: Vec<HANDLE> = Vec::with_capacity(2);
            handle_list.push(stdin_handle);
            if let Some(h) = stdout_handle {
                handle_list.push(h);
            }

            let mut attr_size: usize = 0;
            let _ = InitializeProcThreadAttributeList(None, 1, None, &mut attr_size);
            if attr_size == 0 {
                return Err("InitializeProcThreadAttributeList size query failed".into());
            }
            let mut attr_buf = vec![0usize; attr_size.div_ceil(std::mem::size_of::<usize>())];
            let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(attr_buf.as_mut_ptr().cast());
            InitializeProcThreadAttributeList(Some(attr_list), 1, None, &mut attr_size)
                .map_err(|e| format!("InitializeProcThreadAttributeList failed: {e}"))?;
            struct AttrListGuard(LPPROC_THREAD_ATTRIBUTE_LIST);
            impl Drop for AttrListGuard {
                fn drop(&mut self) {
                    unsafe {
                        DeleteProcThreadAttributeList(self.0);
                    }
                }
            }
            let _attr_guard = AttrListGuard(attr_list);

            UpdateProcThreadAttribute(
                attr_list,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                Some(handle_list.as_ptr().cast()),
                handle_list.len() * std::mem::size_of::<HANDLE>(),
                None,
                None,
            )
            .map_err(|e| format!("UpdateProcThreadAttribute failed: {e}"))?;

            let mut desktop_wide = to_wide_null(desktop_name);
            let mut cmd_wide = to_wide_null(&format!("\"{exe_path}\" {arg}"));
            let mut si_ex = STARTUPINFOEXW::default();
            si_ex.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
            si_ex.StartupInfo.lpDesktop = PWSTR(desktop_wide.as_mut_ptr());
            si_ex.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            si_ex.StartupInfo.hStdInput = stdin_handle;
            si_ex.StartupInfo.hStdOutput = stdout_handle.unwrap_or_default();
            si_ex.StartupInfo.hStdError = HANDLE::default();
            si_ex.lpAttributeList = attr_list;

            let mut pi = PROCESS_INFORMATION::default();
            CreateProcessAsUserW(
                Some(dup_tok),
                PCWSTR::null(),
                Some(PWSTR(cmd_wide.as_mut_ptr())),
                None,
                None,
                true,
                CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
                None,
                PCWSTR::null(),
                &si_ex.StartupInfo,
                &mut pi,
            )
            .map_err(|e| format!("CreateProcessAsUserW failed: {e}"))?;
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

    fn foreground_full_image_path() -> Option<String> {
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
            let mut buf = [0u16; 520];
            let mut len = buf.len() as u32;
            QueryFullProcessImageNameW(
                proc,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .ok()?;
            let path = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
            if path.is_empty() {
                None
            } else {
                Some(path)
            }
        }
    }

    fn foreground_exe_lowercase() -> Option<String> {
        let path = foreground_full_image_path()?;
        let base = path.rsplit(['\\', '/']).next()?.trim();
        if base.is_empty() {
            None
        } else {
            Some(base.to_ascii_lowercase())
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

    fn sleep_while_winlogon_locked(duration: Duration, allow_logonui_on_default: bool) -> bool {
        let deadline = Instant::now() + duration;
        loop {
            if !is_credential_target_still_safe(allow_logonui_on_default) {
                return false;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25).min(rem));
        }
    }

    fn foreground_has_gui_focus() -> bool {
        unsafe {
            let fg_hwnd = GetForegroundWindow();
            if fg_hwnd.0.is_null() {
                return false;
            }
            let fg_tid = GetWindowThreadProcessId(fg_hwnd, None);
            if fg_tid == 0 {
                return false;
            }
            let mut info = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            GetGUIThreadInfo(fg_tid, &mut info).is_ok() && !info.hwndFocus.0.is_null()
        }
    }

    fn wait_for_foreground_gui_focus(max_wait: Duration, allow_logonui_on_default: bool) {
        let deadline = Instant::now() + max_wait;
        loop {
            if !is_credential_target_still_safe(allow_logonui_on_default) {
                return;
            }
            if foreground_has_gui_focus() {
                return;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25).min(rem));
        }
    }

    fn rect_is_valid(rc: RECT) -> bool {
        (rc.right - rc.left) > 10 && (rc.bottom - rc.top) > 10
    }

    fn click_normalized_split(
        dx: i32,
        dy: i32,
        extra_flags: MOUSE_EVENT_FLAGS,
        send_ok: &mut u32,
        send_fail: &mut u32,
        last_err: &mut i32,
    ) {
        let mv = [INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | extra_flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }];
        send_checked_batch(&mv, send_ok, send_fail, last_err);
        std::thread::sleep(Duration::from_millis(20));
        let down = [INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_LEFTDOWN,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }];
        send_checked_batch(&down, send_ok, send_fail, last_err);
        std::thread::sleep(Duration::from_millis(35));
        let up = [INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_LEFTUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }];
        send_checked_batch(&up, send_ok, send_fail, last_err);
    }

    fn send_safe_area_curtain_click(send_ok: &mut u32, send_fail: &mut u32, last_err: &mut i32) {
        // Normalized (0.5, 0.25) on the primary monitor (without MOUSEEVENTF_VIRTUALDESK,
        // absolute 0..=65535 maps strictly onto the primary display hosting LockApp/LogonUI),
        // safely above the sign-in card and away from "Forgot PIN" or bottom-right controls.
        click_normalized_split(
            32768,
            16384,
            MOUSE_EVENT_FLAGS(0),
            send_ok,
            send_fail,
            last_err,
        );
    }

    fn click_rect_center(
        rc: RECT,
        send_ok: &mut u32,
        send_fail: &mut u32,
        last_err: &mut i32,
    ) {
        if !rect_is_valid(rc) {
            return;
        }
        let cx = rc.left + (rc.right - rc.left) / 2;
        let cy = rc.top + (rc.bottom - rc.top) / 2;
        let (vx, vy, vw, vh) = unsafe {
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if w > 0 && h > 0 {
                (x, y, w, h)
            } else {
                (
                    0,
                    0,
                    GetSystemMetrics(SM_CXSCREEN).max(1),
                    GetSystemMetrics(SM_CYSCREEN).max(1),
                )
            }
        };
        let (vdx, vdy) = CaptureBounds::pixel_to_virtual_desktop_abs(cx, cy, vx, vy, vw, vh);
        click_normalized_split(
            vdx,
            vdy,
            MOUSEEVENTF_VIRTUALDESK,
            send_ok,
            send_fail,
            last_err,
        );
    }

    struct LogonUiInspection {
        password_box: Option<(IUIAutomationElement, bool, RECT)>,
        ok_button_rect: Option<RECT>,
        signin_button_rect: Option<RECT>,
        blocker: Option<&'static str>,
    }

    fn inspect_logonui_uia(automation: &IUIAutomation) -> Result<LogonUiInspection, ()> {
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            let root = automation.GetRootElement().map_err(|_| ())?;
            let mut out = LogonUiInspection {
                password_box: None,
                ok_button_rect: None,
                signin_button_rect: None,
                blocker: None,
            };

            // 1. Look for enabled Edit control with IsPassword == true.
            if let Ok(cond_edit) = automation.CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &VARIANT::from(UIA_EditControlTypeId.0),
            ) {
                if let Ok(elems) = root.FindAll(TreeScope_Descendants, &cond_edit) {
                    let count = elems.Length().unwrap_or(0).clamp(0, 64);
                    for i in 0..count {
                        let Ok(el) = elems.GetElement(i) else { continue };
                        let enabled = el.CurrentIsEnabled().unwrap_or(false.into()).as_bool();
                        let is_pwd = el.CurrentIsPassword().unwrap_or(false.into()).as_bool();
                        if enabled && is_pwd {
                            let has_focus = el
                                .CurrentHasKeyboardFocus()
                                .unwrap_or(false.into())
                                .as_bool();
                            let rc = el.CurrentBoundingRectangle().unwrap_or_default();
                            out.password_box = Some((el, has_focus, rc));
                            break;
                        }
                    }
                }
            }

            // 2. Look for actionable OK / Sign in buttons.
            if let Ok(cond_btn) = automation.CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &VARIANT::from(UIA_ButtonControlTypeId.0),
            ) {
                if let Ok(btns) = root.FindAll(TreeScope_Descendants, &cond_btn) {
                    let count = btns.Length().unwrap_or(0).clamp(0, 64);
                    for i in 0..count {
                        let Ok(el) = btns.GetElement(i) else { continue };
                        if !el.CurrentIsEnabled().unwrap_or(false.into()).as_bool() {
                            continue;
                        }
                        let name = el
                            .CurrentName()
                            .map(|b| b.to_string())
                            .unwrap_or_default();
                        let trimmed = name.trim();
                        let lower = trimmed.to_ascii_lowercase();
                        let rc = el.CurrentBoundingRectangle().unwrap_or_default();
                        if !rect_is_valid(rc) {
                            continue;
                        }
                        if out.ok_button_rect.is_none()
                            && (lower == "ok" || trimmed == "确定")
                        {
                            out.ok_button_rect = Some(rc);
                        } else if out.signin_button_rect.is_none()
                            && (lower == "sign in" || trimmed == "登录")
                        {
                            out.signin_button_rect = Some(rc);
                        }
                    }
                }
            }

            // 3. Detect explicit challenge / biometric / lockout blockers (Zero-PII codes only).
            if let Ok(cond_txt) = automation.CreatePropertyCondition(
                UIA_ControlTypePropertyId,
                &VARIANT::from(UIA_TextControlTypeId.0),
            ) {
                if let Ok(texts) = root.FindAll(TreeScope_Descendants, &cond_txt) {
                    let count = texts.Length().unwrap_or(0).clamp(0, 96);
                    for i in 0..count {
                        let Ok(el) = texts.GetElement(i) else { continue };
                        let raw = el
                            .CurrentName()
                            .map(|b| b.to_string())
                            .unwrap_or_default();
                        if let Some(code) = classify_uia_blocker_text(&raw) {
                            // `challenge_a1b2c3` always wins because typing a PIN into it escalates lockout.
                            if code == "challenge_a1b2c3" || out.blocker.is_none() {
                                out.blocker = Some(code);
                                if code == "challenge_a1b2c3" {
                                    break;
                                }
                            }
                        }
                    }
                }
            }

            Ok(out)
        }));
        match res {
            Ok(inner) => inner,
            Err(_) => Err(()),
        }
    }

    fn emit_unlock_diag(diag: &UnlockDiag) {
        let line = diag.to_bounded_json_line();
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{line}");
        let _ = stdout.flush();
    }

    pub fn run_unlock_winlogon_worker() -> Result<(), String> {
        let started = Instant::now();
        let mut diag = UnlockDiag::default();

        const MAX_CRED_STDIN_BUF: usize = core_proto::MAX_UNLOCK_CREDENTIAL_LEN + 32;
        let mut cred_buf = StackZeroizeBuf([0u8; MAX_CRED_STDIN_BUF]);
        let mut len = 0usize;
        {
            let mut stdin = std::io::stdin().lock();
            while len < MAX_CRED_STDIN_BUF {
                match stdin.read(&mut cred_buf.0[len..]) {
                    Ok(0) => break,
                    Ok(n) => len += n,
                    Err(e) => {
                        diag.reason = "stdin_read_err".into();
                        diag.elapsed_ms = started.elapsed().as_millis() as u64;
                        emit_unlock_diag(&diag);
                        return Err(format!("stdin read failed: {e}"));
                    }
                }
            }
        }
        while len > 0 && matches!(cred_buf.0[len - 1], b'\r' | b'\n') {
            len -= 1;
        }
        if len == 0 {
            diag.reason = "empty_credential".into();
            diag.elapsed_ms = started.elapsed().as_millis() as u64;
            emit_unlock_diag(&diag);
            return Ok(());
        }
        if len > core_proto::MAX_UNLOCK_CREDENTIAL_LEN {
            diag.reason = "credential_too_long".into();
            diag.elapsed_ms = started.elapsed().as_millis() as u64;
            emit_unlock_diag(&diag);
            return Err("unlock credential exceeds maximum length".into());
        }
        let credential = match std::str::from_utf8(&cred_buf.0[..len]) {
            Ok(s) => s,
            Err(_) => {
                diag.reason = "invalid_utf8".into();
                diag.elapsed_ms = started.elapsed().as_millis() as u64;
                emit_unlock_diag(&diag);
                return Err("invalid UTF-8 credential".into());
            }
        };

        // Wake display / Screen-saver desktop BEFORE Phase 1 / Phase 2 desktop attachment.
        unsafe {
            let _ = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        }
        send_rel_nudge();

        diag.initial_desktop = query_active_input_desktop_name().unwrap_or_default();
        let mut send_ok = 0u32;
        let mut send_fail = 0u32;
        let mut last_err = 0i32;

        // Phase 1 (Windows 10/11 LockApp.exe curtain dismissal):
        // On Windows 11, `LockApp.exe` runs on `winsta0\Default` while `WTS_SESSIONSTATE_LOCK` is
        // active; Windows switches `OpenInputDesktop()` to `Winlogon` (`LogonUI.exe`) only AFTER
        // the curtain is dismissed. Run Phase 1 on a fresh disposable helper thread so the main
        // thread stays clean for `SetThreadDesktop(Winlogon)` (avoids ERROR_BUSY 170), and NEVER
        // pass or touch the credential string during Phase 1!
        if is_explicitly_wts_locked()
            && !is_winlogon_desktop_name(&diag.initial_desktop)
            && is_lock_curtain_desktop_name(&diag.initial_desktop)
        {
            let p1 = std::thread::Builder::new()
                .name("relay-curtain-dismiss".into())
                .spawn(|| -> (String, u8, u32, u32, i32) {
                    let mut p1_fg = String::new();
                    let mut p1_steps = 0u8;
                    let mut p1_ok = 0u32;
                    let mut p1_fail = 0u32;
                    let mut p1_err = 0i32;
                    if attach_locked_input_desktop_for_worker().is_err() {
                        return (p1_fg, p1_steps, p1_ok, p1_fail, p1_err);
                    }
                    p1_fg = foreground_exe_lowercase().unwrap_or_default();

                    let poll_ready = |wait_ms: u64| -> bool {
                        let deadline = Instant::now() + Duration::from_millis(wait_ms);
                        loop {
                            if !is_explicitly_wts_locked()
                                || check_input_desktop_winlogon_once()
                                || foreground_full_image_path()
                                    .as_deref()
                                    .is_some_and(is_system32_logonui_path)
                            {
                                return true;
                            }
                            let rem = deadline.saturating_duration_since(Instant::now());
                            if rem.is_zero() {
                                return false;
                            }
                            std::thread::sleep(Duration::from_millis(50).min(rem));
                        }
                    };

                    if is_explicitly_wts_locked()
                        && !check_input_desktop_winlogon_once()
                        && !foreground_full_image_path()
                            .as_deref()
                            .is_some_and(is_system32_logonui_path)
                    {
                        // Step 1: wake display + relative nudge + safe-area curtain click.
                        unsafe {
                            let _ = SetThreadExecutionState(
                                ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED,
                            );
                        }
                        p1_steps = p1_steps.saturating_add(1);
                        send_rel_nudge();
                        send_safe_area_curtain_click(&mut p1_ok, &mut p1_fail, &mut p1_err);
                        if !poll_ready(750) {
                            // Step 2: Space scancode + relative nudge if curtain still active.
                            p1_steps = p1_steps.saturating_add(1);
                            let hkl = foreground_hkl();
                            tap_vk_scancode(
                                VK_SPACE.0,
                                hkl,
                                &mut p1_ok,
                                &mut p1_fail,
                                &mut p1_err,
                            );
                            send_rel_nudge();
                            if !poll_ready(950) {
                                // Step 3: final safe-area click and wait up to 1100ms for switch.
                                p1_steps = p1_steps.saturating_add(1);
                                send_safe_area_curtain_click(&mut p1_ok, &mut p1_fail, &mut p1_err);
                                let _ = poll_ready(1100);
                            }
                        }
                    }
                    (p1_fg, p1_steps, p1_ok, p1_fail, p1_err)
                })
                .ok()
                .and_then(|h| h.join().ok());
            if let Some((p1_fg, p1_steps, p1_ok, p1_fail, p1_err)) = p1 {
                diag.phase1_fg = p1_fg;
                diag.phase1_steps = p1_steps;
                send_ok = send_ok.saturating_add(p1_ok);
                send_fail = send_fail.saturating_add(p1_fail);
                if p1_err != 0 {
                    last_err = p1_err;
                }
            }
        }

        if !is_session_locked(None) {
            diag.reason = "unlocked".into();
            diag.send_ok = send_ok;
            diag.send_fail = send_fail;
            diag.last_err = last_err;
            diag.elapsed_ms = started.elapsed().as_millis() as u64;
            emit_unlock_diag(&diag);
            return Ok(());
        }

        // Phase 2 (Strict Credential Entry Gate):
        // Prefer attaching strictly to `winsta0\Winlogon`. Only fall back to `Default` if WTS
        // explicitly reports LOCKED AND the foreground image path is strictly System32 `LogonUI.exe`.
        let (desk_res, desk_name, set_desk_err) = attach_winlogon_desktop_diag(true);
        diag.desktop = desk_name;
        diag.set_desk_err = set_desk_err;
        let mut allow_system32_logonui_on_default = false;
        if let Err(err_tag) = desk_res {
            if err_tag == "session_unlocked" {
                diag.reason = "unlocked".into();
                diag.send_ok = send_ok;
                diag.send_fail = send_fail;
                diag.last_err = last_err;
                diag.elapsed_ms = started.elapsed().as_millis() as u64;
                emit_unlock_diag(&diag);
                return Ok(());
            }
            if set_desk_err == 0
                && is_explicitly_wts_locked()
                && is_lock_curtain_desktop_name(&diag.desktop)
                && attach_locked_input_desktop_for_worker().is_ok()
            {
                let fg_path = foreground_full_image_path();
                diag.fg_before = foreground_exe_lowercase().unwrap_or_default();
                if fg_path.as_deref().is_some_and(is_system32_logonui_path) {
                    allow_system32_logonui_on_default = true;
                } else {
                    diag.reason = if diag.phase1_steps > 0 {
                        "curtain_not_dismissed".into()
                    } else {
                        "desktop_mismatch".into()
                    };
                    diag.send_ok = send_ok;
                    diag.send_fail = send_fail;
                    diag.last_err = last_err;
                    diag.elapsed_ms = started.elapsed().as_millis() as u64;
                    emit_unlock_diag(&diag);
                    return Err(unlock_diag_user_message(&diag.reason, &diag.uia_blocker));
                }
            } else {
                diag.reason = if set_desk_err != 0 {
                    "attach_failed".into()
                } else if diag.phase1_steps > 0 {
                    "curtain_not_dismissed".into()
                } else {
                    "desktop_mismatch".into()
                };
                diag.send_ok = send_ok;
                diag.send_fail = send_fail;
                diag.last_err = last_err;
                diag.elapsed_ms = started.elapsed().as_millis() as u64;
                emit_unlock_diag(&diag);
                return Err(unlock_diag_user_message(&diag.reason, &diag.uia_blocker));
            }
        }

        if diag.fg_before.is_empty() {
            diag.fg_before = foreground_exe_lowercase().unwrap_or_default();
        }

        // Initialize COM MTA + UIAutomation inside the attached worker thread.
        let _com_guard = ComGuard::init_mta();
        let automation: Option<IUIAutomation> = unsafe {
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()
        };

        let mut target_pwd: Option<(IUIAutomationElement, bool, RECT)> = None;
        let mut curtain_ok_fallback = false;

        if let Some(ref auto) = automation {
            if let Ok(ins) = inspect_logonui_uia(auto) {
                diag.uia_ok = true;
                if let Some(code) = ins.blocker {
                    diag.uia_blocker = code.to_owned();
                }
                if ins.blocker == Some("challenge_a1b2c3") {
                    diag.reason = "challenge_a1b2c3".into();
                    diag.elapsed_ms = started.elapsed().as_millis() as u64;
                    emit_unlock_diag(&diag);
                    return Err(unlock_diag_user_message(&diag.reason, &diag.uia_blocker));
                }
                if let Some(ok_rc) = ins.ok_button_rect {
                    diag.uia_clicked_ok = true;
                    click_rect_center(ok_rc, &mut send_ok, &mut send_fail, &mut last_err);
                    std::thread::sleep(LOGONUI_UIA_POST_CLICK_WAIT);
                } else if ins.password_box.is_some() {
                    target_pwd = ins.password_box;
                } else if let Some(si_rc) = ins.signin_button_rect {
                    diag.uia_clicked_signin = true;
                    click_rect_center(si_rc, &mut send_ok, &mut send_fail, &mut last_err);
                    std::thread::sleep(LOGONUI_UIA_POST_CLICK_WAIT);
                }
            }
        }

        // Re-check after optional OK / Sign-in click.
        if target_pwd.is_none() {
            if let Some(ref auto) = automation {
                if let Ok(ins) = inspect_logonui_uia(auto) {
                    diag.uia_ok = true;
                    if let Some(code) = ins.blocker {
                        diag.uia_blocker = code.to_owned();
                    }
                    if ins.blocker == Some("challenge_a1b2c3") {
                        diag.reason = "challenge_a1b2c3".into();
                        diag.send_ok = send_ok;
                        diag.send_fail = send_fail;
                        diag.last_err = last_err;
                        diag.elapsed_ms = started.elapsed().as_millis() as u64;
                        emit_unlock_diag(&diag);
                        return Err(unlock_diag_user_message(&diag.reason, &diag.uia_blocker));
                    }
                    if ins.password_box.is_some() {
                        target_pwd = ins.password_box;
                    }
                }
            }
        }

        // Curtain dismissal: skipped completely when UIA already found the PasswordBox!
        if target_pwd.is_none() {
            let dismiss_started = Instant::now();
            let mut step2_sent = false;
            let mut step3_sent = false;
            let mut initial_click_sent = false;

            while dismiss_started.elapsed() < LOGONUI_CURTAIN_TIMEOUT {
                if !is_session_locked(None) {
                    diag.reason = "unlocked".into();
                    diag.send_ok = send_ok;
                    diag.send_fail = send_fail;
                    diag.last_err = last_err;
                    diag.elapsed_ms = started.elapsed().as_millis() as u64;
                    emit_unlock_diag(&diag);
                    return Ok(());
                }
                if !is_credential_target_still_safe(allow_system32_logonui_on_default) {
                    diag.reason = "desktop_lost".into();
                    diag.send_ok = send_ok;
                    diag.send_fail = send_fail;
                    diag.last_err = last_err;
                    diag.elapsed_ms = started.elapsed().as_millis() as u64;
                    emit_unlock_diag(&diag);
                    return Err(unlock_diag_user_message("desktop_mismatch", &diag.uia_blocker));
                }

                let elapsed = dismiss_started.elapsed();
                if !initial_click_sent {
                    initial_click_sent = true;
                    diag.curtain_steps = diag.curtain_steps.saturating_add(1);
                    send_safe_area_curtain_click(&mut send_ok, &mut send_fail, &mut last_err);
                } else if !step2_sent && elapsed >= LOGONUI_CURTAIN_SECOND_DISMISS_AFTER {
                    if classify_winlogon_foreground(foreground_exe_lowercase().as_deref())
                        != WinlogonForeground::LogonUi
                    {
                        step2_sent = true;
                        diag.curtain_steps = diag.curtain_steps.saturating_add(1);
                        let hkl = foreground_hkl();
                        tap_vk_scancode(VK_SPACE.0, hkl, &mut send_ok, &mut send_fail, &mut last_err);
                        send_rel_nudge();
                    } else {
                        step2_sent = true;
                    }
                } else if !step3_sent && elapsed >= LOGONUI_CURTAIN_THIRD_DISMISS_AFTER {
                    step3_sent = true;
                    diag.curtain_steps = diag.curtain_steps.saturating_add(1);
                    send_safe_area_curtain_click(&mut send_ok, &mut send_fail, &mut last_err);
                }

                std::thread::sleep(Duration::from_millis(80));

                if let Some(ref auto) = automation {
                    if let Ok(ins) = inspect_logonui_uia(auto) {
                        diag.uia_ok = true;
                        if let Some(code) = ins.blocker {
                            diag.uia_blocker = code.to_owned();
                        }
                        if ins.blocker == Some("challenge_a1b2c3") {
                            break;
                        }
                        if ins.password_box.is_some() {
                            target_pwd = ins.password_box;
                            break;
                        }
                        if !diag.uia_clicked_ok {
                            if let Some(ok_rc) = ins.ok_button_rect {
                                diag.uia_clicked_ok = true;
                                click_rect_center(ok_rc, &mut send_ok, &mut send_fail, &mut last_err);
                                std::thread::sleep(LOGONUI_UIA_POST_CLICK_WAIT);
                                continue;
                            }
                        }
                        if !diag.uia_clicked_signin {
                            if let Some(si_rc) = ins.signin_button_rect {
                                diag.uia_clicked_signin = true;
                                click_rect_center(si_rc, &mut send_ok, &mut send_fail, &mut last_err);
                                std::thread::sleep(LOGONUI_UIA_POST_CLICK_WAIT);
                                continue;
                            }
                        }
                    }
                } else if classify_winlogon_foreground(foreground_exe_lowercase().as_deref())
                    == WinlogonForeground::LogonUi
                {
                    if sleep_while_winlogon_locked(
                        logonui_focus_settle_delay(false),
                        allow_system32_logonui_on_default,
                    ) {
                        wait_for_foreground_gui_focus(
                            LOGONUI_GUI_FOCUS_EXTRA_WAIT,
                            allow_system32_logonui_on_default,
                        );
                    }
                    curtain_ok_fallback = true;
                    break;
                }
            }
        }

        diag.fg_after = foreground_exe_lowercase().unwrap_or_default();
        diag.uia_pwd_box = target_pwd.is_some();

        // Refuse to blindly type credentials if UIA reported a challenge/blocker or confirmed no box.
        if diag.uia_blocker == "challenge_a1b2c3" {
            diag.reason = "challenge_a1b2c3".into();
            diag.send_ok = send_ok;
            diag.send_fail = send_fail;
            diag.last_err = last_err;
            diag.elapsed_ms = started.elapsed().as_millis() as u64;
            emit_unlock_diag(&diag);
            return Err(unlock_diag_user_message(&diag.reason, &diag.uia_blocker));
        }
        if target_pwd.is_none() && !curtain_ok_fallback {
            let fg_is_logonui = classify_winlogon_foreground(Some(&diag.fg_after))
                == WinlogonForeground::LogonUi;
            if diag.uia_ok || !fg_is_logonui {
                diag.reason = if !diag.uia_blocker.is_empty() {
                    diag.uia_blocker.clone()
                } else {
                    "no_password_box".into()
                };
                diag.send_ok = send_ok;
                diag.send_fail = send_fail;
                diag.last_err = last_err;
                diag.elapsed_ms = started.elapsed().as_millis() as u64;
                emit_unlock_diag(&diag);
                return Err(unlock_diag_user_message(&diag.reason, &diag.uia_blocker));
            }
        }

        // Exact focus on PasswordBox (UIA SetFocus + split center click in virtual desktop coords).
        if let Some((elem, has_focus, rc)) = target_pwd {
            unsafe {
                let _ = elem.SetFocus();
            }
            let now_focused = has_focus
                || unsafe { elem.CurrentHasKeyboardFocus().unwrap_or(false.into()).as_bool() };
            if (!now_focused || rect_is_valid(rc)) && rect_is_valid(rc) {
                click_rect_center(rc, &mut send_ok, &mut send_fail, &mut last_err);
            }
            if !sleep_while_winlogon_locked(LOGONUI_PWD_FOCUS_WAIT, allow_system32_logonui_on_default)
            {
                diag.reason = "unlocked".into();
                diag.send_ok = send_ok;
                diag.send_fail = send_fail;
                diag.last_err = last_err;
                diag.elapsed_ms = started.elapsed().as_millis() as u64;
                emit_unlock_diag(&diag);
                return Ok(());
            }
        }

        if !is_credential_target_still_safe(allow_system32_logonui_on_default) {
            diag.reason = if !is_session_locked(None) {
                "unlocked".into()
            } else {
                "desktop_lost".into()
            };
            diag.send_ok = send_ok;
            diag.send_fail = send_fail;
            diag.last_err = last_err;
            diag.elapsed_ms = started.elapsed().as_millis() as u64;
            emit_unlock_diag(&diag);
            return Ok(());
        }

        // Single clean credential injection attempt (NO blind 2nd attempt that accelerates lockout!).
        let fg_hkl = foreground_hkl();
        send_ctrl_a_scancode(fg_hkl, &mut send_ok, &mut send_fail, &mut last_err);
        std::thread::sleep(Duration::from_millis(30));
        if !is_credential_target_still_safe(allow_system32_logonui_on_default) {
            diag.reason = "unlocked".into();
            diag.send_ok = send_ok;
            diag.send_fail = send_fail;
            diag.last_err = last_err;
            diag.elapsed_ms = started.elapsed().as_millis() as u64;
            emit_unlock_diag(&diag);
            return Ok(());
        }
        tap_vk_scancode(VK_BACK.0, fg_hkl, &mut send_ok, &mut send_fail, &mut last_err);
        std::thread::sleep(Duration::from_millis(50));
        if !is_credential_target_still_safe(allow_system32_logonui_on_default) {
            diag.reason = "unlocked".into();
            diag.send_ok = send_ok;
            diag.send_fail = send_fail;
            diag.last_err = last_err;
            diag.elapsed_ms = started.elapsed().as_millis() as u64;
            emit_unlock_diag(&diag);
            return Ok(());
        }

        let fg_hkl = foreground_hkl();
        let has_alpha = credential.chars().any(|c| c.is_ascii_alphabetic());
        let capslock_was_on = has_alpha
            && unsafe { should_toggle_capslock(GetKeyState(VK_CAPITAL.0 as i32)) };
        if capslock_was_on {
            tap_vk_scancode(VK_CAPITAL.0, fg_hkl, &mut send_ok, &mut send_fail, &mut last_err);
            std::thread::sleep(Duration::from_millis(20));
        }
        {
            let _caps_restore = CapsLockRestoreGuard(
                capslock_was_on,
                fg_hkl,
                allow_system32_logonui_on_default,
            );
            for ch in credential.chars() {
                if !is_credential_target_still_safe(allow_system32_logonui_on_default) {
                    diag.reason = "unlocked".into();
                    diag.send_ok = send_ok;
                    diag.send_fail = send_fail;
                    diag.last_err = last_err;
                    diag.elapsed_ms = started.elapsed().as_millis() as u64;
                    emit_unlock_diag(&diag);
                    return Ok(());
                }
                type_credential_char_scancode(
                    ch,
                    fg_hkl,
                    &mut send_ok,
                    &mut send_fail,
                    &mut last_err,
                );
                diag.typed_len += 1;
                std::thread::sleep(WINLOGON_INTER_CHAR_DELAY);
            }
        }

        // Wait 2200ms for Windows Hello PIN auto-submit TPM verification before pressing Enter.
        let unlocked_auto = poll_until_unlocked(WINLOGON_AUTOSUBMIT_WAIT, Duration::from_millis(60));
        diag.post_auto_locked = !unlocked_auto;
        if unlocked_auto {
            diag.reason = "unlocked".into();
            diag.send_ok = send_ok;
            diag.send_fail = send_fail;
            diag.last_err = last_err;
            diag.elapsed_ms = started.elapsed().as_millis() as u64;
            emit_unlock_diag(&diag);
            return Ok(());
        }

        if is_credential_target_still_safe(allow_system32_logonui_on_default) {
            let submit_hkl = foreground_hkl();
            tap_vk_scancode(VK_RETURN.0, submit_hkl, &mut send_ok, &mut send_fail, &mut last_err);
            diag.ret_sent = true;
            let unlocked_ret =
                poll_until_unlocked(WINLOGON_RETURN_SUBMIT_WAIT, Duration::from_millis(75));
            diag.post_ret_locked = !unlocked_ret;
            if unlocked_ret {
                diag.reason = "unlocked".into();
                diag.send_ok = send_ok;
                diag.send_fail = send_fail;
                diag.last_err = last_err;
                diag.elapsed_ms = started.elapsed().as_millis() as u64;
                emit_unlock_diag(&diag);
                return Ok(());
            }
        } else {
            diag.reason = if !is_session_locked(None) {
                "unlocked".into()
            } else {
                "desktop_lost".into()
            };
            diag.send_ok = send_ok;
            diag.send_fail = send_fail;
            diag.last_err = last_err;
            diag.elapsed_ms = started.elapsed().as_millis() as u64;
            emit_unlock_diag(&diag);
            return Ok(());
        }

        diag.send_ok = send_ok;
        diag.send_fail = send_fail;
        diag.last_err = last_err;
        diag.reason = if send_fail > 0 && send_ok == 0 {
            "send_input_failed".into()
        } else {
            "credential_rejected".into()
        };
        diag.elapsed_ms = started.elapsed().as_millis() as u64;
        emit_unlock_diag(&diag);
        Err(unlock_diag_user_message(&diag.reason, &diag.uia_blocker))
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

    struct FallbackDesktopWorker {
        desktop: String,
        req_tx: SyncSender<ServiceRequest>,
        resp_rx: mpsc::Receiver<ServiceResponse>,
    }

    impl FallbackDesktopWorker {
        fn spawn(desktop: String) -> Option<Self> {
            let (req_tx, req_rx) = mpsc::sync_channel::<ServiceRequest>(8);
            let (resp_tx, resp_rx) = mpsc::sync_channel::<ServiceResponse>(8);
            let (ready_tx, ready_rx) = mpsc::sync_channel::<bool>(1);
            std::thread::Builder::new()
                .name("relay-locked-input".into())
                .spawn(move || {
                    let ok = attach_locked_input_desktop_for_worker().is_ok();
                    let _ = ready_tx.send(ok);
                    if !ok {
                        return;
                    }
                    while let Ok(req) = req_rx.recv() {
                        let resp = if !is_explicitly_wts_locked() {
                            ServiceResponse::err("session unlocked")
                        } else {
                            execute_uipi_input(&req)
                        };
                        if resp_tx.send(resp).is_err() {
                            break;
                        }
                    }
                })
                .ok()?;
            if ready_rx.recv_timeout(Duration::from_millis(500)).ok() == Some(true) {
                Some(Self {
                    desktop,
                    req_tx,
                    resp_rx,
                })
            } else {
                None
            }
        }

        fn send(&self, req: &ServiceRequest) -> Option<ServiceResponse> {
            let timeout = worker_timeout_for_request(req);
            self.req_tx.send(req.clone()).ok()?;
            self.resp_rx.recv_timeout(timeout).ok()
        }
    }

    /// Dedicated lock-screen manual input worker: follows active input desktop between `Default`
    /// (Windows 11 `LockApp.exe` curtain) and `Winlogon` (`LogonUI.exe`) STRICTLY while
    /// `is_explicitly_wts_locked()` is `true`; refuses all input immediately once unlocked.
    pub fn run_winlogon_input_worker() -> Result<(), String> {
        let stdin = std::io::stdin();
        let mut stdout = std::io::stdout();
        let mut line = String::new();
        let mut current_desktop: Option<String> = None;
        let mut fallback_worker: Option<FallbackDesktopWorker> = None;
        loop {
            line.clear();
            let n = stdin.read_line(&mut line).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            let resp = if !is_explicitly_wts_locked() {
                fallback_worker = None;
                ServiceResponse::err("session unlocked")
            } else {
                match serde_json::from_str::<ServiceRequest>(line.trim()) {
                    Ok(req) => {
                        let active = query_active_input_desktop_name();
                        let allowed = active
                            .as_deref()
                            .is_some_and(|n| is_winlogon_desktop_name(n) || is_lock_curtain_desktop_name(n));
                        if !allowed {
                            ServiceResponse::err("locked input desktop unavailable")
                        } else if current_desktop.as_deref() == active.as_deref() {
                            execute_uipi_input(&req)
                        } else if let Some(active_name) = active {
                            if fallback_worker
                                .as_ref()
                                .is_some_and(|w| w.desktop.eq_ignore_ascii_case(&active_name))
                            {
                                fallback_worker
                                    .as_ref()
                                    .and_then(|w| w.send(&req))
                                    .unwrap_or_else(|| {
                                        fallback_worker = None;
                                        ServiceResponse::err("locked input worker stopped")
                                    })
                            } else {
                                match attach_locked_input_desktop_for_worker() {
                                    Ok(name) => {
                                        fallback_worker = None;
                                        current_desktop = Some(name);
                                        execute_uipi_input(&req)
                                    }
                                    Err(_) => {
                                        // Avoid ERROR_BUSY (170) when switching Default <-> Winlogon
                                        // using a single reusable worker thread bound to `active_name`
                                        // instead of spawning an OS thread per mouse move.
                                        fallback_worker = FallbackDesktopWorker::spawn(active_name);
                                        fallback_worker
                                            .as_ref()
                                            .and_then(|w| w.send(&req))
                                            .unwrap_or_else(|| {
                                                ServiceResponse::err("locked input desktop attach failed")
                                            })
                                    }
                                }
                            }
                        } else {
                            ServiceResponse::err("locked input desktop unavailable")
                        }
                    }
                    Err(e) => ServiceResponse::err(e.to_string()),
                }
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
                let Some((flags, data)) = button_flags(*button, *pressed) else {
                    return ServiceResponse::err("invalid mouse button");
                };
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
                let Some((down_flags, down_data)) = button_flags(*button, true) else {
                    return ServiceResponse::err("invalid mouse button");
                };
                let Some((up_flags, up_data)) = button_flags(*button, false) else {
                    return ServiceResponse::err("invalid mouse button");
                };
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
                if text.is_empty() {
                    return ServiceResponse::ok();
                }
                let use_scancode = foreground_exe_lowercase()
                    .as_deref()
                    .is_some_and(is_secure_credential_exe_name);
                if use_scancode {
                    let fg_hkl = foreground_hkl();
                    let has_alpha = text.chars().any(|c| c.is_ascii_alphabetic());
                    let capslock_was_on = has_alpha
                        && unsafe { should_toggle_capslock(GetKeyState(VK_CAPITAL.0 as i32)) };
                    let mut send_ok = 0u32;
                    let mut send_fail = 0u32;
                    let mut last_err = 0i32;
                    if capslock_was_on {
                        tap_vk_scancode(
                            VK_CAPITAL.0,
                            fg_hkl,
                            &mut send_ok,
                            &mut send_fail,
                            &mut last_err,
                        );
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    {
                        let _caps_restore = SimpleCapsLockRestoreGuard(capslock_was_on, fg_hkl);
                        for ch in text.chars() {
                            type_credential_char_scancode(
                                ch,
                                fg_hkl,
                                &mut send_ok,
                                &mut send_fail,
                                &mut last_err,
                            );
                        }
                    }
                    if send_ok > 0 || send_fail == 0 {
                        ServiceResponse::ok()
                    } else {
                        ServiceResponse::err(format!(
                            "SendInput failed on credential dialog: err={last_err}"
                        ))
                    }
                } else {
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
            }
            _ => ServiceResponse::err("unsupported worker command"),
        }
    }

    pub(crate) fn button_flags(button: u8, pressed: bool) -> Option<(MOUSE_EVENT_FLAGS, u32)> {
        match (button, pressed) {
            (0, true) => Some((MOUSEEVENTF_LEFTDOWN, 0)),
            (0, false) => Some((MOUSEEVENTF_LEFTUP, 0)),
            (1, true) => Some((MOUSEEVENTF_RIGHTDOWN, 0)),
            (1, false) => Some((MOUSEEVENTF_RIGHTUP, 0)),
            (2, true) => Some((MOUSEEVENTF_MIDDLEDOWN, 0)),
            (2, false) => Some((MOUSEEVENTF_MIDDLEUP, 0)),
            (3, true) => Some((MOUSEEVENTF_XDOWN, 0x0001)),
            (3, false) => Some((MOUSEEVENTF_XUP, 0x0001)),
            (4, true) => Some((MOUSEEVENTF_XDOWN, 0x0002)),
            (4, false) => Some((MOUSEEVENTF_XUP, 0x0002)),
            _ => None,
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

    fn send_checked_batch(
        inputs: &[INPUT],
        send_ok: &mut u32,
        send_fail: &mut u32,
        last_err: &mut i32,
    ) {
        if inputs.is_empty() {
            return;
        }
        let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
        if sent == inputs.len() as u32 {
            *send_ok = send_ok.saturating_add(1);
        } else {
            *send_fail = send_fail.saturating_add(1);
            *last_err = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
        }
    }

    fn scancode_input(raw_scancode: u16, up: bool) -> INPUT {
        let (scan, is_ext) = split_extended_scancode(raw_scancode);
        let mut flags = KEYEVENTF_SCANCODE;
        if is_ext {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if up {
            flags |= KEYEVENTF_KEYUP;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn resolve_vk_scancode(vk: u16, fg_hkl: HKL) -> u16 {
        let hkl_opt = (!fg_hkl.0.is_null()).then_some(fg_hkl);
        let vsc = unsafe { MapVirtualKeyExW(vk as u32, MAPVK_VK_TO_VSC_EX, hkl_opt) } as u16;
        if vsc != 0 {
            return vsc;
        }
        // Fallback to US-English HKL (0x0409) without altering active input layout.
        let us_hkl = HKL(0x0409_0409usize as *mut _);
        let vsc_us = unsafe { MapVirtualKeyExW(vk as u32, MAPVK_VK_TO_VSC_EX, Some(us_hkl)) } as u16;
        if vsc_us != 0 {
            return vsc_us;
        }
        match vk {
            x if x == VK_SPACE.0 => 0x39,
            x if x == VK_RETURN.0 => 0x1C,
            x if x == VK_BACK.0 => 0x0E,
            x if x == VK_CAPITAL.0 => 0x3A,
            x if x == VK_CONTROL.0 => 0x1D,
            x if x == VK_SHIFT.0 => 0x2A,
            x if x == VK_MENU.0 => 0x38,
            x if x == VK_A.0 => 0x1E,
            _ => 0,
        }
    }

    fn tap_vk_scancode(
        vk: u16,
        fg_hkl: HKL,
        send_ok: &mut u32,
        send_fail: &mut u32,
        last_err: &mut i32,
    ) {
        let scan = resolve_vk_scancode(vk, fg_hkl);
        if scan == 0 {
            *send_fail = send_fail.saturating_add(1);
            return;
        }
        send_checked_batch(&[scancode_input(scan, false)], send_ok, send_fail, last_err);
        std::thread::sleep(WINLOGON_KEY_PRESS_HOLD);
        send_checked_batch(&[scancode_input(scan, true)], send_ok, send_fail, last_err);
    }

    fn send_ctrl_a_scancode(
        fg_hkl: HKL,
        send_ok: &mut u32,
        send_fail: &mut u32,
        last_err: &mut i32,
    ) {
        let ctrl_scan = resolve_vk_scancode(VK_CONTROL.0, fg_hkl);
        let a_scan = resolve_vk_scancode(VK_A.0, fg_hkl);
        send_checked_batch(
            &[scancode_input(ctrl_scan, false)],
            send_ok,
            send_fail,
            last_err,
        );
        std::thread::sleep(WINLOGON_MOD_DELAY);
        send_checked_batch(
            &[scancode_input(a_scan, false)],
            send_ok,
            send_fail,
            last_err,
        );
        std::thread::sleep(WINLOGON_KEY_PRESS_HOLD);
        send_checked_batch(
            &[scancode_input(a_scan, true)],
            send_ok,
            send_fail,
            last_err,
        );
        std::thread::sleep(WINLOGON_MOD_DELAY);
        send_checked_batch(
            &[scancode_input(ctrl_scan, true)],
            send_ok,
            send_fail,
            last_err,
        );
    }

    fn type_scancode_with_mods(
        scan: u16,
        mods_mask: u8,
        fg_hkl: HKL,
        send_ok: &mut u32,
        send_fail: &mut u32,
        last_err: &mut i32,
    ) {
        let mut mods = Vec::with_capacity(3);
        if (mods_mask & 1) != 0 {
            mods.push(resolve_vk_scancode(VK_SHIFT.0, fg_hkl));
        }
        if (mods_mask & 2) != 0 {
            mods.push(resolve_vk_scancode(VK_CONTROL.0, fg_hkl));
        }
        if (mods_mask & 4) != 0 {
            mods.push(resolve_vk_scancode(VK_MENU.0, fg_hkl));
        }
        for &m in &mods {
            send_checked_batch(&[scancode_input(m, false)], send_ok, send_fail, last_err);
            std::thread::sleep(WINLOGON_MOD_DELAY);
        }
        send_checked_batch(&[scancode_input(scan, false)], send_ok, send_fail, last_err);
        std::thread::sleep(WINLOGON_KEY_PRESS_HOLD);
        send_checked_batch(&[scancode_input(scan, true)], send_ok, send_fail, last_err);
        std::thread::sleep(WINLOGON_MOD_DELAY);
        for &m in mods.iter().rev() {
            send_checked_batch(&[scancode_input(m, true)], send_ok, send_fail, last_err);
        }
    }

    fn type_credential_char_scancode(
        ch: char,
        fg_hkl: HKL,
        send_ok: &mut u32,
        send_fail: &mut u32,
        last_err: &mut i32,
    ) {
        if let Ok(code_unit) = u16::try_from(ch as u32) {
            let mut mapped = if !fg_hkl.0.is_null() {
                decode_vk_key_scan_result(unsafe { VkKeyScanExW(code_unit, fg_hkl) })
            } else {
                None
            };
            if mapped.is_none() && ch.is_ascii() {
                let us_hkl = HKL(0x0409_0409usize as *mut _);
                mapped = decode_vk_key_scan_result(unsafe { VkKeyScanExW(code_unit, us_hkl) });
            }
            if let Some((vk, need_shift, need_ctrl, need_alt)) = mapped {
                let scan = resolve_vk_scancode(vk, fg_hkl);
                if scan != 0 {
                    let mods_mask = (need_shift as u8)
                        | ((need_ctrl as u8) << 1)
                        | ((need_alt as u8) << 2);
                    type_scancode_with_mods(scan, mods_mask, fg_hkl, send_ok, send_fail, last_err);
                    return;
                }
            }
            if ch.is_ascii() {
                if let Some((scan, need_shift)) = ascii_us_scancode_fallback(ch) {
                    type_scancode_with_mods(
                        scan,
                        need_shift as u8,
                        fg_hkl,
                        send_ok,
                        send_fail,
                        last_err,
                    );
                    return;
                }
            }
        }
        // Fallback strictly for non-ASCII characters via KEYEVENTF_UNICODE.
        let mut units = [0u16; 2];
        for &u in ch.encode_utf16(&mut units).iter() {
            let down = [INPUT {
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
            }];
            let up = [INPUT {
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
            }];
            send_checked_batch(&down, send_ok, send_fail, last_err);
            std::thread::sleep(WINLOGON_KEY_PRESS_HOLD);
            send_checked_batch(&up, send_ok, send_fail, last_err);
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
    fn pipe_sddl_includes_owner_system_and_medium_integrity_no_write_up() {
        assert_eq!(
            PIPE_SDDL,
            "O:SYD:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)S:(ML;;NW;;;ME)"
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

    #[test]
    fn unlock_status_request_and_response_roundtrip_backwards_compat() {
        // Bounded pipe parsing for ServiceRequest::UnlockStatus.
        let raw = format!("{}\n", serde_json::to_string(&ServiceRequest::UnlockStatus).unwrap());
        assert_eq!(raw.trim(), r#"{"cmd":"unlock_status"}"#);
        let mut buf = [0u8; MAX_LINE_BYTES];
        let mut cur = Cursor::new(raw.as_bytes());
        let n = read_bounded_line_sync(&mut cur, &mut buf).unwrap();
        assert!(matches!(
            parse_bounded_pipe_request(&buf[..n]),
            Ok(ServiceRequest::UnlockStatus)
        ));
        assert_eq!(
            format!("{:?}", ServiceRequest::UnlockStatus),
            "ServiceRequest::UnlockStatus"
        );

        // Plain ServiceResponse::ok() omits unlock_state on the wire for backwards compatibility.
        let plain_ok = serde_json::to_string(&ServiceResponse::ok()).unwrap();
        assert!(!plain_ok.contains("unlock_state"));
        let legacy_parsed: ServiceResponse =
            serde_json::from_str(r#"{"ok":false,"message":"malformed request"}"#).unwrap();
        assert!(!legacy_parsed.ok);
        assert_eq!(legacy_parsed.unlock_state, None);

        // Typed UnlockStatus responses preserve UnlockJobState across JSON round-trip.
        for (ok, msg, state) in [
            (true, None, UnlockJobState::Idle),
            (true, None, UnlockJobState::InFlight),
            (true, None, UnlockJobState::Succeeded),
            (false, Some("bad pin".to_owned()), UnlockJobState::Failed),
        ] {
            let resp = ServiceResponse::with_unlock_state(ok, msg.clone(), state);
            let encoded = serde_json::to_string(&resp).unwrap();
            let decoded: ServiceResponse = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, resp);
            assert_eq!(decoded.unlock_state, Some(state));
        }
    }

    #[test]
    fn winlogon_desktop_name_and_focus_settle_delays_match_spec() {
        assert!(is_winlogon_desktop_name("Winlogon"));
        assert!(is_winlogon_desktop_name("winlogon"));
        assert!(is_winlogon_desktop_name("WINLOGON\0\0"));
        assert!(is_winlogon_desktop_name("  Winlogon \0"));
        assert!(!is_winlogon_desktop_name("Default"));
        assert!(!is_winlogon_desktop_name("default"));
        assert!(!is_winlogon_desktop_name("Screen-saver"));
        assert!(!is_winlogon_desktop_name(""));
        assert!(!is_winlogon_desktop_name("Winlogon2"));

        assert_eq!(logonui_focus_settle_delay(true), Duration::from_millis(220));
        assert_eq!(logonui_focus_settle_delay(false), Duration::from_millis(600));
        assert_eq!(UNLOCK_RATE_LIMIT, Duration::from_millis(1500));
        assert_eq!(UNLOCK_WORKER_WAIT_MS, 14_000);
        assert_eq!(UNLOCK_TOTAL_TIMEOUT, Duration::from_millis(16_000));
        assert!(
            UNLOCK_TOTAL_TIMEOUT > Duration::from_millis(UNLOCK_WORKER_WAIT_MS as u64 + 1_500),
            "total unlock timeout must strictly exceed worker wait + 1.5s so diagnostics always flush"
        );
        assert_eq!(WINLOGON_MOD_DELAY, Duration::from_millis(12));
        assert_eq!(WINLOGON_KEY_PRESS_HOLD, Duration::from_millis(25));
        assert_eq!(WINLOGON_INTER_CHAR_DELAY, Duration::from_millis(25));
        assert_eq!(WINLOGON_AUTOSUBMIT_WAIT, Duration::from_millis(2200));
        assert_eq!(WINLOGON_RETURN_SUBMIT_WAIT, Duration::from_millis(2600));
        assert_eq!(LOGONUI_CURTAIN_SECOND_DISMISS_AFTER, Duration::from_millis(650));
        assert_eq!(LOGONUI_CURTAIN_THIRD_DISMISS_AFTER, Duration::from_millis(1350));
        assert_eq!(LOGONUI_CURTAIN_TIMEOUT, Duration::from_millis(2800));
        assert_eq!(LOGONUI_UIA_POST_CLICK_WAIT, Duration::from_millis(450));
        assert_eq!(LOGONUI_PWD_FOCUS_WAIT, Duration::from_millis(160));
    }

    #[test]
    fn unlock_diag_json_is_zero_pii_and_bounded() {
        let diag = UnlockDiag {
            initial_desktop: "Default".into(),
            phase1_fg: "lockapp.exe".into(),
            phase1_steps: 1,
            desktop: "Winlogon".into(),
            set_desk_err: 0,
            fg_before: "lockapp.exe".into(),
            uia_ok: true,
            uia_pwd_box: true,
            uia_clicked_ok: false,
            uia_clicked_signin: false,
            uia_blocker: String::new(),
            curtain_steps: 1,
            fg_after: "logonui.exe".into(),
            typed_len: 6,
            send_ok: 18,
            send_fail: 0,
            last_err: 0,
            post_auto_locked: true,
            ret_sent: true,
            post_ret_locked: true,
            reason: "credential_rejected".into(),
            elapsed_ms: 5234,
        };
        let line = diag.to_bounded_json_line();
        assert!(!line.contains('\n'));
        assert!(!line.contains('\r'));
        assert!(line.len() <= 1536);
        let reparsed: UnlockDiag = serde_json::from_str(&line).unwrap();
        assert_eq!(reparsed, diag);
        assert!(line.contains("\"typed_len\":6"));
        assert!(!line.contains("password"));
        assert!(!line.contains("credential\":"));

        // Backwards compatibility: legacy JSON missing phase1 fields deserializes cleanly.
        let legacy: UnlockDiag = serde_json::from_str(
            r#"{"desktop":"Default","set_desk_err":0,"fg_before":"","uia_ok":false,"uia_pwd_box":false,"uia_clicked_ok":false,"uia_clicked_signin":false,"uia_blocker":"","curtain_steps":0,"fg_after":"","typed_len":0,"send_ok":0,"send_fail":0,"last_err":0,"post_auto_locked":false,"ret_sent":false,"post_ret_locked":false,"reason":"desktop_mismatch","elapsed_ms":3}"#,
        )
        .unwrap();
        assert_eq!(legacy.initial_desktop, "");
        assert_eq!(legacy.phase1_steps, 0);

        // Oversized diagnostic strings are truncated cleanly below pipe limit.
        let huge = UnlockDiag {
            initial_desktop: "d".repeat(1000),
            phase1_fg: "p".repeat(1000),
            desktop: "x".repeat(1000),
            fg_before: "y".repeat(1000),
            fg_after: "z".repeat(1000),
            uia_blocker: "b".repeat(500),
            reason: "r".repeat(500),
            ..Default::default()
        };
        let huge_line = huge.to_bounded_json_line();
        assert!(huge_line.len() < MAX_LINE_BYTES);
        assert!(serde_json::from_str::<UnlockDiag>(&huge_line).is_ok());

        // User messages match blocker/reason codes cleanly.
        assert!(unlock_diag_user_message("challenge_a1b2c3", "").contains("A1B2C3"));
        assert!(unlock_diag_user_message("", "biometric_pending").contains("人脸"));
        assert!(unlock_diag_user_message("no_password_box", "").contains("密码输入框"));
        assert!(unlock_diag_user_message("curtain_not_dismissed", "").contains("唤醒密码框"));
        assert!(unlock_diag_user_message("credential_rejected", "").contains("校验未通过"));
    }

    #[test]
    fn desktop_input_attach_access_includes_journal_playback_and_write_objects() {
        assert_eq!(DESKTOP_INPUT_ATTACH_ACCESS, 0x01FF);
        assert_ne!(DESKTOP_INPUT_ATTACH_ACCESS & 0x0001, 0); // DESKTOP_READOBJECTS
        assert_ne!(DESKTOP_INPUT_ATTACH_ACCESS & 0x0020, 0); // DESKTOP_JOURNALPLAYBACK
        assert_ne!(DESKTOP_INPUT_ATTACH_ACCESS & 0x0080, 0); // DESKTOP_WRITEOBJECTS
        assert_ne!(DESKTOP_INPUT_ATTACH_ACCESS & 0x0100, 0); // DESKTOP_SWITCHDESKTOP
    }

    #[test]
    fn uipi_protection_matrix_covers_cred_ui_medium_plus_uiaccess_and_high() {
        // Medium (0x2000, no UIAccess)
        assert!(!is_target_uipi_protected(MEDIUM_INTEGRITY_RID, false, MEDIUM_INTEGRITY_RID, false));
        assert!(is_target_uipi_protected(MEDIUM_INTEGRITY_RID, false, 0x200A, false)); // CredentialUIBroker
        assert!(is_target_uipi_protected(MEDIUM_INTEGRITY_RID, false, 0x2100, false)); // Medium+
        assert!(is_target_uipi_protected(MEDIUM_INTEGRITY_RID, false, MEDIUM_INTEGRITY_RID, true)); // Medium+UIAccess
        assert!(is_target_uipi_protected(MEDIUM_INTEGRITY_RID, false, HIGH_INTEGRITY_RID, false));

        // High (0x3000, no UIAccess)
        assert!(!is_target_uipi_protected(HIGH_INTEGRITY_RID, false, 0x200A, false));
        assert!(is_target_uipi_protected(HIGH_INTEGRITY_RID, false, HIGH_INTEGRITY_RID, true)); // High+UIAccess
        assert!(is_target_uipi_protected(HIGH_INTEGRITY_RID, false, SYSTEM_INTEGRITY_RID, false));

        // System (0x4000, no UIAccess)
        assert!(!is_target_uipi_protected(SYSTEM_INTEGRITY_RID, false, SYSTEM_INTEGRITY_RID, false));

        assert!(is_secure_credential_exe_name("credentialuibroker.exe"));
        assert!(is_secure_credential_exe_name("logonui.exe"));
        assert!(is_secure_credential_exe_name("consent.exe"));
        assert!(is_secure_credential_exe_name("lockapp.exe"));
        assert!(!is_secure_credential_exe_name("chrome.exe"));
        assert!(!is_secure_credential_exe_name("notepad.exe"));
        assert!(!is_secure_credential_exe_name(""));
    }

    #[test]
    fn lock_curtain_desktop_and_system32_logonui_guards_are_strict() {
        assert!(is_lock_curtain_desktop_name("Default"));
        assert!(is_lock_curtain_desktop_name("default\0"));
        assert!(is_lock_curtain_desktop_name("  Screen-saver "));
        assert!(!is_lock_curtain_desktop_name("Winlogon"));
        assert!(!is_lock_curtain_desktop_name(""));
        assert!(!is_lock_curtain_desktop_name("CustomDesktop"));

        assert!(is_system32_logonui_path(r"C:\Windows\System32\LogonUI.exe"));
        assert!(is_system32_logonui_path("c:/windows/system32/logonui.exe\0"));
        assert!(!is_system32_logonui_path(r"C:\Windows\SystemApps\Microsoft.LockApp_cw5n1h2txyewy\LockApp.exe"));
        assert!(!is_system32_logonui_path(r"C:\Temp\LogonUI.exe"));
        assert!(!is_system32_logonui_path(r"C:\Windows\System32\..\Temp\LogonUI.exe"));
        assert!(!is_system32_logonui_path(""));
    }

    #[test]
    fn uia_blocker_classifier_and_diag_log_cap_behave_correctly() {
        assert_eq!(
            classify_uia_blocker_text("Please enter the challenge phrase A1B2C3 to continue"),
            Some("challenge_a1b2c3")
        );
        assert_eq!(
            classify_uia_blocker_text("Looking for you..."),
            Some("biometric_pending")
        );
        assert_eq!(
            classify_uia_blocker_text("请轻触指纹传感器"),
            Some("biometric_pending")
        );
        assert_eq!(
            classify_uia_blocker_text("This sign-in option is disabled because of failed attempts"),
            Some("lockout_wait")
        );
        assert_eq!(classify_uia_blocker_text("PIN"), None);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unlock_diag.log");
        for i in 0..20 {
            append_diag_log_capped(&path, &format!("{{\"seq\":{i},\"pad\":\"abcdefghij\"}}"), 180);
        }
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.len() <= 180, "log size {} exceeded cap 180", content.len());
        assert!(content.contains("\"seq\":19"));
        assert!(!content.contains("\"seq\":0"));
    }

    #[test]
    fn winlogon_capture_requests_parse_within_bounded_pipe() {
        for (req, expected_tag, expected_dbg) in [
            (
                ServiceRequest::StartWinlogonCapture,
                r#"{"cmd":"start_winlogon_capture"}"#,
                "ServiceRequest::StartWinlogonCapture",
            ),
            (
                ServiceRequest::StopWinlogonCapture,
                r#"{"cmd":"stop_winlogon_capture"}"#,
                "ServiceRequest::StopWinlogonCapture",
            ),
        ] {
            let raw = format!("{}\n", serde_json::to_string(&req).unwrap());
            assert_eq!(raw.trim(), expected_tag);
            assert_eq!(format!("{req:?}"), expected_dbg);
            let mut buf = [0u8; MAX_LINE_BYTES];
            let mut cur = Cursor::new(raw.as_bytes());
            let n = read_bounded_line_sync(&mut cur, &mut buf).unwrap();
            let parsed = parse_bounded_pipe_request(&buf[..n]).unwrap();
            assert_eq!(format!("{parsed:?}"), expected_dbg);
        }
    }

    #[test]
    fn ascii_us_scancode_fallback_covers_digits_letters_and_symbols() {
        assert_eq!(ascii_us_scancode_fallback('0'), Some((0x0B, false)));
        assert_eq!(ascii_us_scancode_fallback('a'), Some((0x1E, false)));
        assert_eq!(ascii_us_scancode_fallback('A'), Some((0x1E, true)));
        assert_eq!(ascii_us_scancode_fallback('!'), Some((0x02, true)));
        assert_eq!(ascii_us_scancode_fallback(' '), Some((0x39, false)));
        assert_eq!(ascii_us_scancode_fallback('中'), None);
    }

    #[test]
    fn system_paths_worker_timeout_idempotency_and_caller_checks() {
        let sys_dir = system_directory();
        assert!(!sys_dir.as_os_str().is_empty());
        assert_eq!(system_exe_path("sc.exe"), sys_dir.join("sc.exe"));
        let svc_path = service_binary_path();
        assert!(svc_path
            .to_string_lossy()
            .to_ascii_lowercase()
            .ends_with(r"\relaydesktop\service\relay-host-app.exe"));

        assert_eq!(
            worker_timeout_for_request(&ServiceRequest::MouseMoveRel { dx: 1, dy: 1 }),
            Duration::from_millis(800)
        );
        assert!(
            worker_timeout_for_request(&ServiceRequest::UnicodeText {
                text: "a".repeat(20),
            }) >= Duration::from_millis(2500)
        );
        assert!(
            worker_timeout_for_request(&ServiceRequest::UnicodeText {
                text: "x".repeat(500),
            }) <= Duration::from_millis(10_000)
        );

        assert!(is_idempotent_input_request(&ServiceRequest::MouseMoveAbs {
            vdx: 0,
            vdy: 0,
        }));
        assert!(!is_idempotent_input_request(&ServiceRequest::UnicodeText {
            text: "hi".into(),
        }));
        assert!(!is_idempotent_input_request(&ServiceRequest::KeyEvent {
            scancode: 0x1E,
            vk: 0x41,
            pressed: true,
        }));

        let svc_dir = std::path::Path::new(r"C:\ProgramData\RelayDesktop\service");
        assert!(is_allowed_pipe_caller_path(
            r"C:\Users\Demo\AppData\Local\RelayDesktop\relay-host-app.exe",
            Some(svc_dir)
        ));
        assert!(is_allowed_pipe_caller_path(
            r"C:\ProgramData\RelayDesktop\service\relay-host-app.exe",
            Some(svc_dir)
        ));
        assert!(!is_allowed_pipe_caller_path(
            r"C:\ProgramData\RelayDesktop\service_evil\foo.exe",
            Some(svc_dir)
        ));
        assert!(!is_allowed_pipe_caller_path(
            r"\\server\share\relay-host-app.exe",
            Some(svc_dir)
        ));
        assert!(!is_allowed_pipe_caller_path(
            r"C:\Users\Demo\Downloads\..\relay-host-app.exe",
            Some(svc_dir)
        ));
        assert!(!is_allowed_pipe_caller_path(
            r"C:\Windows\System32\cmd.exe",
            Some(svc_dir)
        ));

        #[cfg(windows)]
        {
            assert!(win_impl::button_flags(0, true).is_some());
            assert!(win_impl::button_flags(4, false).is_some());
            assert!(win_impl::button_flags(5, true).is_none());
            assert!(win_impl::button_flags(99, false).is_none());
        }
    }

    #[cfg(windows)]
    #[test]
    fn named_pipe_drain_preserves_delayed_response_and_times_out_silent_client() {
        use std::sync::atomic::AtomicUsize;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{
            CloseHandle, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
        };
        use windows::Win32::Storage::FileSystem::{
            CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING,
            PIPE_ACCESS_DUPLEX,
        };
        use windows::Win32::System::Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
            PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
        };

        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let pipe_name = format!(
            r"\\.\pipe\RelayDesktopDrainTest_{}_{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let pipe_w: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
        let server = unsafe {
            CreateNamedPipeW(
                PCWSTR(pipe_w.as_ptr()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                4096,
                4096,
                0,
                None,
            )
        };
        assert!(server != INVALID_HANDLE_VALUE && !server.is_invalid());

        let expected = br#"{"ok":true,"message":"delayed_ok"}"#;
        let srv_name = pipe_w.clone();
        let client_delayed = std::thread::spawn(move || unsafe {
            let cli = CreateFileW(
                PCWSTR(srv_name.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                Default::default(),
                None,
            )
            .expect("client connect delayed");
            std::thread::sleep(Duration::from_millis(60));
            let mut buf = [0u8; 128];
            let mut got = 0u32;
            ReadFile(cli, Some(&mut buf), Some(&mut got), None).expect("client read delayed");
            let _ = CloseHandle(cli);
            buf[..got as usize].to_vec()
        });

        unsafe {
            let _ = ConnectNamedPipe(server, None);
            let mut written = 0u32;
            WriteFile(server, Some(expected), Some(&mut written), None).expect("server write");
        }
        win_impl::drain_pipe_before_disconnect_for_test(server, Duration::from_millis(500));
        unsafe {
            let _ = DisconnectNamedPipe(server);
        }
        assert_eq!(client_delayed.join().unwrap(), expected);

        // Silent client: holds handle open without reading; drain must return on timeout.
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let silent_name = pipe_w.clone();
        let client_silent = std::thread::spawn(move || unsafe {
            let cli = CreateFileW(
                PCWSTR(silent_name.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                Default::default(),
                None,
            )
            .expect("client connect silent");
            let _ = done_rx.recv_timeout(Duration::from_secs(2));
            let _ = CloseHandle(cli);
        });

        unsafe {
            let _ = ConnectNamedPipe(server, None);
        }
        let start = Instant::now();
        win_impl::drain_pipe_before_disconnect_for_test(server, Duration::from_millis(120));
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(80));
        assert!(elapsed < Duration::from_secs(1));
        let _ = done_tx.send(());
        let _ = client_silent.join();
        unsafe {
            let _ = DisconnectNamedPipe(server);
            let _ = CloseHandle(server);
        }
    }
}
