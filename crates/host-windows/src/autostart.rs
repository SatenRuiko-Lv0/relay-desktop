//! Windows auto-start management using official Windows APIs:
//!
//! - **Elevated auto-start (`ElevatedTask`)**: Registers a per-user Windows Task Scheduler logon task
//!   (`RelayDesktopHost`) with `LogonType=InteractiveToken` and `RunLevel=HighestAvailable`, launching
//!   `--minimized`. Requires **one-time UAC authorization** when installed; every subsequent Windows
//!   login silently starts the host elevated with zero UAC prompt (matching UU Remote / Wujie UX).
//! - **Standard auto-start (`UserRun`)**: Writes `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
//!   (`RelayDesktopHost` = `"<exe>" --minimized`). Requires zero UAC prompt; runs at standard user
//!   privilege level.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;

pub const TASK_NAME: &str = "RelayDesktopHost";
pub const RUN_REG_PATH: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
pub const RUN_VALUE_NAME: &str = "RelayDesktopHost";

const CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AutostartMode {
    #[default]
    None,
    UserRun,
    ElevatedTask,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct AutostartStatus {
    pub enabled: bool,
    pub mode: AutostartMode,
    pub elevated: bool,
    pub matches_current_exe: bool,
}

static STATUS_CACHE: OnceLock<Mutex<Option<(Instant, AutostartStatus)>>> = OnceLock::new();
static REFRESH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

fn cache_cell() -> &'static Mutex<Option<(Instant, AutostartStatus)>> {
    STATUS_CACHE.get_or_init(|| Mutex::new(None))
}

fn store_cache(status: AutostartStatus) -> AutostartStatus {
    if let Ok(mut guard) = cache_cell().lock() {
        *guard = Some((Instant::now(), status.clone()));
    }
    status
}

/// Returns the cached auto-start status without blocking the caller (triggers an async background
/// refresh when the cache is cold or past `CACHE_TTL`). Safe to call from hot HTTP `/host/state` polls.
pub fn cached_status() -> AutostartStatus {
    let (cached, needs_refresh) = match cache_cell().lock() {
        Ok(guard) => match guard.as_ref() {
            Some((ts, st)) => (st.clone(), ts.elapsed() >= CACHE_TTL),
            None => (AutostartStatus::default(), true),
        },
        Err(_) => (AutostartStatus::default(), false),
    };
    if needs_refresh
        && REFRESH_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    {
        let _ = std::thread::Builder::new()
            .name("relay-autostart-probe".into())
            .spawn(|| {
                let st = query_status_uncached();
                store_cache(st);
                REFRESH_IN_FLIGHT.store(false, Ordering::Release);
            });
    }
    cached
}

/// Synchronously queries Windows Task Scheduler & `HKCU\...\Run` and updates the cache.
pub fn refresh_status() -> AutostartStatus {
    store_cache(query_status_uncached())
}

/// XML-escapes text content for Windows Task Scheduler XML documents.
pub fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Builds a Task Scheduler 1.2 XML definition launching `exe_path --minimized` at user logon with
/// `HighestAvailable` privileges, laptop battery-friendly settings, and no 72-hour kill timeout.
pub fn build_elevated_task_xml(exe_path: &Path, user_id: Option<&str>) -> String {
    let exe_str = xml_escape(&exe_path.to_string_lossy());
    let work_dir = exe_path
        .parent()
        .map(|p| xml_escape(&p.to_string_lossy()))
        .unwrap_or_default();
    let user_elem = user_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|u| format!("\n      <UserId>{}</UserId>", xml_escape(u)))
        .unwrap_or_default();
    let work_dir_elem = if work_dir.is_empty() {
        String::new()
    } else {
        format!("\n      <WorkingDirectory>{work_dir}</WorkingDirectory>")
    };

    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Relay Desktop background host (auto-start with administrator privileges at user logon)</Description>
    <URI>\{TASK_NAME}</URI>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>{user_elem}
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">{user_elem}
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>false</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{exe_str}</Command>
      <Arguments>--minimized</Arguments>{work_dir_elem}
    </Exec>
  </Actions>
</Task>
"#
    )
}

/// Encodes a string as UTF-16LE with BOM (Windows Task Scheduler's native XML encoding).
pub fn encode_utf16le_bom(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + text.len() * 2);
    bytes.push(0xFF);
    bytes.push(0xFE);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// Decodes multi-byte output using an explicit Windows code page (e.g. CP936/GBK = 936)
/// via Win32 `MultiByteToWideChar` (`WIN-07`). Returns `None` on non-Windows or decode failure.
pub fn decode_with_code_page(bytes: &[u8], code_page: u32) -> Option<String> {
    if bytes.is_empty() {
        return Some(String::new());
    }
    #[cfg(windows)]
    {
        use windows::Win32::Globalization::{MultiByteToWideChar, MULTI_BYTE_TO_WIDE_CHAR_FLAGS};
        unsafe {
            let needed = MultiByteToWideChar(
                code_page,
                MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0),
                bytes,
                None,
            );
            if needed <= 0 {
                return None;
            }
            let mut wide = vec![0u16; needed as usize];
            let written = MultiByteToWideChar(
                code_page,
                MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0),
                bytes,
                Some(&mut wide),
            );
            if written <= 0 {
                return None;
            }
            wide.truncate(written as usize);
            Some(String::from_utf16_lossy(&wide))
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (bytes, code_page);
        None
    }
}

/// Decodes `schtasks`/`netsh` stdout/stderr which may be UTF-16LE (with or without BOM),
/// UTF-8 (with or without BOM), or Windows OEM code page (e.g. CP936/GBK on Simplified Chinese
/// Windows, `WIN-07`).
pub fn decode_command_text(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.len() >= 3 && bytes[0] == 0xEF && bytes[1] == 0xBB && bytes[2] == 0xBF {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    // Heuristic: UTF-16LE without BOM contains frequent NUL odd bytes.
    if bytes.len() >= 8 && bytes.len().is_multiple_of(2) {
        let nul_odd = bytes.iter().skip(1).step_by(2).filter(|&&b| b == 0).count();
        if nul_odd * 4 > bytes.len() {
            let units: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            return String::from_utf16_lossy(&units);
        }
    }
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return utf8.to_owned();
    }
    #[cfg(windows)]
    {
        use windows::Win32::Globalization::{GetOEMCP, CP_ACP};
        let oem_cp = unsafe { GetOEMCP() };
        if let Some(decoded) = decode_with_code_page(bytes, oem_cp) {
            return decoded;
        }
        if let Some(decoded) = decode_with_code_page(bytes, CP_ACP) {
            return decoded;
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// Builds the quoted command string stored in `HKCU\...\Run`.
pub fn format_run_reg_value(exe_path: &Path) -> String {
    format!("\"{}\" --minimized", exe_path.to_string_lossy())
}

#[cfg(windows)]
mod platform {
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::Command;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_EXPAND_SZ,
        REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
    };

    use crate::control::is_process_elevated;

    use super::{
        build_elevated_task_xml, decode_command_text, encode_utf16le_bom, format_run_reg_value,
        store_cache, xml_escape, AutostartMode, AutostartStatus, RUN_VALUE_NAME, TASK_NAME,
    };

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct RegKeyGuard(HKEY);
    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    fn reg_query_user_run_value() -> Option<String> {
        let subkey_w = to_wide_nul(RUN_SUBKEY);
        let value_w = to_wide_nul(RUN_VALUE_NAME);
        unsafe {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_w.as_ptr()),
                Some(0),
                KEY_QUERY_VALUE,
                &mut hkey,
            )
            .is_err()
            {
                return None;
            }
            let _guard = RegKeyGuard(hkey);

            let mut val_type = REG_VALUE_TYPE(0);
            let mut byte_len: u32 = 0;
            if RegQueryValueExW(
                hkey,
                PCWSTR(value_w.as_ptr()),
                None,
                Some(&mut val_type),
                None,
                Some(&mut byte_len),
            )
            .is_err()
            {
                return None;
            }
            if (val_type != REG_SZ && val_type != REG_EXPAND_SZ) || byte_len == 0 {
                return None;
            }

            let mut buf = vec![0u8; byte_len as usize];
            if RegQueryValueExW(
                hkey,
                PCWSTR(value_w.as_ptr()),
                None,
                Some(&mut val_type),
                Some(buf.as_mut_ptr()),
                Some(&mut byte_len),
            )
            .is_err()
            {
                return None;
            }
            buf.truncate(byte_len as usize);
            let mut units: Vec<u16> = buf
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            while units.last() == Some(&0) {
                units.pop();
            }
            Some(String::from_utf16_lossy(&units))
        }
    }

    fn reg_set_user_run_value(cmd_val: &str) -> Result<(), String> {
        let subkey_w = to_wide_nul(RUN_SUBKEY);
        let value_w = to_wide_nul(RUN_VALUE_NAME);
        let data_w = to_wide_nul(cmd_val);
        let data_bytes: Vec<u8> = data_w.iter().flat_map(|u| u.to_le_bytes()).collect();
        unsafe {
            let mut hkey = HKEY::default();
            let open_res = RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_w.as_ptr()),
                Some(0),
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            );
            if open_res.is_err() {
                return Err(format!("RegCreateKeyExW failed (code={})", open_res.0));
            }
            let _guard = RegKeyGuard(hkey);
            let set_res = RegSetValueExW(
                hkey,
                PCWSTR(value_w.as_ptr()),
                Some(0),
                REG_SZ,
                Some(&data_bytes),
            );
            if set_res.is_err() {
                return Err(format!("RegSetValueExW failed (code={})", set_res.0));
            }
        }
        Ok(())
    }

    fn reg_delete_user_run_value() {
        let subkey_w = to_wide_nul(RUN_SUBKEY);
        let value_w = to_wide_nul(RUN_VALUE_NAME);
        unsafe {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_w.as_ptr()),
                Some(0),
                KEY_SET_VALUE,
                &mut hkey,
            )
            .is_ok()
            {
                let _guard = RegKeyGuard(hkey);
                let res = RegDeleteValueW(hkey, PCWSTR(value_w.as_ptr()));
                if res.is_err() && res != ERROR_FILE_NOT_FOUND {
                    tracing::debug!(code = res.0, "RegDeleteValueW failed");
                }
            }
        }
    }

    fn current_user_id() -> Option<String> {
        let user = std::env::var("USERNAME").ok()?;
        let user = user.trim();
        if user.is_empty() {
            return None;
        }
        match std::env::var("USERDOMAIN") {
            Ok(domain) if !domain.trim().is_empty() => Some(format!("{}\\{}", domain.trim(), user)),
            _ => Some(user.to_string()),
        }
    }

    fn text_contains_path(haystack: &str, exe_path: &Path) -> bool {
        let needle = exe_path.to_string_lossy().to_lowercase();
        !needle.is_empty() && haystack.to_lowercase().contains(&needle)
    }

    fn xml_contains_path(xml: &str, exe_path: &Path) -> bool {
        let raw = exe_path.to_string_lossy();
        let escaped = xml_escape(&raw);
        let lower_xml = xml.to_lowercase();
        (!raw.is_empty() && lower_xml.contains(&raw.to_lowercase()))
            || (!escaped.is_empty() && lower_xml.contains(&escaped.to_lowercase()))
    }

    pub fn query_elevated_task(exe_path: &Path) -> Option<bool> {
        let out = Command::new("schtasks")
            .args(["/Query", "/TN", TASK_NAME, "/XML"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if out.status.success() {
            let xml = decode_command_text(&out.stdout);
            return Some(xml_contains_path(&xml, exe_path));
        }
        let err = decode_command_text(&out.stderr);
        let lower = err.to_ascii_lowercase();
        if lower.contains("access is denied") || err.contains("拒绝访问") {
            // Task exists in Task Scheduler with elevated DACL.
            return Some(true);
        }
        None
    }

    pub fn query_user_run(exe_path: &Path) -> Option<bool> {
        let val = reg_query_user_run_value()?;
        Some(text_contains_path(&val, exe_path))
    }

    pub fn query_status_uncached() -> AutostartStatus {
        let Ok(exe) = std::env::current_exe() else {
            return AutostartStatus::default();
        };
        if let Some(matches) = query_elevated_task(&exe) {
            return AutostartStatus {
                enabled: true,
                mode: AutostartMode::ElevatedTask,
                elevated: true,
                matches_current_exe: matches,
            };
        }
        if let Some(matches) = query_user_run(&exe) {
            return AutostartStatus {
                enabled: true,
                mode: AutostartMode::UserRun,
                elevated: false,
                matches_current_exe: matches,
            };
        }
        AutostartStatus::default()
    }

    pub fn remove_user_run() {
        reg_delete_user_run_value();
    }

    pub fn enable_user_run() -> Result<AutostartStatus, String> {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
        // Remove existing elevated task if we are elevated so login never spawns duplicates.
        if query_elevated_task(&exe).is_some() {
            if !is_process_elevated() {
                return Err("needs_elevation_to_remove_task".to_string());
            }
            delete_elevated_task()?;
        }
        let cmd_val = format_run_reg_value(&exe);
        reg_set_user_run_value(&cmd_val)?;
        Ok(store_cache(AutostartStatus {
            enabled: true,
            mode: AutostartMode::UserRun,
            elevated: false,
            matches_current_exe: true,
        }))
    }

    pub fn enable_elevated_task() -> Result<AutostartStatus, String> {
        if !is_process_elevated() {
            return Err("administrator privileges required to register elevated startup task".to_string());
        }
        let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
        let user_id = current_user_id();
        let xml = build_elevated_task_xml(&exe, user_id.as_deref());
        let xml_bytes = encode_utf16le_bom(&xml);

        let tmp_path =
            std::env::temp_dir().join(format!("relay_desktop_task_{}.xml", std::process::id()));
        std::fs::write(&tmp_path, &xml_bytes)
            .map_err(|e| format!("failed to write temporary task XML: {e}"))?;

        let out = Command::new("schtasks")
            .args([
                "/Create",
                "/TN",
                TASK_NAME,
                "/XML",
                &tmp_path.to_string_lossy(),
                "/F",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let _ = std::fs::remove_file(&tmp_path);

        let out = out.map_err(|e| format!("failed to invoke schtasks.exe: {e}"))?;
        if !out.status.success() {
            let err = decode_command_text(&out.stderr);
            let msg = if err.trim().is_empty() {
                decode_command_text(&out.stdout)
            } else {
                err
            };
            return Err(format!("schtasks /Create failed: {}", msg.trim()));
        }

        // Remove any HKCU\Run entry so login starts exactly one elevated host instance.
        remove_user_run();

        Ok(store_cache(AutostartStatus {
            enabled: true,
            mode: AutostartMode::ElevatedTask,
            elevated: true,
            matches_current_exe: true,
        }))
    }

    pub fn delete_elevated_task() -> Result<(), String> {
        let out = Command::new("schtasks")
            .args(["/Delete", "/TN", TASK_NAME, "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("failed to invoke schtasks.exe: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        let err = decode_command_text(&out.stderr);
        let lower = err.to_ascii_lowercase();
        if lower.contains("cannot find") || err.contains("找不到") {
            return Ok(());
        }
        Err(format!("schtasks /Delete failed: {}", err.trim()))
    }

    pub fn disable_all() -> Result<AutostartStatus, String> {
        remove_user_run();
        if let Ok(exe) = std::env::current_exe() {
            if query_elevated_task(&exe).is_some() {
                if !is_process_elevated() {
                    return Err("needs_elevation_to_remove_task".to_string());
                }
                delete_elevated_task()?;
            }
        }
        Ok(store_cache(AutostartStatus::default()))
    }

    /// If an auto-start entry already exists pointing to an older executable path, transparently
    /// update it to the current path when permitted (zero UAC for `HKCU\Run`).
    pub fn sync_autostart_if_moved() {
        let st = query_status_uncached();
        if st.mode == AutostartMode::UserRun && !st.matches_current_exe {
            let _ = enable_user_run();
        } else if is_process_elevated()
            && st.mode == AutostartMode::ElevatedTask
            && !st.matches_current_exe
        {
            let _ = enable_elevated_task();
        } else {
            store_cache(st);
        }
    }

    /// Backwards-compatible alias for [`sync_autostart_if_moved`].
    pub fn sync_if_elevated_and_moved() {
        sync_autostart_if_moved();
    }

    /// Launches the current executable via standard Windows UAC (`runas` verb) with extra CLI args,
    /// stripping transient auto-start flags from the inherited argument list.
    pub fn relaunch_elevated_with_args(extra_args: &[&str], force_minimized: Option<bool>) -> Result<(), String> {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
        let verb: Vec<u16> = "runas\0".encode_utf16().collect();
        let file: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();

        let mut args: Vec<String> = Vec::new();
        for a in std::env::args().skip(1) {
            if matches!(
                a.as_str(),
                "--install-elevated-autostart"
                    | "--remove-autostart-only"
                    | "--switch-user-autostart-only"
                    | "--minimized"
            ) {
                continue;
            }
            args.push(a);
        }
        let had_minimized = std::env::args().skip(1).any(|a| a == "--minimized");
        let want_minimized = force_minimized.unwrap_or(had_minimized);
        if want_minimized {
            args.push("--minimized".to_string());
        }
        for extra in extra_args {
            args.push((*extra).to_string());
        }

        let args_str = args
            .into_iter()
            .map(|a| {
                if a.contains(' ') || a.contains('\t') {
                    format!("\"{}\"", a.replace('"', "\\\""))
                } else {
                    a
                }
            })
            .collect::<Vec<_>>()
            .join(" ");

        let params: Vec<u16> = if args_str.is_empty() {
            vec![0]
        } else {
            args_str.encode_utf16().chain(Some(0)).collect()
        };

        let ret = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(file.as_ptr()),
                if args_str.is_empty() {
                    PCWSTR::null()
                } else {
                    PCWSTR(params.as_ptr())
                },
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        if (ret.0 as isize) <= 32 {
            return Err(format!(
                "UAC authorization cancelled or failed (code={})",
                ret.0 as isize
            ));
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod platform {
    use super::AutostartStatus;

    pub fn query_status_uncached() -> AutostartStatus {
        AutostartStatus::default()
    }
    pub fn enable_user_run() -> Result<AutostartStatus, String> {
        Err("auto-start is only supported on Windows".to_string())
    }
    pub fn enable_elevated_task() -> Result<AutostartStatus, String> {
        Err("auto-start is only supported on Windows".to_string())
    }
    pub fn disable_all() -> Result<AutostartStatus, String> {
        Err("auto-start is only supported on Windows".to_string())
    }
    pub fn sync_autostart_if_moved() {}
    pub fn sync_if_elevated_and_moved() {}
    pub fn relaunch_elevated_with_args(
        _extra_args: &[&str],
        _force_minimized: Option<bool>,
    ) -> Result<(), String> {
        Err("UAC elevation is only supported on Windows".to_string())
    }
}

pub use platform::{
    disable_all, enable_elevated_task, enable_user_run, query_status_uncached,
    relaunch_elevated_with_args, sync_autostart_if_moved, sync_if_elevated_and_moved,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn elevated_task_xml_escapes_special_chars_and_sets_highest_runlevel() {
        let exe = PathBuf::from(r"C:\Program Files\Relay & Desk\relay-host-app.exe");
        let xml = build_elevated_task_xml(&exe, Some(r"MYPC\Alice"));
        assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>"));
        assert!(xml.contains("<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<Arguments>--minimized</Arguments>"));
        assert!(xml.contains(r"C:\Program Files\Relay &amp; Desk\relay-host-app.exe"));
        assert!(xml.contains(r"<UserId>MYPC\Alice</UserId>"));

        let utf16 = encode_utf16le_bom(&xml);
        assert_eq!(&utf16[..2], &[0xFF, 0xFE]);
        assert_eq!(decode_command_text(&utf16), xml);
    }

    #[test]
    fn run_reg_value_quotes_executable_with_minimized_flag() {
        let exe = PathBuf::from(r"C:\Apps\Relay Desktop\relay-host-app.exe");
        assert_eq!(
            format_run_reg_value(&exe),
            r#""C:\Apps\Relay Desktop\relay-host-app.exe" --minimized"#
        );
    }
}
