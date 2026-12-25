#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;

use clap::Parser;
use host_windows::config::init_dpi_awareness;

#[derive(Debug, Parser)]
#[command(
    name = "relay-host-app",
    about = "Relay Desktop — Native Windows Remote Host Desktop Application"
)]
struct Args {
    /// Optional initial VPS rp-cfg://v1/... URI or config file path (saved into host_settings.json)
    #[arg(long)]
    relay_cfg: Option<String>,

    /// Optional persistent data directory (defaults to %LOCALAPPDATA%\\RustDeskP2P\\host)
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Optional localhost IPC listen address (defaults to 127.0.0.1:19850)
    #[arg(long)]
    ipc_listen: Option<std::net::SocketAddr>,

    /// Start hidden in the Windows system tray
    #[arg(long, default_value_t = false)]
    minimized: bool,

    /// Internal cleanup helper: remove startup entry and exit
    #[arg(long, default_value_t = false, hide = true)]
    remove_autostart_only: bool,

    /// Internal cleanup helper: switch startup entry to HKCU\\Run and exit
    #[arg(long, default_value_t = false, hide = true)]
    switch_user_autostart_only: bool,

    /// Windows Service entrypoint (LocalSystem enhancement service for lock-screen unlock & UIPI)
    #[arg(long, default_value_t = false, hide = true)]
    service: bool,

    /// Elevated one-time CLI helper: install and start RelayDesktopService
    #[arg(long, default_value_t = false, hide = true)]
    install_service: bool,

    /// Elevated one-time CLI helper: stop and uninstall RelayDesktopService
    #[arg(long, default_value_t = false, hide = true)]
    uninstall_service: bool,

    /// Internal SYSTEM worker launched on winsta0\\Winlogon for one-tap unlock
    #[arg(long, default_value_t = false, hide = true)]
    unlock_winlogon_worker: bool,

    /// Internal SYSTEM worker launched on winsta0\\Default for UIPI-free elevated window control
    #[arg(long, default_value_t = false, hide = true)]
    uipi_input_worker: bool,

    /// Internal SYSTEM worker launched strictly on winsta0\\Winlogon for manual lock-screen input
    #[arg(long, default_value_t = false, hide = true)]
    winlogon_input_worker: bool,

    /// Internal SYSTEM worker launched strictly on winsta0\\Winlogon for live lock-screen capture
    #[arg(long, default_value_t = false, hide = true)]
    winlogon_capture_worker: bool,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    if args.service {
        host_windows::system_ops::run_windows_service().map_err(|e| anyhow::anyhow!(e))?;
        return Ok(());
    }
    if args.install_service {
        host_windows::system_ops::run_install_service_cli().map_err(|e| anyhow::anyhow!(e))?;
        return Ok(());
    }
    if args.uninstall_service {
        host_windows::system_ops::run_uninstall_service_cli().map_err(|e| anyhow::anyhow!(e))?;
        return Ok(());
    }
    if args.unlock_winlogon_worker {
        init_dpi_awareness();
        host_windows::system_ops::run_unlock_winlogon_worker().map_err(|e| anyhow::anyhow!(e))?;
        return Ok(());
    }
    if args.uipi_input_worker {
        init_dpi_awareness();
        host_windows::system_ops::run_uipi_input_worker().map_err(|e| anyhow::anyhow!(e))?;
        return Ok(());
    }
    if args.winlogon_input_worker {
        init_dpi_awareness();
        host_windows::system_ops::run_winlogon_input_worker().map_err(|e| anyhow::anyhow!(e))?;
        return Ok(());
    }
    if args.winlogon_capture_worker {
        init_dpi_awareness();
        host_windows::winlogon_capture::run_winlogon_capture_worker()
            .map_err(|e| anyhow::anyhow!(e))?;
        return Ok(());
    }
    init_dpi_awareness();

    #[cfg(windows)]
    {
        win_app::run(args)
    }

    #[cfg(not(windows))]
    {
        let _ = args;
        anyhow::bail!("relay-host-app requires Windows");
    }
}

#[cfg(windows)]
mod win_app {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::Command;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    use anyhow::Result;
    use core_client::validate_endpoint_config;
    use host_windows::autostart;
    use host_windows::config::{
        default_data_dir, load_relay_endpoint, read_ipc_token, HostConfig, HostSettings,
        DEFAULT_IPC_ADDR,
    };
    use host_windows::control::is_process_elevated;
    use host_windows::ipc::{split_http_response, IPC_TOKEN_HEADER};
    use host_windows::HostRuntime;
    use serde_json::{json, Value};
    use tao::dpi::LogicalSize;
    use tao::event::{Event, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
    use tao::window::{Icon as TaoIcon, WindowBuilder};
    use tokio::sync::watch;
    use tracing::{info, warn};
    use tracing_subscriber::EnvFilter;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GetCursorPos, GetMessageW, LoadIconW, PostMessageW, PostQuitMessage,
        RegisterClassW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, IDI_APPLICATION,
        MF_CHECKED, MF_SEPARATOR, MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN, WM_APP, WM_CLOSE,
        WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WNDCLASSW,
    };
    use wry::{WebContext, WebViewBuilder};

    use crate::Args;

    #[derive(Debug, Clone)]
    enum AppEvent {
        ShowWindow,
        RuntimeReady(SocketAddr, String),
        Quit,
    }

    const EMBEDDED_WINDOW_ICON_RGBA: &[u8] = include_bytes!("../../assets/window_icon_64.rgba");
    // Win32 MAKEINTRESOURCEW(1): integer resource ID for `1 ICON` embedded by build.rs.
    #[allow(clippy::manual_dangling_ptr)]
    const EMBEDDED_ICON_RES_ID: PCWSTR = PCWSTR(1 as *const u16);

    fn load_window_icon() -> Option<TaoIcon> {
        TaoIcon::from_rgba(EMBEDDED_WINDOW_ICON_RGBA.to_vec(), 64, 64).ok()
    }

    const WM_TRAYICON: u32 = WM_APP + 10;
    const CMD_SHOW_WINDOW: usize = 2001;
    const CMD_TOGGLE_PRIVACY: usize = 2002;
    const CMD_TOGGLE_AUTOSTART: usize = 2005;
    const CMD_QUIT: usize = 2004;

    struct TrayGlobals {
        proxy: EventLoopProxy<AppEvent>,
        ipc_addr: Arc<Mutex<Option<SocketAddr>>>,
        ipc_token: Arc<Mutex<Option<String>>>,
    }

    static TRAY_GLOBALS: OnceLock<TrayGlobals> = OnceLock::new();

    fn http_sync_timeout(
        addr: SocketAddr,
        method: &str,
        path: &str,
        body: Option<&Value>,
        token: Option<&str>,
        connect_timeout: Duration,
    ) -> Result<Value> {
        let mut stream = TcpStream::connect_timeout(&addr, connect_timeout)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        stream.set_write_timeout(Some(Duration::from_secs(3)))?;
        let body_bytes = match body {
            Some(v) => serde_json::to_vec(v)?,
            None => Vec::new(),
        };
        let token_hdr = token
            .filter(|t| !t.is_empty())
            .map(|t| format!("{IPC_TOKEN_HEADER}: {t}\r\n"))
            .unwrap_or_default();
        let req = if body.is_some() {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{token_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body_bytes.len()
            )
        } else {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{token_hdr}Connection: close\r\n\r\n"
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

    fn http_sync(
        addr: SocketAddr,
        method: &str,
        path: &str,
        body: Option<&Value>,
        token: Option<&str>,
    ) -> Result<Value> {
        http_sync_timeout(addr, method, path, body, token, Duration::from_secs(2))
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAYICON => {
                let mouse_msg = (lparam.0 & 0xFFFF) as u32;
                if mouse_msg == WM_LBUTTONUP || mouse_msg == WM_LBUTTONDBLCLK {
                    if let Some(g) = TRAY_GLOBALS.get() {
                        let _ = g.proxy.send_event(AppEvent::ShowWindow);
                    }
                } else if mouse_msg == WM_RBUTTONUP {
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    if let Ok(hmenu) = CreatePopupMenu() {
                        let _ = AppendMenuW(hmenu, MF_STRING, CMD_SHOW_WINDOW, w!("打开 Relay Desktop"));
                        let _ = AppendMenuW(hmenu, MF_STRING, CMD_TOGGLE_PRIVACY, w!("切换防窥黑屏"));
                        let auto_st = autostart::cached_status();
                        let auto_flags = if auto_st.enabled {
                            MF_STRING | MF_CHECKED
                        } else {
                            MF_STRING
                        };
                        let auto_label = w!("开机自启动");
                        let _ = AppendMenuW(hmenu, auto_flags, CMD_TOGGLE_AUTOSTART, auto_label);
                        let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
                        let _ = AppendMenuW(hmenu, MF_STRING, CMD_QUIT, w!("退出程序"));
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
                if let Some(g) = TRAY_GLOBALS.get() {
                    let maybe_addr = *g.ipc_addr.lock().unwrap_or_else(|e| e.into_inner());
                    let maybe_token = g.ipc_token.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    match cmd {
                        CMD_SHOW_WINDOW => {
                            let _ = g.proxy.send_event(AppEvent::ShowWindow);
                        }
                        CMD_TOGGLE_PRIVACY => {
                            if let Some(addr) = maybe_addr {
                                std::thread::spawn(move || {
                                    let tok = maybe_token.as_deref();
                                    if let Ok(st) = http_sync(addr, "GET", "/host/state", None, tok) {
                                        let cur = st["display_config"]["privacy_screen"]
                                            .as_bool()
                                            .unwrap_or(false);
                                        let _ = http_sync(
                                            addr,
                                            "POST",
                                            "/host/display",
                                            Some(&json!({ "privacy_screen": !cur })),
                                            tok,
                                        );
                                    }
                                });
                            }
                        }
                        CMD_TOGGLE_AUTOSTART => {
                            if let Some(addr) = maybe_addr {
                                std::thread::spawn(move || {
                                    let tok = maybe_token.as_deref();
                                    let cur = autostart::refresh_status();
                                    let payload = json!({
                                        "enabled": !cur.enabled,
                                        "elevated": false,
                                        "minimized": true
                                    });
                                    let _ = http_sync(
                                        addr,
                                        "POST",
                                        "/host/autostart",
                                        Some(&payload),
                                        tok,
                                    );
                                });
                            }
                        }
                        CMD_QUIT => {
                            let _ = g.proxy.send_event(AppEvent::Quit);
                        }
                        _ => {}
                    }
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

    fn spawn_tray_thread(
        proxy: EventLoopProxy<AppEvent>,
        ipc_addr: Arc<Mutex<Option<SocketAddr>>>,
        ipc_token: Arc<Mutex<Option<String>>>,
    ) -> Arc<Mutex<Option<isize>>> {
        let _ = TRAY_GLOBALS.set(TrayGlobals {
            proxy,
            ipc_addr,
            ipc_token,
        });
        let hwnd_slot = Arc::new(Mutex::new(None::<isize>));
        let slot_clone = Arc::clone(&hwnd_slot);

        std::thread::Builder::new()
            .name("relay-tray".into())
            .spawn(move || unsafe {
                let Ok(hinst) = GetModuleHandleW(None) else {
                    return;
                };
                let class_name = w!("RelayDesktopHostAppTrayClass");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(tray_wnd_proc),
                    hInstance: hinst.into(),
                    lpszClassName: class_name,
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

                let Ok(hwnd) = CreateWindowExW(
                    Default::default(),
                    class_name,
                    w!("RelayDesktopTray"),
                    Default::default(),
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                ) else {
                    return;
                };
                *slot_clone.lock().unwrap_or_else(|e| e.into_inner()) = Some(hwnd.0 as isize);

                let mut nid = NOTIFYICONDATAW {
                    cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: hwnd,
                    uID: 1,
                    uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                    uCallbackMessage: WM_TRAYICON,
                    hIcon: LoadIconW(Some(hinst.into()), EMBEDDED_ICON_RES_ID)
                        .or_else(|_| LoadIconW(None, IDI_APPLICATION))
                        .unwrap_or_default(),
                    ..Default::default()
                };
                let tip = "Relay Desktop — 个人私有远程主机";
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
            })
            .ok();

        hwnd_slot
    }

    async fn start_runtime_with_retry(
        data_dir: &Path,
        preferred_ipc: SocketAddr,
    ) -> Result<HostRuntime> {
        let settings = HostSettings::load(data_dir);
        let transport_mode = if settings
            .relay_transport_mode
            .trim()
            .eq_ignore_ascii_case("udp")
        {
            core_transport::TransportMode::NoiseUdp
        } else {
            core_transport::TransportMode::Auto
        };
        let mut cfg = HostConfig {
            ipc_listen: preferred_ipc,
            relay_cfg: settings.relay_cfg_uri.clone(),
            data_dir: data_dir.to_path_buf(),
            host_name: settings.host_name.clone(),
            fps: settings.fps,
            allow_vps_key_connect: settings.allow_vps_key_connect,
            lan_probe: settings.lan_probe,
            fec_mode: settings.fec_mode,
            transport_mode,
            ..HostConfig::default()
        };

        // Retry preferred IPC address briefly so UAC-elevated relaunch seamlessly inherits port 19850.
        for attempt in 0..15 {
            match HostRuntime::start(cfg.clone()).await {
                Ok(rt) => return Ok(rt),
                Err(err) => {
                    if attempt < 14 {
                        tokio::time::sleep(Duration::from_millis(180)).await;
                    } else {
                        warn!(%err, "preferred IPC port busy; falling back to ephemeral port");
                        cfg.ipc_listen = SocketAddr::from(([127, 0, 0, 1], 0));
                        return Ok(HostRuntime::start(cfg).await?);
                    }
                }
            }
        }
        unreachable!()
    }

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const LAN_FIREWALL_RULE_NAME: &str = "Relay Desktop LAN";

    /// Ensures Windows Defender Firewall permits inbound local-subnet UDP packets to the running
    /// `relay-host-app.exe` so same-Wi-Fi phones can establish direct LAN QUIC connections.
    fn ensure_lan_firewall_rule() {
        if !is_process_elevated() {
            return;
        }
        let Ok(exe_path) = std::env::current_exe() else {
            return;
        };
        let exe_str = exe_path.to_string_lossy();
        let netsh_exe = host_windows::system_ops::system_exe_path("netsh.exe");
        let show_out = Command::new(&netsh_exe)
            .args([
                "advfirewall",
                "firewall",
                "show",
                "rule",
                &format!("name={LAN_FIREWALL_RULE_NAME}"),
                "verbose",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let already_matches = show_out.as_ref().is_ok_and(|out| {
            if !out.status.success() {
                return false;
            }
            let stdout = autostart::decode_command_text(&out.stdout);
            stdout.contains(exe_str.as_ref()) && stdout.to_ascii_lowercase().contains("localsubnet")
        });
        if already_matches {
            return;
        }
        let _ = Command::new(&netsh_exe)
            .args([
                "advfirewall",
                "firewall",
                "delete",
                "rule",
                &format!("name={LAN_FIREWALL_RULE_NAME}"),
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match Command::new(&netsh_exe)
            .args([
                "advfirewall",
                "firewall",
                "add",
                "rule",
                &format!("name={LAN_FIREWALL_RULE_NAME}"),
                "dir=in",
                "action=allow",
                &format!("program={exe_str}"),
                "enable=yes",
                "profile=any",
                "protocol=UDP",
                "remoteip=localsubnet",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            Ok(out) if out.status.success() => {
                info!(exe = %exe_str, "installed Windows Firewall localsubnet UDP rule for LAN direct");
            }
            Ok(out) => {
                warn!(code = ?out.status.code(), "failed to install Windows Firewall LAN rule");
            }
            Err(err) => {
                warn!(%err, "failed to invoke netsh for LAN firewall rule");
            }
        }
    }

    pub fn run(args: Args) -> Result<()> {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
            )
            .try_init();

        if args.remove_autostart_only {
            let _ = autostart::disable_all();
            return Ok(());
        }
        if args.switch_user_autostart_only {
            let _ = autostart::enable_user_run();
            return Ok(());
        }

        let data_dir = args.data_dir.unwrap_or_else(default_data_dir);
        let target_ipc: SocketAddr = args
            .ipc_listen
            .unwrap_or_else(|| {
                DEFAULT_IPC_ADDR
                    .parse()
                    .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], 19850)))
            });

        // Single-instance handoff: if this host IPC endpoint is already active, apply any passed
        // `--relay-cfg`, surface the existing window (unless `--minimized`), and exit cleanly.
        if http_sync_timeout(
            target_ipc,
            "GET",
            "/health",
            None,
            None,
            Duration::from_millis(350),
        )
        .is_ok_and(|v| v["ok"].as_bool() == Some(true))
        {
            let existing_token = read_ipc_token(&data_dir);
            if let Some(ref cli_relay) = args.relay_cfg {
                if let Ok(ep) = load_relay_endpoint(cli_relay) {
                    if validate_endpoint_config(&ep, false).is_ok() {
                        if let Ok(uri) = ep.to_uri() {
                            let _ = http_sync(
                                target_ipc,
                                "POST",
                                "/host/config",
                                Some(&json!({ "relay_cfg_uri": uri })),
                                existing_token.as_deref(),
                            );
                        }
                    }
                }
            }
            if !args.minimized {
                let _ = http_sync(
                    target_ipc,
                    "POST",
                    "/host/show",
                    Some(&json!({})),
                    existing_token.as_deref(),
                );
            }
            return Ok(());
        }

        std::thread::Builder::new()
            .name("relay-fw-init".into())
            .spawn(move || {
                ensure_lan_firewall_rule();
                autostart::sync_autostart_if_moved();
            })
            .ok();

        let _ = std::fs::create_dir_all(&data_dir);

        // If user launched with `--relay-cfg <uri-or-file>`, validate & persist canonical URI once.
        if let Some(ref cli_relay) = args.relay_cfg {
            if let Ok(ep) = load_relay_endpoint(cli_relay) {
                if validate_endpoint_config(&ep, false).is_ok() {
                    if let Ok(uri) = ep.to_uri() {
                        let mut settings = HostSettings::load(&data_dir);
                        settings.relay_cfg_uri = Some(uri);
                        let _ = settings.save(&data_dir);
                    }
                }
            }
        }

        let event_loop = EventLoopBuilder::<AppEvent>::with_user_event().build();
        let proxy = event_loop.create_proxy();

        let ipc_addr_shared: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
        let ipc_token_shared: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let tray_hwnd = spawn_tray_thread(
            proxy.clone(),
            Arc::clone(&ipc_addr_shared),
            Arc::clone(&ipc_token_shared),
        );

        let (quit_tx, mut quit_rx) = watch::channel(false);
        let bg_proxy = proxy.clone();
        let bg_ipc = Arc::clone(&ipc_addr_shared);
        let bg_token = Arc::clone(&ipc_token_shared);
        let bg_data_dir = data_dir.clone();

        let runtime_thread = std::thread::Builder::new()
            .name("relay-host-runtime".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("tokio runtime");
                rt.block_on(async move {
                    let mut preferred_ipc: SocketAddr = target_ipc;
                    loop {
                        if *quit_rx.borrow() {
                            break;
                        }
                        let host_rt = match start_runtime_with_retry(&bg_data_dir, preferred_ipc).await {
                            Ok(r) => r,
                            Err(err) => {
                                warn!(%err, "failed to start host runtime; retrying");
                                tokio::time::sleep(Duration::from_secs(1)).await;
                                continue;
                            }
                        };
                        let bound = host_rt.ipc_addr();
                        let token = host_rt.ipc_token().to_owned();
                        preferred_ipc = bound;
                        *bg_ipc.lock().unwrap_or_else(|e| e.into_inner()) = Some(bound);
                        *bg_token.lock().unwrap_or_else(|e| e.into_inner()) = Some(token.clone());
                        info!(ipc = %bound, room_id = %host_rt.room_id(), "relay-host-app runtime ready");
                        let _ = bg_proxy.send_event(AppEvent::RuntimeReady(bound, token));

                        let restart_notify = host_rt.restart_notifier();
                        let exit_notify = host_rt.exit_notifier();
                        let show_notify = host_rt.show_notifier();

                        let action = loop {
                            tokio::select! {
                                biased;
                                _ = quit_rx.changed() => break 0u8,
                                _ = exit_notify.notified() => break 1u8,
                                _ = restart_notify.notified() => break 2u8,
                                _ = show_notify.notified() => {
                                    let _ = bg_proxy.send_event(AppEvent::ShowWindow);
                                }
                            }
                        };

                        host_rt.shutdown().await;
                        match action {
                            0 => {
                                host_windows::system_ops::flush_uipi_input_queue(
                                    Duration::from_millis(250),
                                );
                                break;
                            }
                            1 => {
                                host_windows::system_ops::flush_uipi_input_queue(
                                    Duration::from_millis(250),
                                );
                                let _ = bg_proxy.send_event(AppEvent::Quit);
                                break;
                            }
                            _ => {
                                // Restarting cleanly with newly saved host_settings.json on same IPC port.
                                tokio::time::sleep(Duration::from_millis(80)).await;
                            }
                        }
                    }
                });
            })?;

        let mut win_builder = WindowBuilder::new()
            .with_title("Relay Desktop — Windows 主机端")
            .with_inner_size(LogicalSize::new(1000.0, 680.0))
            .with_min_inner_size(LogicalSize::new(820.0, 560.0))
            .with_visible(!args.minimized);
        if let Some(icon) = load_window_icon() {
            win_builder = win_builder.with_window_icon(Some(icon));
        }
        let window = win_builder.build(&event_loop)?;

        let mut web_ctx = WebContext::new(Some(data_dir.join("webview2")));
        let loading_html = r#"<!DOCTYPE html><html><body style="margin:0;height:100vh;display:grid;place-items:center;font-family:'Segoe UI',sans-serif;background:#0c0e14;color:#e2e8f0;"><div style="text-align:center;"><div style="font-size:20px;font-weight:700;">Relay Desktop</div><div style="margin-top:8px;opacity:0.7;font-size:13px;">正在启动本地主机服务...</div></div></body></html>"#;
        let webview = WebViewBuilder::with_web_context(&mut web_ctx)
            .with_html(loading_html)
            .with_devtools(cfg!(debug_assertions))
            .build(&window)?;

        let mut navigated_addr: Option<SocketAddr> = None;
        let mut runtime_thread_opt = Some(runtime_thread);

        event_loop.run(move |event, _, control_flow| {
            *control_flow = ControlFlow::Wait;
            match event {
                Event::UserEvent(AppEvent::RuntimeReady(addr, token)) => {
                    if navigated_addr != Some(addr) {
                        navigated_addr = Some(addr);
                        let url = format!("http://{addr}/app#token={token}");
                        let _ = webview.load_url(&url);
                    } else if let Ok(tok_json) = serde_json::to_string(&token) {
                        let js = format!(
                            "window.__setRelayToken && window.__setRelayToken({tok_json});"
                        );
                        let _ = webview.evaluate_script(&js);
                    }
                }
                Event::UserEvent(AppEvent::ShowWindow) => {
                    window.set_visible(true);
                    window.set_minimized(false);
                    window.set_focus();
                }
                Event::UserEvent(AppEvent::Quit) => {
                    let _ = quit_tx.send(true);
                    if let Some(raw_hwnd) = tray_hwnd
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    {
                        unsafe {
                            let _ = PostMessageW(
                                Some(HWND(raw_hwnd as *mut core::ffi::c_void)),
                                WM_CLOSE,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                    if let Some(handle) = runtime_thread_opt.take() {
                        let _ = handle.join();
                    }
                    *control_flow = ControlFlow::Exit;
                }
                Event::WindowEvent {
                    event: WindowEvent::CloseRequested,
                    ..
                } => {
                    // Hide to Windows system tray instead of killing the remote desktop host!
                    window.set_visible(false);
                }
                _ => {}
            }
        });
    }
}
