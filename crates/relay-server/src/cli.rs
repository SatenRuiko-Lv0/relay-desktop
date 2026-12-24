use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use core_proto::MAX_RELAY_TOKEN_LEN;
use qrcode::render::unicode;
use qrcode::QrCode;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::info;

use crate::admin::{call_remote_rotate_token, run_admin_server, AdminState};
use crate::cert::{
    build_quinn_server_config, build_rustls_server_config, generate_self_signed_cert,
    load_tls_identity,
};
use crate::config::{
    generate_hex_token_256, generate_room_id, write_file_atomic, RelayConfig, DEFAULT_WSS_PATH,
};
use crate::geo::{GeoAccessGuard, GeoPolicyMode};
use crate::hub::RelayHub;
use crate::quic::{
    bind_companion_ipv6_quic_endpoint_with_stun, bind_quic_endpoint_with_stun, run_quic_listener,
};
use crate::wss::run_wss_listener;

#[derive(Debug, Parser)]
#[command(name = "relay-server", version, about = "Zero-trust dual-stack WSS + QUIC relay server")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Initialize relay.toml, ECDSA P-256 TLS cert/key, relay_token, and print rp-cfg:// URI + QR
    Init(InitArgs),
    /// Run the WSS + QUIC + Admin HTTP relay server
    Run(RunArgs),
    /// Rotate relay_token on disk and immediately notify the running admin HTTP endpoint
    RotateToken(RotateTokenArgs),
}

#[derive(Debug, clap::Args)]
pub struct InitArgs {
    #[arg(long, default_value = "relay.toml")]
    pub out: PathBuf,
    #[arg(long, default_value = "0.0.0.0:9443")]
    pub listen: SocketAddr,
    #[arg(long)]
    pub quic_listen: Option<SocketAddr>,
    #[arg(long)]
    pub admin_listen: Option<SocketAddr>,
    #[arg(long)]
    pub public_host: Option<String>,
    #[arg(long)]
    pub san: Vec<String>,
    #[arg(long)]
    pub allow_insecure_local: bool,
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, clap::Args)]
pub struct RunArgs {
    #[arg(long, env = "RELAY_CONFIG", default_value = "relay.toml")]
    pub config: PathBuf,
    #[arg(long)]
    pub wss_listen: Option<SocketAddr>,
    #[arg(long)]
    pub quic_listen: Option<SocketAddr>,
    #[arg(long)]
    pub admin_listen: Option<SocketAddr>,
}

#[derive(Debug, clap::Args)]
pub struct RotateTokenArgs {
    #[arg(long, env = "RELAY_CONFIG", default_value = "relay.toml")]
    pub config: PathBuf,
    #[arg(long)]
    pub token: Option<String>,
    #[arg(long)]
    pub kick_existing: bool,
    #[arg(long)]
    pub admin_url: Option<String>,
}

pub fn render_qr_unicode(uri: &str) -> Result<String> {
    let code = QrCode::new(uri.as_bytes())
        .map_err(|e| anyhow::anyhow!("failed to encode URI as QR code: {e:?}"))?;
    Ok(code
        .render::<unicode::Dense1x2>()
        .dark_color(unicode::Dense1x2::Light)
        .light_color(unicode::Dense1x2::Dark)
        .quiet_zone(true)
        .build())
}

pub fn run_init(args: &InitArgs) -> Result<RelayConfig> {
    if args.out.exists() && !args.force {
        anyhow::bail!(
            "config file {} already exists (use --force to overwrite)",
            args.out.display()
        );
    }

    let wss_port = args.listen.port();
    let quic_listen = match args.quic_listen {
        Some(addr) => addr,
        None => {
            let quic_port = wss_port
                .checked_add(1)
                .context("listen port overflow deriving quic_listen")?;
            SocketAddr::new(args.listen.ip(), quic_port)
        }
    };
    let admin_listen = match args.admin_listen {
        Some(addr) => addr,
        None => {
            let admin_port = wss_port
                .checked_add(2)
                .context("listen port overflow deriving admin_listen")?;
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), admin_port)
        }
    };

    let public_host = match &args.public_host {
        Some(h) if !h.trim().is_empty() => h.trim().to_string(),
        _ => {
            if args.listen.ip().is_unspecified() {
                "127.0.0.1".to_string()
            } else {
                args.listen.ip().to_string()
            }
        }
    };

    let mut extra_sans = args.san.clone();
    extra_sans.push(public_host.clone());
    let cert = generate_self_signed_cert(&extra_sans)?;

    let out_dir = args
        .out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let cert_file_name = "relay.crt";
    let key_file_name = "relay.key";
    let cert_path = out_dir.join(cert_file_name);
    let key_path = out_dir.join(key_file_name);

    write_file_atomic(&cert_path, cert.cert_pem.as_bytes(), false)?;
    write_file_atomic(&key_path, cert.key_pem.as_bytes(), true)?;

    let cfg = RelayConfig {
        wss_listen: args.listen,
        quic_listen,
        admin_listen,
        public_host,
        wss_path: DEFAULT_WSS_PATH.to_string(),
        relay_token: generate_hex_token_256(),
        admin_secret: generate_hex_token_256(),
        cert_path: cert_file_name.to_string(),
        key_path: key_file_name.to_string(),
        tls_sha256_hex: hex::encode(cert.tls_sha256),
        allow_insecure_local: args.allow_insecure_local,
        allow_non_loopback_admin: false,
        default_room_id: generate_room_id(),
        geo_policy: GeoPolicyMode::Auto,
        geo_allow_cidrs: Vec::new(),
        cn_cidr_path: None,
    };

    cfg.write_atomic(&args.out)?;
    Ok(cfg)
}

pub async fn run_rotate_token(args: &RotateTokenArgs) -> Result<(RelayConfig, String, usize)> {
    let mut cfg = RelayConfig::load(&args.config)?;
    let new_token = match &args.token {
        Some(t) => {
            if t.is_empty() || t.len() > MAX_RELAY_TOKEN_LEN {
                anyhow::bail!(
                    "--token length {} must be in 1..={MAX_RELAY_TOKEN_LEN}",
                    t.len()
                );
            }
            t.clone()
        }
        None => generate_hex_token_256(),
    };

    cfg.relay_token = new_token.clone();
    cfg.write_atomic(&args.config)?;

    let explicit_admin = args.admin_url.is_some();
    let admin_url = args
        .admin_url
        .clone()
        .unwrap_or_else(|| format!("http://{}", cfg.admin_listen));

    let kicked = match call_remote_rotate_token(
        &admin_url,
        &cfg.admin_secret,
        Some(&new_token),
        args.kick_existing,
    )
    .await
    {
        Ok(resp) => resp.kicked_sessions,
        Err(err) => {
            if explicit_admin {
                return Err(err);
            }
            tracing::warn!(
                error = %err,
                "live relay-server admin endpoint unreachable; updated relay.toml on disk only"
            );
            0
        }
    };

    let uri = cfg.to_cfg_uri()?;
    Ok((cfg, uri, kicked))
}

/// Binds a companion IPv6-only (`IPV6_V6ONLY`) TCP listener on `[::]:port` when the primary
/// `wss_listen` bound wildcard IPv4 (`0.0.0.0:port`). Returns `None` gracefully on IPv4-only hosts.
fn bind_companion_ipv6_tcp_listener(port: u16) -> Option<TcpListener> {
    let v6_addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
    let sock = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP)).ok()?;
    if sock.set_only_v6(true).is_err() {
        return None;
    }
    let _ = sock.set_reuse_address(true);
    if sock.set_nonblocking(true).is_err() {
        return None;
    }
    if sock.bind(&v6_addr.into()).is_err() {
        return None;
    }
    if sock.listen(1024).is_err() {
        return None;
    }
    let std_listener: std::net::TcpListener = sock.into();
    TcpListener::from_std(std_listener).ok()
}

pub struct RunningRelay {
    pub wss_addr: SocketAddr,
    pub wss_v6_addr: Option<SocketAddr>,
    pub quic_addr: SocketAddr,
    pub quic_v6_addr: Option<SocketAddr>,
    pub admin_addr: SocketAddr,
    pub hub: std::sync::Arc<RelayHub>,
    pub shutdown_tx: watch::Sender<bool>,
    pub join_handle: tokio::task::JoinHandle<()>,
}

pub async fn start_relay_server(
    mut cfg: RelayConfig,
    config_path: Option<PathBuf>,
) -> Result<RunningRelay> {
    cfg.validate()?;
    let (cert_path, key_path) = match &config_path {
        Some(p) => cfg.resolve_cert_paths(p),
        None => (PathBuf::from(&cfg.cert_path), PathBuf::from(&cfg.key_path)),
    };

    let (wss_certs, wss_key, _) = load_tls_identity(&cert_path, &key_path)?;
    let (quic_certs, quic_key, _) = load_tls_identity(&cert_path, &key_path)?;

    let wss_tls = build_rustls_server_config(wss_certs, wss_key, vec![])?;
    let quic_cfg = build_quinn_server_config(quic_certs, quic_key)?;

    let shared_cfg = std::sync::Arc::new(std::sync::Mutex::new(cfg.clone()));
    let geo_guard = std::sync::Arc::new(
        GeoAccessGuard::from_config(&cfg, config_path.as_deref())?
            .with_persister(std::sync::Arc::clone(&shared_cfg), config_path.clone()),
    );
    let geo_status = geo_guard.status();

    let wss_listener = TcpListener::bind(cfg.wss_listen)
        .await
        .with_context(|| format!("failed to bind wss_listen {}", cfg.wss_listen))?;
    let wss_addr = wss_listener.local_addr()?;
    let wss_v6_listener = if wss_addr.is_ipv4() && wss_addr.ip().is_unspecified() {
        let v6 = bind_companion_ipv6_tcp_listener(wss_addr.port());
        if v6.is_none() {
            info!(
                port = wss_addr.port(),
                "companion IPv6 WSS/directory TCP socket unavailable on this host; continuing IPv4-only"
            );
        }
        v6
    } else {
        None
    };

    let quic_endpoint = bind_quic_endpoint_with_stun(
        quic_cfg.clone(),
        cfg.quic_listen,
        std::sync::Arc::clone(&geo_guard),
    )?;
    let quic_addr = quic_endpoint.local_addr()?;
    let quic_v6_endpoint = if quic_addr.is_ipv4() && quic_addr.ip().is_unspecified() {
        let v6 = bind_companion_ipv6_quic_endpoint_with_stun(
            quic_cfg,
            quic_addr.port(),
            std::sync::Arc::clone(&geo_guard),
        );
        if v6.is_none() {
            info!(
                port = quic_addr.port(),
                "companion IPv6 QUIC+STUN socket unavailable on this host; continuing IPv4-only"
            );
        }
        v6
    } else {
        None
    };

    let admin_listener = TcpListener::bind(cfg.admin_listen)
        .await
        .with_context(|| format!("failed to bind admin_listen {}", cfg.admin_listen))?;
    let admin_addr = admin_listener.local_addr()?;

    cfg.wss_listen = wss_addr;
    cfg.quic_listen = quic_addr;
    cfg.admin_listen = admin_addr;
    {
        let mut locked = shared_cfg.lock().unwrap();
        let persisted_policy = locked.geo_policy;
        *locked = cfg.clone();
        locked.geo_policy = persisted_policy;
    }

    let hub = RelayHub::with_geo_guard(cfg.relay_token.clone(), geo_guard);
    let admin_state = std::sync::Arc::new(AdminState {
        hub: std::sync::Arc::clone(&hub),
        config: shared_cfg,
        config_path,
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let wss_hub = std::sync::Arc::clone(&hub);
    let wss_path = cfg.wss_path.clone();
    let wss_rx = shutdown_rx.clone();
    let wss_tls_primary = std::sync::Arc::clone(&wss_tls);
    let wss_task = tokio::spawn(async move {
        if let Err(err) =
            run_wss_listener(wss_listener, wss_tls_primary, wss_hub, wss_path, wss_rx).await
        {
            tracing::error!(error = %err, "wss listener exited with error");
        }
    });

    let wss_v6_addr = wss_v6_listener.as_ref().and_then(|l| l.local_addr().ok());
    let wss_v6_task = wss_v6_listener.map(|listener| {
        let v6_hub = std::sync::Arc::clone(&hub);
        let v6_path = cfg.wss_path.clone();
        let v6_rx = shutdown_rx.clone();
        let v6_tls = std::sync::Arc::clone(&wss_tls);
        tokio::spawn(async move {
            if let Err(err) =
                run_wss_listener(listener, v6_tls, v6_hub, v6_path, v6_rx).await
            {
                tracing::error!(error = %err, "ipv6 wss/directory listener exited with error");
            }
        })
    });

    let quic_hub = std::sync::Arc::clone(&hub);
    let quic_rx = shutdown_rx.clone();
    let quic_task = tokio::spawn(async move {
        if let Err(err) = run_quic_listener(quic_endpoint, quic_hub, quic_rx).await {
            tracing::error!(error = %err, "quic listener exited with error");
        }
    });

    let quic_v6_addr = quic_v6_endpoint.as_ref().and_then(|ep| ep.local_addr().ok());
    let quic_v6_task = quic_v6_endpoint.map(|ep| {
        let v6_hub = std::sync::Arc::clone(&hub);
        let v6_rx = shutdown_rx.clone();
        tokio::spawn(async move {
            if let Err(err) = run_quic_listener(ep, v6_hub, v6_rx).await {
                tracing::error!(error = %err, "ipv6 quic listener exited with error");
            }
        })
    });

    let admin_rx = shutdown_rx;
    let admin_task = tokio::spawn(async move {
        if let Err(err) = run_admin_server(admin_listener, admin_state, admin_rx).await {
            tracing::error!(error = %err, "admin server exited with error");
        }
    });

    let join_handle = tokio::spawn(async move {
        let wss_v6_fut = async {
            if let Some(t) = wss_v6_task {
                let _ = t.await;
            }
        };
        let quic_v6_fut = async {
            if let Some(t) = quic_v6_task {
                let _ = t.await;
            }
        };
        let _ = tokio::join!(wss_task, wss_v6_fut, quic_task, quic_v6_fut, admin_task);
    });

    info!(
        wss = %wss_addr,
        wss_v6 = ?wss_v6_addr,
        quic = %quic_addr,
        quic_v6 = ?quic_v6_addr,
        admin = %admin_addr,
        vps_region = %geo_status.vps_region,
        geo_policy_configured = %geo_status.configured,
        geo_policy_effective = %geo_status.effective,
        cn_v4_ranges = geo_status.cn_v4_ranges,
        cn_v6_ranges = geo_status.cn_v6_ranges,
        "relay-server listening"
    );

    Ok(RunningRelay {
        wss_addr,
        wss_v6_addr,
        quic_addr,
        quic_v6_addr,
        admin_addr,
        hub,
        shutdown_tx,
        join_handle,
    })
}

pub async fn run_cli(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Init(args) => {
            let cfg = run_init(&args)?;
            let uri = cfg.to_cfg_uri()?;
            let qr = render_qr_unicode(&uri)?;
            println!("Initialized relay-server config: {}", args.out.display());
            println!("wss_listen:   {}", cfg.wss_listen);
            println!("quic_listen:  {}", cfg.quic_listen);
            println!("admin_listen: {}", cfg.admin_listen);
            println!("relay_token:  {}", cfg.relay_token);
            println!("tls_sha256:   {}", cfg.tls_sha256_hex);
            println!("default_room: {}", cfg.default_room_id);
            println!("cfg_uri:      {uri}");
            println!("\nQR Code:\n{qr}");
            println!("Linux VPS deploy script: scripts/deploy-relay-vps.sh");
        }
        Command::RotateToken(args) => {
            let (cfg, uri, kicked) = run_rotate_token(&args).await?;
            let qr = render_qr_unicode(&uri)?;
            println!("Rotated relay_token in {}", args.config.display());
            println!("relay_token:     {}", cfg.relay_token);
            println!("kicked_sessions: {kicked}");
            println!("cfg_uri:         {uri}");
            println!("\nQR Code:\n{qr}");
        }
        Command::Run(args) => {
            let mut cfg = RelayConfig::load(&args.config)?;
            if let Some(a) = args.wss_listen {
                cfg.wss_listen = a;
            }
            if let Some(a) = args.quic_listen {
                cfg.quic_listen = a;
            }
            if let Some(a) = args.admin_listen {
                cfg.admin_listen = a;
            }
            let running = start_relay_server(cfg, Some(args.config)).await?;
            match (running.wss_v6_addr, running.quic_v6_addr) {
                (Some(wv6), Some(qv6)) => println!(
                    "relay-server ready wss={} wss_v6={} quic={} quic_v6={} admin={}",
                    running.wss_addr, wv6, running.quic_addr, qv6, running.admin_addr
                ),
                (Some(wv6), None) => println!(
                    "relay-server ready wss={} wss_v6={} quic={} admin={}",
                    running.wss_addr, wv6, running.quic_addr, running.admin_addr
                ),
                (None, Some(qv6)) => println!(
                    "relay-server ready wss={} quic={} quic_v6={} admin={}",
                    running.wss_addr, running.quic_addr, qv6, running.admin_addr
                ),
                (None, None) => println!(
                    "relay-server ready wss={} quic={} admin={}",
                    running.wss_addr, running.quic_addr, running.admin_addr
                ),
            }
            tokio::signal::ctrl_c()
                .await
                .context("failed to listen for Ctrl+C")?;
            let _ = running.shutdown_tx.send(true);
            let _ = running.join_handle.await;
        }
    }
    Ok(())
}
