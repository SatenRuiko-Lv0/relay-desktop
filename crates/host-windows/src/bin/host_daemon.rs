use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, ValueEnum};
use core_transport::TransportMode;
use host_windows::config::{
    default_data_dir, init_dpi_awareness, CaptureMode, EncoderPreference, HostConfig, InputMode,
    DEFAULT_IPC_ADDR,
};
use host_windows::HostRuntime;
use tracing::info;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliCaptureMode {
    Auto,
    Dxgi,
    Wgc,
    Mock,
}

impl From<CliCaptureMode> for CaptureMode {
    fn from(v: CliCaptureMode) -> Self {
        match v {
            CliCaptureMode::Auto => Self::Auto,
            CliCaptureMode::Dxgi => Self::Dxgi,
            CliCaptureMode::Wgc => Self::Wgc,
            CliCaptureMode::Mock => Self::Mock,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliEncoderPref {
    Auto,
    Software,
    Hardware,
}

impl From<CliEncoderPref> for EncoderPreference {
    fn from(v: CliEncoderPref) -> Self {
        match v {
            CliEncoderPref::Auto => Self::Auto,
            CliEncoderPref::Software => Self::Software,
            CliEncoderPref::Hardware => Self::Hardware,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliInputMode {
    Auto,
    Real,
    DryRun,
}

impl From<CliInputMode> for InputMode {
    fn from(v: CliInputMode) -> Self {
        match v {
            CliInputMode::Auto => Self::Auto,
            CliInputMode::Real => Self::Real,
            CliInputMode::DryRun => Self::DryRun,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliTransportMode {
    Tcp,
    Auto,
    Wss,
    Quic,
}

impl From<CliTransportMode> for TransportMode {
    fn from(v: CliTransportMode) -> Self {
        match v {
            CliTransportMode::Tcp => Self::TcpRelay,
            CliTransportMode::Auto => Self::Auto,
            CliTransportMode::Wss => Self::ForceWss,
            CliTransportMode::Quic => Self::ForceQuic,
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "host-daemon", about = "Headless Windows remote desktop host daemon")]
struct Args {
    /// Localhost HTTP/IPC listen address
    #[arg(long, default_value = DEFAULT_IPC_ADDR)]
    ipc_listen: SocketAddr,

    /// Relay endpoint config URI (`rp-cfg://v1/...`) or path to config file
    #[arg(long)]
    relay_cfg: Option<String>,

    /// Persistent data directory for host identity and trusted devices
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Use animated color-bar MockCapturer instead of live desktop capture
    #[arg(long, default_value_t = false)]
    mock_capture: bool,

    /// Start MockCapturer in static-frame mode (for static-frame skip testing)
    #[arg(long, default_value_t = false)]
    static_capture: bool,

    /// Screen capture backend selection
    #[arg(long, value_enum, default_value_t = CliCaptureMode::Auto)]
    capture_mode: CliCaptureMode,

    /// H.264 encoder backend preference
    #[arg(long, value_enum, default_value_t = CliEncoderPref::Auto)]
    encoder: CliEncoderPref,

    /// Input injection mode (`auto` defaults to dry-run when `--mock-capture` is enabled)
    #[arg(long, value_enum, default_value_t = CliInputMode::Auto)]
    input_mode: CliInputMode,

    /// Shorthand to force dry-run input mode (never calls OS SendInput)
    #[arg(long, default_value_t = false)]
    dry_run_input: bool,

    /// Transport mode (`tcp`, `auto`, `wss`, or `quic`)
    #[arg(long, value_enum, default_value_t = CliTransportMode::Tcp)]
    transport_mode: CliTransportMode,

    /// Enable direct LAN probe and offload
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    lan_probe: bool,

    /// Optional local bind address for direct LAN Media probe/listener
    #[arg(long)]
    lan_listen: Option<SocketAddr>,

    /// Include loopback address in LAN candidates (for local testing)
    #[arg(long, default_value_t = false)]
    lan_include_loopback: bool,

    /// Target width (used in mock-capture mode or initial display config)
    #[arg(long, default_value_t = 1280)]
    width: u16,

    /// Target height (used in mock-capture mode or initial display config)
    #[arg(long, default_value_t = 720)]
    height: u16,

    /// Target capture/encode FPS
    #[arg(long, default_value_t = 60)]
    fps: u8,
}

#[tokio::main]
async fn main() -> Result<()> {
    init_dpi_awareness();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let input_mode = if args.dry_run_input {
        InputMode::DryRun
    } else {
        args.input_mode.into()
    };

    let cfg = HostConfig {
        ipc_listen: args.ipc_listen,
        relay_cfg: args.relay_cfg,
        data_dir: args.data_dir.unwrap_or_else(default_data_dir),
        mock_capture: args.mock_capture,
        static_capture: args.static_capture,
        capture_mode: args.capture_mode.into(),
        encoder_preference: args.encoder.into(),
        input_mode,
        transport_mode: args.transport_mode.into(),
        lan_probe: args.lan_probe,
        lan_listen: args.lan_listen,
        lan_include_loopback: args.lan_include_loopback,
        width: args.width,
        height: args.height,
        fps: args.fps,
        ui_shell_alive_init: true,
        allow_empty_token_for_test: false,
        ..HostConfig::default()
    };

    let runtime = HostRuntime::start(cfg).await?;
    info!(
        room_id = %runtime.room_id(),
        ipc = %runtime.ipc_addr(),
        mock_capture = args.mock_capture,
        "host-daemon listening"
    );

    tokio::signal::ctrl_c().await?;
    info!("host-daemon shutting down...");
    runtime.shutdown().await;
    Ok(())
}
