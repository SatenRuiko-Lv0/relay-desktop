use std::path::PathBuf;

use clap::Parser;
use host_windows::config::{default_data_dir, init_dpi_awareness, DEFAULT_IPC_ADDR};

#[derive(Debug, Parser)]
#[command(name = "host-tray", about = "Thin Windows system tray shell for host-daemon")]
struct Args {
    /// Host daemon HTTP/IPC base URL
    #[arg(long, default_value_t = format!("http://{DEFAULT_IPC_ADDR}"))]
    ipc_url: String,

    /// Host data directory containing ipc_token (defaults to %LOCALAPPDATA%\\RustDeskP2P\\host)
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

fn main() -> anyhow::Result<()> {
    init_dpi_awareness();
    let args = Args::parse();
    let data_dir = args.data_dir.unwrap_or_else(default_data_dir);

    #[cfg(windows)]
    {
        win_tray::run_tray(&args.ipc_url, data_dir)
    }

    #[cfg(not(windows))]
    {
        let _ = (args.ipc_url, data_dir);
        anyhow::bail!("host-tray requires Windows");
    }
}

#[cfg(windows)]
mod win_tray {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::path::PathBuf;
    use std::sync::OnceLock;
    use std::time::Duration;

    use anyhow::Result;
    use host_windows::config::read_ipc_token;
    use host_windows::ipc::{split_http_response, IPC_TOKEN_HEADER};
    use serde_json::{json, Value};
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{
        ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
        NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
        DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, LoadIconW, MessageBoxW,
        PostQuitMessage, RegisterClassW, SetForegroundWindow, TrackPopupMenu, TranslateMessage,
        IDI_APPLICATION, MB_ICONINFORMATION, MB_OK, MF_STRING, MSG, SW_SHOWNORMAL, TPM_BOTTOMALIGN,
        TPM_LEFTALIGN, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_RBUTTONUP, WNDCLASSW,
    };

    const WM_TRAYICON: u32 = WM_APP + 1;
    const CMD_OPEN_WEBUI: usize = 1001;
    const CMD_CREATE_PAIR: usize = 1002;
    const CMD_TOGGLE_PRIVACY: usize = 1003;
    const CMD_EXIT_TRAY: usize = 1004;

    static IPC_URL: OnceLock<String> = OnceLock::new();
    static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

    fn current_ipc_token() -> Option<String> {
        DATA_DIR.get().and_then(|d| read_ipc_token(d))
    }

    fn http_sync(base_url: &str, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let trimmed = base_url.trim().trim_end_matches('/');
        let host_port = trimmed.strip_prefix("http://").unwrap_or(trimmed);
        let mut stream = TcpStream::connect(host_port)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        stream.set_write_timeout(Some(Duration::from_secs(3)))?;

        let body_bytes = match body {
            Some(v) => serde_json::to_vec(v)?,
            None => Vec::new(),
        };
        let token_hdr = current_ipc_token()
            .map(|t| format!("{IPC_TOKEN_HEADER}: {t}\r\n"))
            .unwrap_or_default();
        let req = if body.is_some() {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {host_port}\r\n{token_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body_bytes.len()
            )
        } else {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {host_port}\r\n{token_hdr}Connection: close\r\n\r\n"
            )
        };
        stream.write_all(req.as_bytes())?;
        if !body_bytes.is_empty() {
            stream.write_all(&body_bytes)?;
        }
        stream.flush()?;

        let mut raw = Vec::new();
        stream.take(16 * 1024 * 1024).read_to_end(&mut raw)?;
        let (_code, body_slice) = split_http_response(&raw)?;
        let v: Value = serde_json::from_slice(body_slice)?;
        Ok(v)
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAYICON => {
                if lparam.0 as u32 == WM_RBUTTONUP {
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    if let Ok(hmenu) = CreatePopupMenu() {
                        let _ = AppendMenuW(hmenu, MF_STRING, CMD_OPEN_WEBUI, w!("Open Host WebUI"));
                        let _ = AppendMenuW(
                            hmenu,
                            MF_STRING,
                            CMD_CREATE_PAIR,
                            w!("Create Pairing Code"),
                        );
                        let _ = AppendMenuW(
                            hmenu,
                            MF_STRING,
                            CMD_TOGGLE_PRIVACY,
                            w!("Toggle Privacy Screen"),
                        );
                        let _ = AppendMenuW(
                            hmenu,
                            MF_STRING,
                            CMD_EXIT_TRAY,
                            w!("Exit Tray (Keep Daemon Running)"),
                        );
                        let _ = SetForegroundWindow(hwnd);
                        let _ = TrackPopupMenu(
                            hmenu,
                            TPM_LEFTALIGN | TPM_BOTTOMALIGN,
                            pt.x,
                            pt.y,
                            None,
                            hwnd,
                            None,
                        );
                        let _ = DestroyMenu(hmenu);
                    }
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                let cmd = wparam.0 & 0xFFFF;
                let base = IPC_URL.get().map(String::as_str).unwrap_or("http://127.0.0.1:19850");
                match cmd {
                    CMD_OPEN_WEBUI => {
                        let open_url = match current_ipc_token() {
                            Some(tok) => format!("{base}/#token={tok}"),
                            None => format!("{base}/"),
                        };
                        let url_w = to_wide(&open_url);
                        let _ = ShellExecuteW(
                            Some(hwnd),
                            w!("open"),
                            PCWSTR(url_w.as_ptr()),
                            PCWSTR::null(),
                            PCWSTR::null(),
                            SW_SHOWNORMAL,
                        );
                    }
                    CMD_CREATE_PAIR => {
                        let text = match http_sync(base, "POST", "/host/pairing/create", Some(&json!({}))) {
                            Ok(v) if v["ok"].as_bool() == Some(true) => format!(
                                "Pairing Code: {}\n\nURI:\n{}",
                                v["pairing_code"].as_str().unwrap_or(""),
                                v["pair_uri"].as_str().unwrap_or("")
                            ),
                            Ok(v) => format!("Pairing failed: {v}"),
                            Err(e) => format!("Failed to reach host-daemon: {e}"),
                        };
                        let w_msg = to_wide(&text);
                        MessageBoxW(
                            Some(hwnd),
                            PCWSTR(w_msg.as_ptr()),
                            w!("Host Pairing"),
                            MB_OK | MB_ICONINFORMATION,
                        );
                    }
                    CMD_TOGGLE_PRIVACY => {
                        if let Ok(st) = http_sync(base, "GET", "/host/state", None) {
                            let cur = st["display_config"]["privacy_screen"]
                                .as_bool()
                                .unwrap_or(false);
                            let _ = http_sync(
                                base,
                                "POST",
                                "/host/display",
                                Some(&json!({ "privacy_screen": !cur })),
                            );
                        }
                    }
                    CMD_EXIT_TRAY => {
                        let _ = DestroyWindow(hwnd);
                    }
                    _ => {}
                }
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

    pub fn run_tray(ipc_url: &str, data_dir: PathBuf) -> Result<()> {
        let _ = IPC_URL.set(ipc_url.to_owned());
        let _ = DATA_DIR.set(data_dir);
        let _ = http_sync(
            ipc_url,
            "POST",
            "/host/ui/register",
            Some(&json!({ "pid": std::process::id() })),
        );

        unsafe {
            let hinst = GetModuleHandleW(None)?;
            let class_name = w!("HostWindowsTrayClass");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let hwnd = CreateWindowExW(
                Default::default(),
                class_name,
                w!("HostTray"),
                Default::default(),
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinst.into()),
                None,
            )?;

            let mut nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: 1,
                uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                uCallbackMessage: WM_TRAYICON,
                hIcon: LoadIconW(None, IDI_APPLICATION)?,
                ..Default::default()
            };
            let tip = "Remote Desktop Host Tray";
            for (i, ch) in tip.encode_utf16().enumerate().take(127) {
                nid.szTip[i] = ch;
            }
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
        Ok(())
    }
}
