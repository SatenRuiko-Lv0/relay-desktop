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
use crate::geo::{detect_vps_region_async, GeoAccessGuard, GeoPolicyMode, VpsRegion};
use crate::hub::RelayHub;
use crate::noise_tcp::{
    bind_companion_ipv6_noise_tcp_listener, bind_noise_tcp_listener,
    run_noise_tcp_listener_with_shared,
};
use crate::noise_udp::{
    bind_companion_ipv6_noise_udp_socket, bind_noise_udp_socket,
    run_noise_udp_listener_with_shared, NoiseSharedState,
};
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
    /// Initialize relay.toml (single-port Noise-IKpsk2 UDP with --udp-only, or legacy TLS)
    Init(InitArgs),
    /// Run the single-port Noise-UDP (or legacy WSS + QUIC) + Admin HTTP relay server
    Run(RunArgs),
    /// Rotate relay_token on disk and immediately notify the running admin HTTP endpoint
    RotateToken(RotateTokenArgs),
    /// Print (and optionally migrate to single-port Noise-UDP) the decoupled rp-key://v1/... URI
    ShowKey(ShowKeyArgs),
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
    /// Initialize strictly as a single-port zero-certificate Noise-IKpsk2 true 0-RTT UDP relay
    #[arg(long)]
    pub udp_only: bool,
}

#[derive(Debug, clap::Args)]
pub struct ShowKeyArgs {
    #[arg(long, env = "RELAY_CONFIG", default_value = "relay.toml")]
    pub config: PathBuf,
    /// Upgrade an existing legacy relay.toml in place to single-port zero-cert Noise-UDP mode
    #[arg(long)]
    pub migrate_udp_only: bool,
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

    let (cert_path_str, key_path_str, tls_sha256_hex, noise_priv_hex, noise_pub_hex) =
        if args.udp_only {
            let (np, nq) = core_proto::generate_noise_static_keypair();
            (
                String::new(),
                String::new(),
                String::new(),
                Some(hex::encode(np)),
                Some(hex::encode(nq)),
            )
        } else {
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
            (
                cert_file_name.to_string(),
                key_file_name.to_string(),
                hex::encode(cert.tls_sha256),
                None,
                None,
            )
        };

    let cfg = RelayConfig {
        wss_listen: args.listen,
        quic_listen,
        admin_listen,
        public_host,
        wss_path: DEFAULT_WSS_PATH.to_string(),
        relay_token: generate_hex_token_256(),
        admin_secret: generate_hex_token_256(),
        cert_path: cert_path_str,
        key_path: key_path_str,
        tls_sha256_hex,
        allow_insecure_local: args.allow_insecure_local,
        allow_non_loopback_admin: false,
        default_room_id: generate_room_id(),
        geo_policy: GeoPolicyMode::Auto,
        geo_allow_cidrs: Vec::new(),
        cn_cidr_path: None,
        noise_only: args.udp_only,
        noise_priv_hex,
        noise_pub_hex,
    };

    cfg.write_atomic(&args.out)?;
    Ok(cfg)
}

pub fn run_show_key(args: &ShowKeyArgs) -> Result<(RelayConfig, String, String)> {
    let mut cfg = RelayConfig::load(&args.config)?;
    let mut dirty = cfg.ensure_noise_keys()?;
    if args.migrate_udp_only && !cfg.noise_only {
        cfg.noise_only = true;
        dirty = true;
    }
    if dirty {
        cfg.write_atomic(&args.config)?;
    }
    let key_uri = cfg.to_key_uri()?;
    let udp_uri = cfg.to_endpoint_config()?.to_udp_uri()?;
    Ok((cfg, key_uri, udp_uri))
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

    let shared_cfg = std::sync::Arc::new(std::sync::Mutex::new(cfg.clone()));
    let cn_table = GeoAccessGuard::load_table_for_config(&cfg, config_path.as_deref())?;
    let (initial_region, dns_failed_auto) = if cfg.geo_policy == GeoPolicyMode::Auto {
        let mut resolved = None;
        for attempt in 0..3 {
            if let Some(region) = detect_vps_region_async(&cfg.public_host, &cn_table).await {
                resolved = Some(region);
                break;
            }
            if attempt < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
        match resolved {
            Some(r) => (r, false),
            None => {
                tracing::warn!(
                    public_host = %cfg.public_host,
                    "GeoIP auto mode failed to resolve public_host via DNS on startup; temporarily failing open (allow_all) and retrying every 30s in the background"
                );
                (VpsRegion::Local, true)
            }
        }
    } else {
        let region = detect_vps_region_async(&cfg.public_host, &cn_table)
            .await
            .unwrap_or(VpsRegion::Local);
        (region, false)
    };
    let geo_guard = std::sync::Arc::new(
        GeoAccessGuard::new(cfg.geo_policy, initial_region, cn_table, &cfg.geo_allow_cidrs)?
            .with_persister(std::sync::Arc::clone(&shared_cfg), config_path.clone()),
    );
    let geo_status = geo_guard.status();

    let spawn_geo_refresh = |guard: std::sync::Arc<GeoAccessGuard>,
                             public_host: String,
                             mut rx: watch::Receiver<bool>| {
        if dns_failed_auto {
            Some(tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
                interval.tick().await;
                loop {
                    tokio::select! {
                        biased;
                        res = rx.changed() => {
                            if res.is_err() || *rx.borrow() {
                                break;
                            }
                        }
                        _ = interval.tick() => {
                            if let Some(region) = detect_vps_region_async(&public_host, guard.table()).await {
                                guard.set_vps_region(region);
                                info!(
                                    public_host = %public_host,
                                    vps_region = %region,
                                    effective = %guard.effective_mode(),
                                    "GeoIP auto mode resolved public_host via background retry"
                                );
                                break;
                            }
                        }
                    }
                }
            }))
        } else {
            None
        }
    };

    if cfg.noise_only {
        if cfg.ensure_noise_keys()? {
            if let Some(ref p) = config_path {
                cfg.write_atomic(p)?;
            }
            shared_cfg.lock().unwrap().noise_priv_hex = cfg.noise_priv_hex.clone();
            shared_cfg.lock().unwrap().noise_pub_hex = cfg.noise_pub_hex.clone();
        }
        let (server_priv, server_pub) = cfg.noise_keypair()?;
        let udp_sock = bind_noise_udp_socket(cfg.quic_listen)?;
        let udp_addr = udp_sock.local_addr()?;
        let udp_v6_sock = if udp_addr.is_ipv4() && udp_addr.ip().is_unspecified() {
            let v6 = bind_companion_ipv6_noise_udp_socket(udp_addr.port());
            if v6.is_none() {
                info!(
                    port = udp_addr.port(),
                    "companion IPv6 Noise-UDP socket unavailable on this host; continuing IPv4-only"
                );
            }
            v6
        } else {
            None
        };
        let udp_v6_addr = udp_v6_sock.as_ref().and_then(|s| s.local_addr().ok());

        let tcp_bind_addr = SocketAddr::new(cfg.quic_listen.ip(), udp_addr.port());
        let tcp_listener = bind_noise_tcp_listener(tcp_bind_addr)?;
        let tcp_addr = tcp_listener.local_addr()?;
        let tcp_v6_listener = if tcp_addr.is_ipv4() && tcp_addr.ip().is_unspecified() {
            let v6 = bind_companion_ipv6_noise_tcp_listener(tcp_addr.port());
            if v6.is_none() {
                info!(
                    port = tcp_addr.port(),
                    "companion IPv6 Noise-TCP socket unavailable on this host; continuing IPv4-only"
                );
            }
            v6
        } else {
            None
        };
        let tcp_v6_addr = tcp_v6_listener.as_ref().and_then(|s| s.local_addr().ok());

        let admin_listener = TcpListener::bind(cfg.admin_listen)
            .await
            .with_context(|| format!("failed to bind admin_listen {}", cfg.admin_listen))?;
        let admin_addr = admin_listener.local_addr()?;

        // Keep CLI-overridden / ephemeral bound listen addresses out of persisted `shared_cfg`
        // so later `rotate-token` / `set_geo_policy` writes never overwrite `relay.toml` ports.
        let hub = RelayHub::with_geo_guard(cfg.relay_token.clone(), std::sync::Arc::clone(&geo_guard));
        let admin_state = std::sync::Arc::new(AdminState {
            hub: std::sync::Arc::clone(&hub),
            config: shared_cfg,
            config_path,
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let noise_shared = std::sync::Arc::new(NoiseSharedState::default());

        let hub_v4 = std::sync::Arc::clone(&hub);
        let rx_v4 = shutdown_rx.clone();
        let ns_v4 = std::sync::Arc::clone(&noise_shared);
        let v4_task = tokio::spawn(async move {
            if let Err(err) =
                run_noise_udp_listener_with_shared(udp_sock, server_priv, server_pub, hub_v4, ns_v4, rx_v4).await
            {
                tracing::error!(error = %err, "noise_udp listener exited with error");
            }
        });
        let v6_task = udp_v6_sock.map(|s| {
            let hub_v6 = std::sync::Arc::clone(&hub);
            let rx_v6 = shutdown_rx.clone();
            let ns_v6 = std::sync::Arc::clone(&noise_shared);
            tokio::spawn(async move {
                if let Err(err) =
                    run_noise_udp_listener_with_shared(s, server_priv, server_pub, hub_v6, ns_v6, rx_v6).await
                {
                    tracing::error!(error = %err, "ipv6 noise_udp listener exited with error");
                }
            })
        });
        let hub_tv4 = std::sync::Arc::clone(&hub);
        let rx_tv4 = shutdown_rx.clone();
        let ns_tv4 = std::sync::Arc::clone(&noise_shared);
        let tcp_v4_task = tokio::spawn(async move {
            if let Err(err) =
                run_noise_tcp_listener_with_shared(tcp_listener, server_priv, server_pub, hub_tv4, ns_tv4, rx_tv4).await
            {
                tracing::error!(error = %err, "noise_tcp listener exited with error");
            }
        });
        let tcp_v6_task = tcp_v6_listener.map(|s| {
            let hub_tv6 = std::sync::Arc::clone(&hub);
            let rx_tv6 = shutdown_rx.clone();
            let ns_tv6 = std::sync::Arc::clone(&noise_shared);
            tokio::spawn(async move {
                if let Err(err) =
                    run_noise_tcp_listener_with_shared(s, server_priv, server_pub, hub_tv6, ns_tv6, rx_tv6).await
                {
                    tracing::error!(error = %err, "ipv6 noise_tcp listener exited with error");
                }
            })
        });
        let geo_task = spawn_geo_refresh(geo_guard, cfg.public_host.clone(), shutdown_rx.clone());
        let admin_rx = shutdown_rx;
        let admin_task = tokio::spawn(async move {
            if let Err(err) = run_admin_server(admin_listener, admin_state, admin_rx).await {
                tracing::error!(error = %err, "admin server exited with error");
            }
        });
        let join_handle = tokio::spawn(async move {
            let v6_fut = async {
                if let Some(t) = v6_task {
                    let _ = t.await;
                }
            };
            let tv6_fut = async {
                if let Some(t) = tcp_v6_task {
                    let _ = t.await;
                }
            };
            let geo_fut = async {
                if let Some(t) = geo_task {
                    let _ = t.await;
                }
            };
            let _ = tokio::join!(v4_task, v6_fut, tcp_v4_task, tv6_fut, geo_fut, admin_task);
        });

        info!(
            mode = "noise_dual_0rtt",
            tcp = %tcp_addr,
            tcp_v6 = ?tcp_v6_addr,
            udp = %udp_addr,
            udp_v6 = ?udp_v6_addr,
            admin = %admin_addr,
            vps_region = %geo_status.vps_region,
            geo_policy_configured = %geo_status.configured,
            geo_policy_effective = %geo_status.effective,
            "relay-server listening (single-port zero-cert Noise-IKpsk2 0-RTT TCP+UDP dual-mode)"
        );

        return Ok(RunningRelay {
            wss_addr: tcp_addr,
            wss_v6_addr: tcp_v6_addr,
            quic_addr: udp_addr,
            quic_v6_addr: udp_v6_addr,
            admin_addr,
            hub,
            shutdown_tx,
            join_handle,
        });
    }

    let (cert_path, key_path) = match &config_path {
        Some(p) => cfg.resolve_cert_paths(p),
        None => (PathBuf::from(&cfg.cert_path), PathBuf::from(&cfg.key_path)),
    };

    let (wss_certs, wss_key, _) = load_tls_identity(&cert_path, &key_path)?;
    let (quic_certs, quic_key, _) = load_tls_identity(&cert_path, &key_path)?;

    let wss_tls = build_rustls_server_config(wss_certs, wss_key, vec![])?;
    let quic_cfg = build_quinn_server_config(quic_certs, quic_key)?;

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

    let hub = RelayHub::with_geo_guard(cfg.relay_token.clone(), std::sync::Arc::clone(&geo_guard));
    let admin_state = std::sync::Arc::new(AdminState {
        hub: std::sync::Arc::clone(&hub),
        config: shared_cfg,
        config_path,
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let geo_task = spawn_geo_refresh(geo_guard, cfg.public_host.clone(), shutdown_rx.clone());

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
        let geo_fut = async {
            if let Some(t) = geo_task {
                let _ = t.await;
            }
        };
        let _ = tokio::join!(wss_task, wss_v6_fut, quic_task, quic_v6_fut, geo_fut, admin_task);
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
            if cfg.noise_only {
                let key_uri = cfg.to_key_uri()?;
                let udp_uri = cfg.to_endpoint_config()?.to_udp_uri()?;
                let qr = render_qr_unicode(&key_uri)?;
                println!("Initialized single-port Noise-UDP relay config: {}", args.out.display());
                println!("udp_listen:   {}", cfg.quic_listen);
                println!("admin_listen: {}", cfg.admin_listen);
                println!("default_room: {}", cfg.default_room_id);
                println!("key_uri:      {key_uri}");
                println!("udp_uri:      {udp_uri}");
                println!("\nQR Code (rp-key://v1/...):\n{qr}");
            } else {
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
            }
            println!("Linux VPS deploy script: scripts/install-relay-vps.sh");
        }
        Command::ShowKey(args) => {
            let (cfg, key_uri, udp_uri) = run_show_key(&args)?;
            println!("mode:         {}", if cfg.noise_only { "noise_udp_0rtt" } else { "legacy" });
            println!("udp_listen:   {}", cfg.quic_listen);
            println!("key_uri:      {key_uri}");
            println!("udp_uri:      {udp_uri}");
        }
        Command::RotateToken(args) => {
            let (cfg, uri, kicked) = run_rotate_token(&args).await?;
            let key_uri = cfg.to_key_uri().ok();
            let display_uri = if cfg.noise_only {
                key_uri.as_deref().unwrap_or(uri.as_str())
            } else {
                uri.as_str()
            };
            let qr = render_qr_unicode(display_uri)?;
            println!("Rotated relay_token in {}", args.config.display());
            println!("relay_token:     {}", cfg.relay_token);
            println!("kicked_sessions: {kicked}");
            if let Some(ref ku) = key_uri {
                println!("key_uri:         {ku}");
            }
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
            wait_for_shutdown_signal().await?;
            let _ = running.shutdown_tx.send(true);
            let _ = running.join_handle.await;
        }
    }
    Ok(())
}

async fn wait_for_shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm =
            signal(SignalKind::terminate()).context("failed to install SIGTERM handler")?;
        tokio::select! {
            res = tokio::signal::ctrl_c() => {
                res.context("failed to listen for Ctrl+C")?;
            }
            _ = sigterm.recv() => {
                info!("received SIGTERM, shutting down gracefully");
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .context("failed to listen for Ctrl+C")
    }
}
