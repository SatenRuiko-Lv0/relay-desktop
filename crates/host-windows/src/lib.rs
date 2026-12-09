pub mod autostart;
pub mod capture;
pub mod config;
pub mod control;
pub mod display;
pub mod encode;
pub mod error;
pub mod flow;
pub mod ipc;
pub mod pipeline;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle as ThreadJoinHandle;
use std::time::{Duration, Instant};

use core_client::{
    run_host_directory_announcer, validate_endpoint_config, FileTrustStoreRepo,
    HostAnnounceStatus, HostHandle, HostSessionManager, HostTransportAcceptor, RelayHostAcceptor,
    SessionConfig, SessionEvent, SessionState, TrustStoreRepository,
};
use core_proto::{
    CursorState, FlowConfig, IdrReason, MonitorInfo, RelayEndpointConfig, VideoCodec, VideoConfig,
    VideoFrame,
};
use core_transport::{DefaultTransportConnector, NetworkRouteCache, TransportKind, TransportMode};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch, Notify};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::capture::{AutoCapturer, CaptureBounds, CapturedFrame, ScreenCapturer};
use crate::config::{
    init_dpi_awareness, load_relay_endpoint, HostConfig, HostIdentityStore, SharedDeviceAuditStore,
};
use crate::control::ControlDispatcher;
use crate::display::{DisplayManager, Win32DisplayManager};
use crate::encode::{MfH264Encoder, VideoEncoder};
use crate::error::HostError;
use crate::flow::HostFlowBridge;
use crate::ipc::{run_ipc_server, CaptureTarget, HostIpcState};
use crate::pipeline::{BoundedDropOldestChannel, StaticFrameFilter, PIPELINE_CHANNEL_CAP};

/// Capacity for encoded H.264 packets awaiting transmission. Backpressure is applied *before* the
/// encoder (skipping raw BGRA frames when `enc_to_tx.len() >= PRE_ENCODE_BACKPRESSURE_DEPTH`) so
/// already-encoded P-frames are never silently evicted mid-GOP (matching RustDesk's reliable-stream
/// video invariant).
const ENCODED_TX_CHANNEL_CAP: usize = 8;
const PRE_ENCODE_BACKPRESSURE_DEPTH: usize = 2;

/// Adaptive cooldown (ms) for coalescing duplicate `Recovery`/`DecodeError`/`PacketLoss` IDR requests
/// (`max(500ms, clamp(ewma_rtt_ms, 200..=1500)ms)`), preventing SoftBank RTT spikes from causing IDR storms.
pub fn recovery_idr_cooldown_ms(ewma_rtt_ms: u64) -> u64 {
    ewma_rtt_ms.clamp(200, 1_500).max(500)
}

/// Adaptive cooldown (ms) before re-sending a cached static frame for an unacknowledged keyframe
/// (`>= max(350ms, ewma_rtt_ms + 100ms)`), replacing the old 40ms resend loop.
pub fn static_idr_resend_cooldown_ms(ewma_rtt_ms: u64) -> u64 {
    ewma_rtt_ms.saturating_add(100).max(350)
}

fn is_lan_direct_kind(kind: TransportKind) -> bool {
    matches!(
        kind,
        TransportKind::QuicLanDirect | TransportKind::WssLanDirect | TransportKind::TcpLanDirect
    )
}

fn codec_to_u8(codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::Hevc => 1,
        _ => 0,
    }
}

fn codec_from_u8(raw: u8) -> VideoCodec {
    match raw {
        1 => VideoCodec::Hevc,
        _ => VideoCodec::H264,
    }
}

#[derive(Debug, Clone)]
struct MediaPacket {
    session_gen: u64,
    media_epoch: u64,
    width: u16,
    height: u16,
    video_config: Option<VideoConfig>,
    video_frame: VideoFrame,
}

/// Complete headless Windows host runtime owning capture, Media Foundation H.264 encode,
/// bounded drop-oldest queues, active frame-dropping flow control, session management,
/// control/clipboard/cursor/display/privacy dispatch, and localhost HTTP/IPC.
pub struct HostRuntime {
    room_id: String,
    ipc_addr: SocketAddr,
    ipc_state: Arc<HostIpcState>,
    host_handle: Option<HostHandle>,
    display_mgr: Arc<dyn DisplayManager>,
    cap_to_enc: Arc<BoundedDropOldestChannel<CapturedFrame>>,
    enc_to_tx: Arc<BoundedDropOldestChannel<MediaPacket>>,
    shutdown_tx: watch::Sender<bool>,
    os_threads: Vec<ThreadJoinHandle<()>>,
    async_tasks: Vec<JoinHandle<()>>,
}

impl HostRuntime {
    /// Starts the Windows host runtime from `HostConfig`, loading persistent Ed25519 identity
    /// and `TrustStore` from `config.data_dir` and connecting to `--relay-cfg` if specified.
    pub async fn start(config: HostConfig) -> Result<Self, HostError> {
        init_dpi_awareness();
        let identity_store = HostIdentityStore::load_or_create(&config.data_dir)?;
        let trust_repo: Arc<dyn TrustStoreRepository> =
            Arc::new(FileTrustStoreRepo::new(config.data_dir.join("trust_store.bin")));

        let relay_config = match &config.relay_cfg {
            Some(arg) => {
                let ep = load_relay_endpoint(arg)?;
                validate_endpoint_config(&ep, config.allow_empty_token_for_test)?;
                Some(ep)
            }
            None => None,
        };

        let acceptor: Option<Arc<dyn HostTransportAcceptor>> = relay_config.as_ref().map(|ep| {
            let connector = Arc::new(DefaultTransportConnector::new(Arc::new(
                NetworkRouteCache::default(),
            )));
            let mut acc = RelayHostAcceptor::new(
                identity_store.room_id(),
                ep.clone(),
                connector,
                config.transport_mode,
            );
            if config.lan_probe {
                // Default to binding 0.0.0.0:0 so Windows Host ALWAYS opens a LAN direct UDP
                // listener and advertises its real Wi-Fi / Ethernet LAN candidates to same-LAN clients!
                let lan_listen = config
                    .lan_listen
                    .or_else(|| Some(SocketAddr::from(([0, 0, 0, 0], 0))));
                acc = acc.with_lan_config(
                    lan_listen,
                    config.lan_include_loopback,
                    None,
                    None,
                );
            }
            Arc::new(acc) as Arc<dyn HostTransportAcceptor>
        });

        Self::start_with_parts(config, identity_store, trust_repo, relay_config, acceptor).await
    }

    /// Starts `HostRuntime` with custom `TrustStoreRepository` and `HostTransportAcceptor`
    /// (ideal for deterministic integration testing).
    pub async fn start_with_parts(
        config: HostConfig,
        identity_store: HostIdentityStore,
        trust_repo: Arc<dyn TrustStoreRepository>,
        relay_config: Option<RelayEndpointConfig>,
        acceptor: Option<Arc<dyn HostTransportAcceptor>>,
    ) -> Result<Self, HostError> {
        init_dpi_awareness();

        // Bind IPC listener first so port conflicts fail cleanly before spawning any workers.
        let ipc_listener = TcpListener::bind(config.ipc_listen).await.map_err(|e| {
            HostError::Ipc(format!("failed to bind IPC {}: {e}", config.ipc_listen))
        })?;
        let ipc_addr = ipc_listener.local_addr()?;

        let room_id = identity_store.room_id().to_owned();
        let display_mgr: Arc<dyn DisplayManager> = Arc::new(Win32DisplayManager::new(
            config.width,
            config.height,
            config.fps,
            config.mock_capture,
        ));
        let init_disp = display_mgr.current();

        let dry_run_input = config.effective_dry_run_input();
        let dispatcher = Arc::new(ControlDispatcher::new(dry_run_input));
        let flow = Arc::new(Mutex::new(HostFlowBridge::new(FlowConfig::default())?));

        let init_target = if config.mock_capture && !config.mock_monitors.is_empty() {
            let m0 = &config.mock_monitors[0];
            dispatcher.set_capture_bounds(CaptureBounds::from_rect(
                m0.left,
                m0.top,
                m0.left.saturating_add(m0.width as i32),
                m0.top.saturating_add(m0.height as i32),
            ));
            CaptureTarget {
                width: m0.width,
                height: m0.height,
                fps: init_disp.fps,
                monitor_index: m0.index,
            }
        } else {
            CaptureTarget {
                width: init_disp.target_width,
                height: init_disp.target_height,
                fps: init_disp.fps,
                monitor_index: 0,
            }
        };

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (capture_reconfigure_tx, capture_reconfigure_rx) = watch::channel(init_target);
        let encode_reconfigure_rx = capture_reconfigure_tx.subscribe();

        let cap_to_enc = BoundedDropOldestChannel::new(PIPELINE_CHANNEL_CAP);
        let enc_to_tx = BoundedDropOldestChannel::new(ENCODED_TX_CHANNEL_CAP);

        let session_connected = Arc::new(AtomicBool::new(false));
        let session_generation = Arc::new(AtomicU64::new(0));
        let media_epoch = Arc::new(AtomicU64::new(0));
        let need_video_config_flag = Arc::new(AtomicBool::new(true));
        let force_idr_flag = Arc::new(AtomicBool::new(true));
        let drop_p_until_idr = Arc::new(AtomicBool::new(false));
        let flow_skip_pframe = Arc::new(AtomicBool::new(false));
        let target_bitrate_kbps = Arc::new(AtomicU32::new(flow.lock().unwrap().target_bitrate_kbps()));
        let desired_codec = Arc::new(AtomicU8::new(codec_to_u8(VideoCodec::H264)));
        let client_supports_hevc = Arc::new(AtomicBool::new(false));
        let is_lan_direct_atomic = Arc::new(AtomicBool::new(false));
        let user_display_override = Arc::new(AtomicBool::new(false));
        let ewma_rtt_ms = Arc::new(AtomicU64::new(0));
        let static_capture = Arc::new(AtomicBool::new(config.static_capture));
        let encoded_frames = Arc::new(AtomicU64::new(0));
        let skipped_frames = Arc::new(AtomicU64::new(0));

        let (host_handle, event_rx, session_task): (
            Option<HostHandle>,
            Option<mpsc::Receiver<SessionEvent>>,
            Option<JoinHandle<()>>,
        ) = if let Some(acc) = acceptor {
            let effective_lan_listen = if config.lan_probe {
                config
                    .lan_listen
                    .or_else(|| Some(SocketAddr::from(([0, 0, 0, 0], 0))))
            } else {
                None
            };
            let sess_cfg = SessionConfig {
                transport_mode: config.transport_mode,
                enable_lan_probe: config.lan_probe && config.transport_mode != TransportMode::ForceWss,
                lan_listen_addr: effective_lan_listen,
                lan_include_loopback: config.lan_include_loopback,
                allow_empty_token_for_test: config.allow_empty_token_for_test,
                allow_vps_key_auto_enroll: config.allow_vps_key_connect,
                ..SessionConfig::default()
            };
            let (h, rx, t) = HostSessionManager::start(
                room_id.clone(),
                identity_store.identity().clone(),
                Arc::clone(&trust_repo),
                acc,
                sess_cfg,
            )?;
            (Some(h), Some(rx), Some(t))
        } else {
            (None, None, None)
        };

        let host_id_pub = identity_store.identity().public_bytes();
        let relay_cfg_uri = relay_config
            .as_ref()
            .and_then(|ep| ep.to_uri().ok())
            .or_else(|| config.relay_cfg.clone());
        let (announce_status_tx, announce_status_rx) = watch::channel(HostAnnounceStatus {
            room_id: room_id.clone(),
            host_name: config.host_name.clone(),
            host_id_pub,
            width: init_disp.target_width,
            height: init_disp.target_height,
            fps: init_disp.fps,
            in_session: false,
            active_client_name: None,
        });
        let device_audit = Arc::new(SharedDeviceAuditStore::load(&config.data_dir));
        let restart_notify = Arc::new(Notify::new());
        let exit_notify = Arc::new(Notify::new());
        let monitor_list_notify = Arc::new(Notify::new());
        let client_supports_monitors = Arc::new(AtomicBool::new(false));
        let cap_clear_ref = Arc::clone(&cap_to_enc);
        let enc_clear_ref = Arc::clone(&enc_to_tx);
        let clear_media_queues: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            cap_clear_ref.clear();
            enc_clear_ref.clear();
        });

        let ipc_state = Arc::new(HostIpcState {
            room_id: room_id.clone(),
            data_dir: config.data_dir.clone(),
            host_name: RwLock::new(config.host_name.clone()),
            allow_vps_key_connect: AtomicBool::new(config.allow_vps_key_connect),
            lan_probe: AtomicBool::new(config.lan_probe),
            relay_cfg_uri,
            device_audit: Arc::clone(&device_audit),
            announce_status_tx: announce_status_tx.clone(),
            restart_notify: Arc::clone(&restart_notify),
            exit_notify: Arc::clone(&exit_notify),
            monitor_list_notify: Arc::clone(&monitor_list_notify),
            ui_shell_alive: AtomicBool::new(config.ui_shell_alive_init),
            active_sessions: AtomicUsize::new(0),
            tray_pid: Mutex::new(None),
            trust_repo,
            host_handle: host_handle.clone(),
            relay_config: relay_config.clone(),
            display_mgr: Arc::clone(&display_mgr),
            dispatcher: Arc::clone(&dispatcher),
            flow: Arc::clone(&flow),
            capture_reconfigure_tx,
            mock_capture: config.mock_capture,
            mock_monitors: config.mock_monitors.clone(),
            active_monitor_index: AtomicU32::new(init_target.monitor_index),
            clear_media_queues: Arc::clone(&clear_media_queues),
            media_epoch: Arc::clone(&media_epoch),
            need_video_config_flag: Arc::clone(&need_video_config_flag),
            force_idr_flag: Arc::clone(&force_idr_flag),
            static_capture: Arc::clone(&static_capture),
            encoded_frames: Arc::clone(&encoded_frames),
            skipped_frames: Arc::clone(&skipped_frames),
        });

        let mut os_threads = Vec::new();
        let mut async_tasks = Vec::new();
        if let Some(t) = session_task {
            async_tasks.push(t);
        }
        if let Some(ep) = relay_config {
            let shut = shutdown_rx.clone();
            async_tasks.push(tokio::spawn(async move {
                run_host_directory_announcer(ep, announce_status_rx, shut).await;
            }));
        }

        // 1. OS Capture Thread -> cap_to_enc (BoundedDropOldestChannel(2))
        {
            let cap_mode = config.effective_capture_mode();
            let mock_monitors = config.mock_monitors.clone();
            let mock_timeout_after_first = config.mock_timeout_after_first;
            let cap_tx = Arc::clone(&cap_to_enc);
            let cap_bounds = dispatcher.capture_bounds_handle();
            let connected = Arc::clone(&session_connected);
            let sess_gen = Arc::clone(&session_generation);
            let cap_media_epoch = Arc::clone(&media_epoch);
            let need_vcfg = Arc::clone(&need_video_config_flag);
            let idr_flag = Arc::clone(&force_idr_flag);
            let static_cap = Arc::clone(&static_capture);
            let rtt_cap = Arc::clone(&ewma_rtt_ms);
            let mut reconf_rx = capture_reconfigure_rx;
            let shut_rx = shutdown_rx.clone();
            let t = std::thread::Builder::new()
                .name("host-capture".into())
                .spawn(move || {
                    run_capture_thread(
                        init_target,
                        cap_mode,
                        mock_monitors,
                        mock_timeout_after_first,
                        cap_tx,
                        cap_bounds,
                        connected,
                        sess_gen,
                        cap_media_epoch,
                        need_vcfg,
                        idr_flag,
                        static_cap,
                        rtt_cap,
                        &mut reconf_rx,
                        shut_rx,
                    );
                })
                .map_err(|e| HostError::Capture(format!("failed to spawn capture thread: {e}")))?;
            os_threads.push(t);
        }

        // 2. OS Media Foundation Encode Thread -> enc_to_tx (BoundedDropOldestChannel(2))
        {
            let enc_pref = config.effective_encoder_preference();
            let enc_w = init_disp.target_width;
            let enc_h = init_disp.target_height;
            let enc_fps = init_disp.fps;
            let init_bps = target_bitrate_kbps.load(Ordering::Acquire);
            let cap_rx = Arc::clone(&cap_to_enc);
            let enc_tx = Arc::clone(&enc_to_tx);
            let connected = Arc::clone(&session_connected);
            let sess_gen = Arc::clone(&session_generation);
            let enc_media_epoch = Arc::clone(&media_epoch);
            let need_vcfg = Arc::clone(&need_video_config_flag);
            let idr_flag = Arc::clone(&force_idr_flag);
            let drop_p_gate = Arc::clone(&drop_p_until_idr);
            let flow_enc = Arc::clone(&flow);
            let lan_direct_enc = Arc::clone(&is_lan_direct_atomic);
            let manual_disp_enc = Arc::clone(&user_display_override);
            let bitrate_atomic = Arc::clone(&target_bitrate_kbps);
            let codec_atomic = Arc::clone(&desired_codec);
            let enc_count_atomic = Arc::clone(&encoded_frames);
            let skip_count_atomic = Arc::clone(&skipped_frames);
            let t = std::thread::Builder::new()
                .name("host-encode".into())
                .spawn(move || {
                    run_encode_thread(
                        enc_w,
                        enc_h,
                        enc_fps,
                        init_bps,
                        enc_pref,
                        cap_rx,
                        enc_tx,
                        connected,
                        sess_gen,
                        enc_media_epoch,
                        encode_reconfigure_rx,
                        need_vcfg,
                        idr_flag,
                        drop_p_gate,
                        flow_enc,
                        lan_direct_enc,
                        manual_disp_enc,
                        bitrate_atomic,
                        codec_atomic,
                        enc_count_atomic,
                        skip_count_atomic,
                    );
                })
                .map_err(|e| HostError::Encode(format!("failed to spawn encode thread: {e}")))?;
            os_threads.push(t);
        }

        // 3. Async Media Sender Task (enc_to_tx -> SessionHandle -> FlowController)
        if let Some(ref handle) = host_handle {
            let enc_rx = Arc::clone(&enc_to_tx);
            let session = handle.session().clone();
            let connected = Arc::clone(&session_connected);
            let sess_gen = Arc::clone(&session_generation);
            let media_epoch_ref = Arc::clone(&media_epoch);
            let need_vcfg = Arc::clone(&need_video_config_flag);
            let flow_ref = Arc::clone(&flow);
            let idr_flag = Arc::clone(&force_idr_flag);
            let drop_p_gate = Arc::clone(&drop_p_until_idr);
            let skip_p = Arc::clone(&flow_skip_pframe);
            let lan_direct_tx = Arc::clone(&is_lan_direct_atomic);
            let bitrate_atomic = Arc::clone(&target_bitrate_kbps);
            let rtt_atomic = Arc::clone(&ewma_rtt_ms);
            let start_instant = Instant::now();
            let mut shut_rx = shutdown_rx.clone();

            async_tasks.push(tokio::spawn(async move {
                let mut flow_tick = tokio::time::interval(Duration::from_millis(100));
                flow_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut last_known_vcfg: Option<VideoConfig> = None;
                let mut last_sent_vcfg: Option<VideoConfig> = None;
                let mut last_session_gen: Option<u64> = None;
                let mut sent_vcfg_epoch: Option<u64> = None;
                let mut sent_idr_epoch: Option<u64> = None;

                loop {
                    let pkt = tokio::select! {
                        biased;
                        res = shut_rx.changed() => {
                            if res.is_err() || *shut_rx.borrow() { break; }
                            continue;
                        }
                        item = enc_rx.pop() => {
                            match item {
                                Some(p) => p,
                                None => break,
                            }
                        }
                        _ = flow_tick.tick() => {
                            if connected.load(Ordering::Acquire) && skip_p.load(Ordering::Acquire) {
                                let now_ms = start_instant.elapsed().as_millis() as u64;
                                let raw_rtt = rtt_atomic.load(Ordering::Acquire);
                                let rtt = if raw_rtt == 0 && !lan_direct_tx.load(Ordering::Acquire) {
                                    150
                                } else {
                                    raw_rtt
                                };
                                let mut f = flow_ref.lock().unwrap();
                                // Pass `0` stall on idle drain ticks so stale `last_send_stall_ms`
                                // never locks FlowController in `Red` after in_flight drains.
                                let decision = f.evaluate_tick(0, rtt, now_ms);
                                skip_p.store(decision.should_skip_pframe, Ordering::Release);
                                bitrate_atomic.store(decision.target_bitrate_kbps, Ordering::Release);
                                if decision.force_idr || f.take_pending_force_idr() {
                                    idr_flag.store(true, Ordering::Release);
                                }
                            }
                            continue;
                        }
                    };
                    if !connected.load(Ordering::Acquire)
                        || pkt.session_gen != sess_gen.load(Ordering::Acquire)
                        || pkt.media_epoch != media_epoch_ref.load(Ordering::Acquire)
                    {
                        continue;
                    }
                    if last_session_gen != Some(pkt.session_gen) {
                        last_session_gen = Some(pkt.session_gen);
                        last_known_vcfg = None;
                        last_sent_vcfg = None;
                    }
                    // Never reuse a cached VideoConfig across resolution / monitor dimension changes.
                    if last_known_vcfg
                        .as_ref()
                        .is_some_and(|vc| vc.width != pkt.width || vc.height != pkt.height)
                    {
                        last_known_vcfg = None;
                    }
                    if let Some(ref vc) = pkt.video_config {
                        if !vc.extradata.is_empty()
                            && vc.width == pkt.width
                            && vc.height == pkt.height
                        {
                            last_known_vcfg = Some(vc.clone());
                        }
                    }

                    // Enforce strict per-epoch VideoConfig -> IDR -> P-frames invariant, AND always
                    // emit a fresh VideoConfig when mid-epoch SPS/PPS changes (e.g. HW -> SW MFT fallback).
                    let mid_epoch_vcfg_changed = pkt.video_config.as_ref().is_some_and(|vc| {
                        !vc.extradata.is_empty() && last_sent_vcfg.as_ref() != Some(vc)
                    });
                    if sent_vcfg_epoch != Some(pkt.media_epoch)
                        || need_vcfg.load(Ordering::Acquire)
                        || mid_epoch_vcfg_changed
                    {
                        if !pkt.video_frame.is_idr {
                            idr_flag.store(true, Ordering::Release);
                            if mid_epoch_vcfg_changed {
                                need_vcfg.store(true, Ordering::Release);
                            }
                            continue;
                        }
                        let vc = pkt
                            .video_config
                            .clone()
                            .filter(|v| {
                                !v.extradata.is_empty()
                                    && v.width == pkt.width
                                    && v.height == pkt.height
                            })
                            .or_else(|| {
                                last_known_vcfg
                                    .clone()
                                    .filter(|v| v.width == pkt.width && v.height == pkt.height)
                            });
                        let Some(vcfg) = vc else {
                            need_vcfg.store(true, Ordering::Release);
                            idr_flag.store(true, Ordering::Release);
                            continue;
                        };
                        if !connected.load(Ordering::Acquire)
                            || pkt.session_gen != sess_gen.load(Ordering::Acquire)
                            || pkt.media_epoch != media_epoch_ref.load(Ordering::Acquire)
                        {
                            continue;
                        }
                        match session.send_video_config(vcfg.clone()).await {
                            Ok(_) => {
                                sent_vcfg_epoch = Some(pkt.media_epoch);
                                last_sent_vcfg = Some(vcfg);
                                if media_epoch_ref.load(Ordering::Acquire) == pkt.media_epoch {
                                    need_vcfg.store(false, Ordering::Release);
                                }
                            }
                            Err(err) => {
                                debug!(%err, "send_video_config failed");
                                need_vcfg.store(true, Ordering::Release);
                                idr_flag.store(true, Ordering::Release);
                                continue;
                            }
                        }
                    }

                    if (sent_idr_epoch != Some(pkt.media_epoch)
                        || drop_p_gate.load(Ordering::Acquire))
                        && !pkt.video_frame.is_idr
                    {
                        idr_flag.store(true, Ordering::Release);
                        continue;
                    }

                    if !connected.load(Ordering::Acquire)
                        || pkt.session_gen != sess_gen.load(Ordering::Acquire)
                        || pkt.media_epoch != media_epoch_ref.load(Ordering::Acquire)
                    {
                        continue;
                    }

                    let is_idr = pkt.video_frame.is_idr;
                    match session.send_video_frame(pkt.video_frame).await {
                        Ok(metrics) => {
                            if is_idr {
                                sent_idr_epoch = Some(pkt.media_epoch);
                                drop_p_gate.store(false, Ordering::Release);
                                if sent_vcfg_epoch == Some(pkt.media_epoch)
                                    && media_epoch_ref.load(Ordering::Acquire) == pkt.media_epoch
                                {
                                    need_vcfg.store(false, Ordering::Release);
                                }
                            }
                            let wire_seq = session.stats().last_sent_video_seq;
                            let now_ms = start_instant.elapsed().as_millis() as u64;
                            let raw_rtt = rtt_atomic.load(Ordering::Acquire);
                            let rtt = if raw_rtt == 0 && !lan_direct_tx.load(Ordering::Acquire) {
                                150
                            } else {
                                raw_rtt
                            };
                            let mut f = flow_ref.lock().unwrap();
                            f.record_sent_video_frame_with_seq(wire_seq, metrics.send_stall_ms);
                            let decision = f.evaluate_tick(metrics.send_stall_ms, rtt, now_ms);
                            skip_p.store(decision.should_skip_pframe, Ordering::Release);
                            bitrate_atomic.store(decision.target_bitrate_kbps, Ordering::Release);
                            if decision.force_idr || f.take_pending_force_idr() {
                                idr_flag.store(true, Ordering::Release);
                            }
                        }
                        Err(err) => {
                            debug!(%err, "send_video_frame stopped");
                            // Never allow subsequent P-frames referencing an unsent frame to corrupt decoder state.
                            drop_p_gate.store(true, Ordering::Release);
                            idr_flag.store(true, Ordering::Release);
                            if is_idr && sent_idr_epoch != Some(pkt.media_epoch) {
                                need_vcfg.store(true, Ordering::Release);
                            }
                        }
                    }
                }
            }));
        }

        // 4. Async Session Event Dispatcher Task
        if let (Some(handle), Some(mut rx)) = (host_handle.clone(), event_rx) {
            let sess_poll = handle.session().clone();
            let pending_cursor_state: Arc<Mutex<Option<CursorState>>> = Arc::new(Mutex::new(None));
            let cursor_notify = Arc::new(Notify::new());
            let pending_cursor_tx = Arc::clone(&pending_cursor_state);
            let cursor_notify_tx = Arc::clone(&cursor_notify);
            let supports_monitors_ev = Arc::clone(&client_supports_monitors);
            let clear_queues_ev = Arc::clone(&clear_media_queues);
            let ipc = Arc::clone(&ipc_state);
            let disp_mgr = Arc::clone(&display_mgr);
            let ctrl = Arc::clone(&dispatcher);
            let flow_ref = Arc::clone(&flow);
            let connected = Arc::clone(&session_connected);
            let sess_gen = Arc::clone(&session_generation);
            let media_epoch_ref = Arc::clone(&media_epoch);
            let need_vcfg = Arc::clone(&need_video_config_flag);
            let idr_flag = Arc::clone(&force_idr_flag);
            let drop_p_gate = Arc::clone(&drop_p_until_idr);
            let skip_p = Arc::clone(&flow_skip_pframe);
            let lan_direct_ev = Arc::clone(&is_lan_direct_atomic);
            let manual_disp_ev = Arc::clone(&user_display_override);
            let bitrate_atomic = Arc::clone(&target_bitrate_kbps);
            let codec_ev = Arc::clone(&desired_codec);
            let supports_hevc_ev = Arc::clone(&client_supports_hevc);
            let allow_hevc_pref = config.effective_encoder_preference() != crate::config::EncoderPreference::Software;
            let rtt_atomic = Arc::clone(&ewma_rtt_ms);
            let reconf_tx = ipc.capture_reconfigure_tx.clone();
            let start_instant = Instant::now();
            let mut shut_rx = shutdown_rx.clone();

            async_tasks.push(tokio::spawn(async move {
                let mut last_connected_transport: Option<TransportKind> = None;
                let mut last_recovery_idr_at: Option<Instant> = None;
                loop {
                    let ev = tokio::select! {
                        biased;
                        res = shut_rx.changed() => {
                            if res.is_err() || *shut_rx.borrow() { break; }
                            continue;
                        }
                        maybe_ev = rx.recv() => {
                            match maybe_ev {
                                Some(e) => e,
                                None => break,
                            }
                        }
                    };

                    match ev {
                        SessionEvent::DevicePaired(dev) => {
                            info!(device_id = %dev.device_id, device_name = %dev.device_name, "device paired/enrolled");
                            ipc.device_audit.record_paired(&dev.device_id, &dev.device_name);
                        }
                        SessionEvent::SessionReplaced { old_device_id, new_device_id } => {
                            info!(%old_device_id, %new_device_id, "session replaced by incoming client");
                            ctrl.reset_session_caches();
                            *pending_cursor_tx.lock().unwrap() = None;
                            supports_monitors_ev.store(false, Ordering::Release);
                            last_connected_transport = None;
                            last_recovery_idr_at = None;
                            sess_gen.fetch_add(1, Ordering::AcqRel);
                            media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                            connected.store(false, Ordering::Release);
                            clear_queues_ev();
                            ipc.active_sessions.store(0, Ordering::Release);
                            need_vcfg.store(true, Ordering::Release);
                            idr_flag.store(true, Ordering::Release);
                            ipc.announce_status_tx.send_modify(|st| {
                                st.in_session = false;
                                st.active_client_name = None;
                            });
                        }
                        SessionEvent::StateChanged(SessionState::Connected { transport }) => {
                            let is_lan = is_lan_direct_kind(transport);
                            lan_direct_ev.store(is_lan, Ordering::Release);
                            {
                                let mut f = flow_ref.lock().unwrap();
                                f.apply_transport_profile(is_lan);
                                bitrate_atomic.store(f.target_bitrate_kbps(), Ordering::Release);
                            }
                            if connected.load(Ordering::Acquire)
                                && last_connected_transport.is_some_and(|prev| prev != transport)
                            {
                                info!(
                                    prev = ?last_connected_transport,
                                    next = ?transport,
                                    "active transport transitioned; triggering fresh VideoConfig + IDR"
                                );
                                last_recovery_idr_at = None;
                                media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                                need_vcfg.store(true, Ordering::Release);
                                drop_p_gate.store(true, Ordering::Release);
                                idr_flag.store(true, Ordering::Release);
                            }
                            last_connected_transport = Some(transport);
                        }
                        SessionEvent::PeerAuthenticated {
                            device_id,
                            device_name,
                            capabilities,
                        } => {
                            let hevc_ok = capabilities.supported_codecs.contains(&VideoCodec::Hevc);
                            supports_hevc_ev.store(hevc_ok, Ordering::Release);
                            // Default to H.264 for lowest guaranteed encode+decode latency across all
                            // Intel QSV / NVENC / Android MediaCodec chips; client can live-switch to
                            // H.265 anytime via `QualityConfig.prefer_codec = Hevc`.
                            let negotiated_codec = VideoCodec::H264;
                            codec_ev.store(codec_to_u8(negotiated_codec), Ordering::Release);
                            info!(
                                %device_id,
                                %device_name,
                                ?negotiated_codec,
                                client_hevc = hevc_ok,
                                "client authenticated"
                            );
                            ipc.device_audit.record_connect(&device_id, &device_name);
                            connected.store(false, Ordering::Release);
                            *pending_cursor_tx.lock().unwrap() = None;
                            supports_monitors_ev.store(false, Ordering::Release);
                            manual_disp_ev.store(false, Ordering::Release);
                            last_connected_transport = handle.stats().active_transport;
                            last_recovery_idr_at = None;
                            let initial_lan = last_connected_transport.is_some_and(is_lan_direct_kind);
                            lan_direct_ev.store(initial_lan, Ordering::Release);
                            sess_gen.fetch_add(1, Ordering::AcqRel);
                            media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                            clear_queues_ev();
                            ctrl.reset_session_caches();
                            {
                                let mut f = flow_ref.lock().unwrap();
                                f.reset_for_new_session();
                                f.apply_transport_profile(initial_lan);
                                bitrate_atomic.store(f.target_bitrate_kbps(), Ordering::Release);
                                skip_p.store(false, Ordering::Release);
                            }
                            need_vcfg.store(true, Ordering::Release);
                            drop_p_gate.store(false, Ordering::Release);
                            idr_flag.store(true, Ordering::Release);
                            connected.store(true, Ordering::Release);
                            ipc.active_sessions.store(1, Ordering::Release);
                            ipc.announce_status_tx.send_modify(|st| {
                                st.in_session = true;
                                st.active_client_name = Some(device_name.clone());
                            });
                        }
                        SessionEvent::StateChanged(SessionState::Disconnected)
                        | SessionEvent::StateChanged(SessionState::Failed { .. })
                        | SessionEvent::DeviceRevoked { .. } => {
                            ctrl.reset_session_caches();
                            *pending_cursor_tx.lock().unwrap() = None;
                            supports_monitors_ev.store(false, Ordering::Release);
                            lan_direct_ev.store(false, Ordering::Release);
                            manual_disp_ev.store(false, Ordering::Release);
                            last_connected_transport = None;
                            last_recovery_idr_at = None;
                            sess_gen.fetch_add(1, Ordering::AcqRel);
                            media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                            ipc.active_sessions.store(0, Ordering::Release);
                            connected.store(false, Ordering::Release);
                            clear_queues_ev();
                            need_vcfg.store(true, Ordering::Release);
                            idr_flag.store(true, Ordering::Release);
                            if let Err(err) = disp_mgr.restore() {
                                warn!(%err, "failed to restore display on disconnect");
                                ipc.announce_status_tx.send_modify(|st| {
                                    st.in_session = false;
                                    st.active_client_name = None;
                                });
                            } else {
                                let restored = disp_mgr.current();
                                let mon_list = ipc.current_monitor_list();
                                let (w, h) = mon_list
                                    .monitors
                                    .iter()
                                    .find(|m| m.index == mon_list.active_index)
                                    .filter(|m| m.index != 0)
                                    .map(|m| (m.width, m.height))
                                    .unwrap_or((restored.target_width, restored.target_height));
                                let _ = reconf_tx.send(CaptureTarget {
                                    width: w,
                                    height: h,
                                    fps: restored.fps,
                                    monitor_index: mon_list.active_index,
                                });
                                ipc.announce_status_tx.send_modify(|st| {
                                    st.width = w;
                                    st.height = h;
                                    st.fps = restored.fps;
                                    st.in_session = false;
                                    st.active_client_name = None;
                                });
                            }
                        }
                        SessionEvent::MediaAck(ack) => {
                            let now_ms = start_instant.elapsed().as_millis() as u64;
                            let raw_rtt = rtt_atomic.load(Ordering::Acquire);
                            let rtt = if raw_rtt == 0 && !lan_direct_ev.load(Ordering::Acquire) {
                                150
                            } else {
                                raw_rtt
                            };
                            let mut f = flow_ref.lock().unwrap();
                            f.on_media_ack(ack);
                            let decision = f.evaluate_tick(0, rtt, now_ms);
                            skip_p.store(decision.should_skip_pframe, Ordering::Release);
                            bitrate_atomic.store(decision.target_bitrate_kbps, Ordering::Release);
                            if decision.force_idr || f.take_pending_force_idr() {
                                idr_flag.store(true, Ordering::Release);
                            }
                        }
                        SessionEvent::IdrRequested { reason } => {
                            match reason {
                                IdrReason::Initial | IdrReason::SurfaceRecreated => {
                                    media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                                    need_vcfg.store(true, Ordering::Release);
                                    flow_ref.lock().unwrap().on_idr_requested(reason);
                                    idr_flag.store(true, Ordering::Release);
                                }
                                IdrReason::Recovery
                                | IdrReason::DecodeError
                                | IdrReason::PacketLoss => {
                                    let ewma_rtt = {
                                        let f = flow_ref.lock().unwrap();
                                        let flow_rtt = f.ewma_rtt_ms();
                                        if flow_rtt > 0 {
                                            flow_rtt
                                        } else {
                                            rtt_atomic.load(Ordering::Acquire)
                                        }
                                    };
                                    let cooldown =
                                        Duration::from_millis(recovery_idr_cooldown_ms(ewma_rtt));
                                    if last_recovery_idr_at
                                        .is_some_and(|t| t.elapsed() < cooldown)
                                    {
                                        debug!(
                                            ?reason,
                                            ewma_rtt,
                                            cooldown_ms = cooldown.as_millis() as u64,
                                            "coalescing duplicate recovery IDR request within adaptive cooldown"
                                        );
                                    } else {
                                        last_recovery_idr_at = Some(Instant::now());
                                        need_vcfg.store(true, Ordering::Release);
                                        flow_ref.lock().unwrap().on_idr_requested(reason);
                                        idr_flag.store(true, Ordering::Release);
                                    }
                                }
                            }
                        }
                        SessionEvent::MonitorsRequested => {
                            supports_monitors_ev.store(true, Ordering::Release);
                            let list = ipc.current_monitor_list();
                            let _ = handle.session().send_monitor_list(list).await;
                        }
                        SessionEvent::SwitchMonitor(sm) => {
                            supports_monitors_ev.store(true, Ordering::Release);
                            match ipc.switch_monitor(sm.monitor_index) {
                                Ok(list) => {
                                    info!(
                                        monitor_index = list.active_index,
                                        total = list.monitors.len(),
                                        "live-switched capture monitor"
                                    );
                                    let _ = handle.session().send_monitor_list(list).await;
                                }
                                Err(err) => {
                                    warn!(%err, requested = sm.monitor_index, "rejected SwitchMonitor");
                                    let list = ipc.current_monitor_list();
                                    let _ = handle.session().send_monitor_list(list).await;
                                }
                            }
                        }
                        SessionEvent::DisplayConfig(dc) => {
                            let prev = disp_mgr.current();
                            match disp_mgr.apply_config(dc) {
                                Ok(next) => {
                                    manual_disp_ev.store(true, Ordering::Release);
                                    if next.target_width != prev.target_width
                                        || next.target_height != prev.target_height
                                        || next.fps != prev.fps
                                    {
                                        let cur_mon =
                                            ipc.active_monitor_index.load(Ordering::Acquire);
                                        last_recovery_idr_at = None;
                                        media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                                        need_vcfg.store(true, Ordering::Release);
                                        let _ = reconf_tx.send(CaptureTarget {
                                            width: next.target_width,
                                            height: next.target_height,
                                            fps: next.fps,
                                            monitor_index: cur_mon,
                                        });
                                        ipc.announce_status_tx.send_modify(|st| {
                                            st.width = next.target_width;
                                            st.height = next.target_height;
                                            st.fps = next.fps;
                                        });
                                        idr_flag.store(true, Ordering::Release);
                                    }
                                }
                                Err(err) => {
                                    warn!(%err, "rejected invalid DISPLAY_CONFIG");
                                }
                            }
                        }
                        SessionEvent::QualityConfig(qc) => {
                            let mut f = flow_ref.lock().unwrap();
                            if let Err(err) = f.apply_quality_config(qc) {
                                warn!(%err, "rejected invalid QUALITY_CONFIG");
                            } else {
                                bitrate_atomic.store(f.target_bitrate_kbps(), Ordering::Release);
                                let next_codec = match qc.prefer_codec {
                                    VideoCodec::Hevc
                                        if supports_hevc_ev.load(Ordering::Acquire)
                                            && allow_hevc_pref =>
                                    {
                                        VideoCodec::Hevc
                                    }
                                    _ => VideoCodec::H264,
                                };
                                let prev_raw =
                                    codec_ev.swap(codec_to_u8(next_codec), Ordering::AcqRel);
                                if prev_raw != codec_to_u8(next_codec) {
                                    info!(?next_codec, "switching encoder codec per QualityConfig");
                                    media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                                    need_vcfg.store(true, Ordering::Release);
                                    drop_p_gate.store(true, Ordering::Release);
                                    idr_flag.store(true, Ordering::Release);
                                }
                            }
                        }
                        SessionEvent::Input(input_ev) => {
                            match ctrl.dispatch_input(&input_ev) {
                                Ok(Some(cursor_state)) => {
                                    // Coalesce cursor feedback off the event-dispatcher loop so
                                    // high-rate mouse moves never head-of-line block `IdrRequested`
                                    // or `MouseButton(UP)` draining.
                                    *pending_cursor_tx.lock().unwrap() = Some(cursor_state);
                                    cursor_notify_tx.notify_one();
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    debug!(%err, "input dispatch error");
                                }
                            }
                        }
                        SessionEvent::Clipboard(cb) => {
                            if let Err(err) = ctrl.dispatch_remote_clipboard(&cb) {
                                debug!(%err, "clipboard sync rejected");
                            }
                        }
                        SessionEvent::StatsUpdated(stats) => {
                            rtt_atomic.store(stats.ewma_rtt_ms.round() as u64, Ordering::Release);
                        }
                        _ => {}
                    }
                }
            }));

            // 5. Cursor Feedback, Cursor Shape, Monitor-List Push & Local Clipboard Poller Task
            let ctrl_poll = Arc::clone(&dispatcher);
            let connected_poll = Arc::clone(&session_connected);
            let ipc_poll = Arc::clone(&ipc_state);
            let supports_monitors_poll = Arc::clone(&client_supports_monitors);
            let mon_notify_poll = Arc::clone(&monitor_list_notify);
            let mut shut_poll = shutdown_rx.clone();
            async_tasks.push(tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_millis(40));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut clip_div: u8 = 0;
                loop {
                    tokio::select! {
                        biased;
                        res = shut_poll.changed() => {
                            if res.is_err() || *shut_poll.borrow() { break; }
                        }
                        _ = mon_notify_poll.notified() => {
                            if connected_poll.load(Ordering::Acquire)
                                && supports_monitors_poll.load(Ordering::Acquire)
                            {
                                let list = ipc_poll.current_monitor_list();
                                let _ = sess_poll.send_monitor_list(list).await;
                            }
                        }
                        _ = cursor_notify.notified() => {
                            if connected_poll.load(Ordering::Acquire) {
                                let maybe_cs = pending_cursor_state.lock().unwrap().take();
                                if let Some(cs) = maybe_cs {
                                    let _ = sess_poll.send_cursor_state(cs).await;
                                }
                            }
                        }
                        _ = tick.tick() => {
                            if !connected_poll.load(Ordering::Acquire) {
                                continue;
                            }
                            let maybe_cs = pending_cursor_state.lock().unwrap().take();
                            if let Some(cs) = maybe_cs {
                                let _ = sess_poll.send_cursor_state(cs).await;
                            }
                            ctrl_poll.refresh_active_touches();
                            if let Some(cur) = ctrl_poll.poll_cursor_shape() {
                                let _ = sess_poll.send_cursor_image(cur.image).await;
                                let _ = sess_poll.send_cursor_state(cur.state).await;
                            }
                            clip_div = clip_div.wrapping_add(1);
                            if clip_div.is_multiple_of(4) {
                                if let Ok(Some(sync)) = ctrl_poll.poll_local_clipboard() {
                                    let _ = sess_poll.send_clipboard(sync).await;
                                }
                            }
                        }
                    }
                }
            }));
        }

        // 6. Localhost HTTP / IPC Server Task
        {
            let ipc = Arc::clone(&ipc_state);
            let shut = shutdown_rx.clone();
            async_tasks.push(tokio::spawn(async move {
                if let Err(err) = run_ipc_server(ipc_listener, ipc, shut).await {
                    warn!(%err, "IPC server terminated with error");
                }
            }));
        }

        Ok(Self {
            room_id,
            ipc_addr,
            ipc_state,
            host_handle,
            display_mgr,
            cap_to_enc,
            enc_to_tx,
            shutdown_tx,
            os_threads,
            async_tasks,
        })
    }

    pub fn room_id(&self) -> &str {
        &self.room_id
    }

    pub fn ipc_addr(&self) -> SocketAddr {
        self.ipc_addr
    }

    pub fn ipc_state(&self) -> &Arc<HostIpcState> {
        &self.ipc_state
    }

    pub fn host_handle(&self) -> Option<&HostHandle> {
        self.host_handle.as_ref()
    }

    pub fn restart_notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.ipc_state.restart_notify)
    }

    pub fn exit_notifier(&self) -> Arc<Notify> {
        Arc::clone(&self.ipc_state.exit_notify)
    }

    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        self.cap_to_enc.close();
        self.enc_to_tx.close();
        let _ = self.display_mgr.restore();
        if let Some(ref handle) = self.host_handle {
            handle.shutdown().await;
        }
        for t in self.os_threads.drain(..) {
            let _ = t.join();
        }
        for task in self.async_tasks.drain(..) {
            task.abort();
            let _ = task.await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_capture_thread(
    init_target: CaptureTarget,
    mode: crate::config::CaptureMode,
    mock_monitors: Vec<MonitorInfo>,
    mock_timeout_after_first: bool,
    cap_tx: Arc<BoundedDropOldestChannel<CapturedFrame>>,
    capture_bounds: Arc<RwLock<CaptureBounds>>,
    connected: Arc<AtomicBool>,
    session_gen: Arc<AtomicU64>,
    media_epoch: Arc<AtomicU64>,
    need_vcfg: Arc<AtomicBool>,
    force_idr_flag: Arc<AtomicBool>,
    static_capture: Arc<AtomicBool>,
    ewma_rtt: Arc<AtomicU64>,
    reconf_rx: &mut watch::Receiver<CaptureTarget>,
    shutdown_rx: watch::Receiver<bool>,
) {
    const INITIAL_FRAME_REINIT_TIMEOUT: Duration = Duration::from_millis(400);

    let mut capturer: Option<AutoCapturer> = None;
    let mut target = CaptureTarget {
        width: (init_target.width.max(2) & !1).max(2),
        height: (init_target.height.max(2) & !1).max(2),
        fps: init_target.fps.max(1),
        monitor_index: init_target.monitor_index,
    };
    let mut last_static = static_capture.load(Ordering::Acquire);
    let mut last_bounds = *capture_bounds.read().unwrap();
    let mut last_frame: Option<CapturedFrame> = None;
    let mut last_resend_at: Option<Instant> = None;
    let mut no_frame_since: Option<Instant> = None;
    let mut seen_gen = session_gen.load(Ordering::Acquire);
    let mut seen_epoch = media_epoch.load(Ordering::Acquire);
    let mut resend_seq: u64 = 0;

    while !*shutdown_rx.borrow() {
        if reconf_rx.has_changed().unwrap_or(false) {
            let next_raw = *reconf_rx.borrow_and_update();
            let next = CaptureTarget {
                width: (next_raw.width.max(2) & !1).max(2),
                height: (next_raw.height.max(2) & !1).max(2),
                fps: next_raw.fps.max(1),
                monitor_index: next_raw.monitor_index,
            };
            let monitor_changed = next.monitor_index != target.monitor_index;
            let dims_changed = next.width != target.width || next.height != target.height;
            target = next;
            if monitor_changed {
                // Invalidate cached frame immediately so the previous monitor's frame is NEVER
                // re-emitted as the newly selected monitor.
                last_frame = None;
                last_resend_at = None;
                no_frame_since = None;
                capturer = None;
                cap_tx.clear();
            } else {
                if dims_changed {
                    last_frame = None;
                    last_resend_at = None;
                }
                if let Some(ref mut c) = capturer {
                    let _ = c.set_target_mode(target.width, target.height, target.fps);
                }
            }
        }

        if !connected.load(Ordering::Acquire) {
            last_resend_at = None;
            no_frame_since = None;
            std::thread::sleep(Duration::from_millis(15));
            continue;
        }

        if capturer.is_none() {
            let init_res = if mode == crate::config::CaptureMode::Mock {
                let bounds = mock_monitors
                    .iter()
                    .find(|m| m.index == target.monitor_index)
                    .map(|m| {
                        CaptureBounds::from_rect(
                            m.left,
                            m.top,
                            m.left.saturating_add(m.width as i32),
                            m.top.saturating_add(m.height as i32),
                        )
                    })
                    .unwrap_or_else(|| CaptureBounds::from_dimensions(target.width, target.height));
                AutoCapturer::new_mock_with_options(
                    target.width,
                    target.height,
                    target.fps,
                    bounds,
                    target.monitor_index,
                    mock_timeout_after_first,
                )
            } else {
                AutoCapturer::new_for_monitor(
                    target.width,
                    target.height,
                    target.fps,
                    mode,
                    target.monitor_index,
                )
            };
            match init_res {
                Ok(mut c) => {
                    last_static = static_capture.load(Ordering::Acquire);
                    c.set_static_mode(last_static);
                    let bounds = c.capture_bounds();
                    *capture_bounds.write().unwrap() = bounds;
                    last_bounds = bounds;
                    no_frame_since = Some(Instant::now());
                    info!(
                        capturer = c.name(),
                        monitor_index = target.monitor_index,
                        dims = ?c.dimensions(),
                        ?bounds,
                        "capture initialized"
                    );
                    capturer = Some(c);
                }
                Err(err) => {
                    warn!(monitor_index = target.monitor_index, %err, "capture init unavailable; retrying");
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
            }
        }

        let tick_start = Instant::now();
        let fps = target.fps.max(1) as u64;
        let frame_period = Duration::from_micros((1_000_000 / fps).max(1_000));

        if let Some(ref mut c) = capturer {
            let cur_static = static_capture.load(Ordering::Acquire);
            if cur_static != last_static {
                last_static = cur_static;
                c.set_static_mode(cur_static);
            }
            match c.capture_next() {
                Ok(Some(frame)) => {
                    let bounds = c.capture_bounds();
                    if bounds != last_bounds {
                        *capture_bounds.write().unwrap() = bounds;
                        last_bounds = bounds;
                        info!(?bounds, "capture bounds updated");
                    }
                    resend_seq = frame.seq;
                    last_frame = Some(frame.clone());
                    last_resend_at = None;
                    no_frame_since = None;
                    seen_gen = session_gen.load(Ordering::Acquire);
                    seen_epoch = media_epoch.load(Ordering::Acquire);
                    if cap_tx.push(frame).is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    // Static desktop (DXGI_ERROR_WAIT_TIMEOUT / unchanged WGC pool):
                    // Immediately re-emit the last captured frame whenever a client connects,
                    // reconnects, switches transport (WSS <-> LAN QUIC), or requests an IDR!
                    let cur_gen = session_gen.load(Ordering::Acquire);
                    let cur_epoch = media_epoch.load(Ordering::Acquire);
                    let boundary_changed = cur_gen != seen_gen || cur_epoch != seen_epoch;
                    let wants_keyframe = boundary_changed
                        || force_idr_flag.load(Ordering::Acquire)
                        || need_vcfg.load(Ordering::Acquire);
                    if wants_keyframe {
                        let static_idr_cooldown = Duration::from_millis(
                            static_idr_resend_cooldown_ms(ewma_rtt.load(Ordering::Acquire)),
                        );
                        let cooldown_elapsed = boundary_changed
                            || last_resend_at
                                .is_none_or(|t| t.elapsed() >= static_idr_cooldown);
                        if cooldown_elapsed {
                            if let Some(ref cached) = last_frame {
                                resend_seq = resend_seq.saturating_add(1);
                                let mut replay = cached.clone();
                                replay.seq = resend_seq;
                                replay.timestamp_us = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_micros()
                                    as u64;
                                seen_gen = cur_gen;
                                seen_epoch = cur_epoch;
                                last_resend_at = Some(Instant::now());
                                if cap_tx.push(replay).is_err() {
                                    break;
                                }
                            } else if let Some(since) = no_frame_since {
                                if since.elapsed() >= INITIAL_FRAME_REINIT_TIMEOUT {
                                    debug!(
                                        monitor_index = target.monitor_index,
                                        "no initial capture frame within timeout; recreating capturer"
                                    );
                                    capturer = None;
                                    no_frame_since = Some(Instant::now());
                                    continue;
                                }
                            } else {
                                no_frame_since = Some(Instant::now());
                            }
                        }
                    }
                }
                Err(err) => {
                    warn!(%err, "capture_next error; reinitializing");
                    capturer = None;
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            }
        }

        let elapsed = tick_start.elapsed();
        if elapsed < frame_period {
            std::thread::sleep(frame_period - elapsed);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_encode_thread(
    _init_w: u16,
    _init_h: u16,
    init_fps: u8,
    init_bitrate_kbps: u32,
    preference: crate::config::EncoderPreference,
    cap_rx: Arc<BoundedDropOldestChannel<CapturedFrame>>,
    enc_tx: Arc<BoundedDropOldestChannel<MediaPacket>>,
    connected: Arc<AtomicBool>,
    session_gen: Arc<AtomicU64>,
    media_epoch: Arc<AtomicU64>,
    mut reconf_rx: watch::Receiver<CaptureTarget>,
    need_vcfg: Arc<AtomicBool>,
    force_idr_flag: Arc<AtomicBool>,
    drop_p_until_idr: Arc<AtomicBool>,
    flow: Arc<Mutex<HostFlowBridge>>,
    is_lan_direct: Arc<AtomicBool>,
    user_display_override: Arc<AtomicBool>,
    target_bitrate_kbps: Arc<AtomicU32>,
    desired_codec: Arc<AtomicU8>,
    encoded_frames: Arc<AtomicU64>,
    skipped_frames: Arc<AtomicU64>,
) {
    let mut encoder: Option<MfH264Encoder> = None;
    let mut filter = StaticFrameFilter::new();
    let mut seen_gen = session_gen.load(Ordering::Acquire);
    let mut seen_epoch = media_epoch.load(Ordering::Acquire);
    let mut last_bitrate = init_bitrate_kbps;
    let mut target_fps = init_fps.max(1);
    let mut last_enc_params: Option<(u16, u16, u8, VideoCodec)> = None;
    let mut last_encode_start_at: Option<Instant> = None;
    let mut last_pushed_extradata: Option<Vec<u8>> = None;

    while let Some(frame) = cap_rx.pop_blocking() {
        if reconf_rx.has_changed().unwrap_or(false) {
            let next = *reconf_rx.borrow_and_update();
            target_fps = next.fps.max(1);
        }

        if !connected.load(Ordering::Acquire) {
            continue;
        }

        let cur_gen = session_gen.load(Ordering::Acquire);
        let mut cur_epoch = media_epoch.load(Ordering::Acquire);
        let target_codec = codec_from_u8(desired_codec.load(Ordering::Acquire));
        if cur_gen != seen_gen {
            seen_gen = cur_gen;
            seen_epoch = cur_epoch;
            filter.reset();
            last_encode_start_at = None;
            last_pushed_extradata = None;
            need_vcfg.store(true, Ordering::Release);
            force_idr_flag.store(true, Ordering::Release);
            let next = *reconf_rx.borrow_and_update();
            target_fps = next.fps.max(1);
        } else if cur_epoch != seen_epoch {
            seen_epoch = cur_epoch;
            filter.reset();
            last_pushed_extradata = None;
            let next = *reconf_rx.borrow_and_update();
            target_fps = next.fps.max(1);
        }

        let lan_direct = is_lan_direct.load(Ordering::Acquire);
        let manual_disp = user_display_override.load(Ordering::Acquire);
        // Smart WAN Relay downscaling (RustDesk dynamic quality): on bandwidth-limited non-P2P
        // relays, encode 2560x1600 at exact 16:10 1600x1000 (2.56x fewer pixels, ~2.5ms encode,
        // ~3x smaller frames, crisp on 1080p phone screens); auto-upgrades to native resolution
        // on LAN/P2P direct or whenever the user manually selects a resolution preset.
        let (enc_w, enc_h) = if !lan_direct && !manual_disp {
            encode::color::compute_wan_encode_dims(frame.width, frame.height, 1600, 1000)
        } else {
            (
                (frame.width.max(2) & !1).max(2),
                (frame.height.max(2) & !1).max(2),
            )
        };

        let mut force_idr =
            force_idr_flag.swap(false, Ordering::AcqRel) || need_vcfg.load(Ordering::Acquire);
        if encoder.is_none() {
            let br = target_bitrate_kbps.load(Ordering::Acquire);
            match MfH264Encoder::new_with_codec(
                enc_w,
                enc_h,
                target_fps,
                br,
                preference,
                target_codec,
            ) {
                Ok(enc) => {
                    info!(
                        backend = enc.backend_name(),
                        codec = ?enc.codec(),
                        requested_codec = ?target_codec,
                        src_w = frame.width,
                        src_h = frame.height,
                        enc_w,
                        enc_h,
                        fps = enc.fps(),
                        requested_fps = target_fps,
                        lan_direct,
                        "MfH264Encoder initialized"
                    );
                    encoder = Some(enc);
                    last_bitrate = br;
                    last_enc_params = Some((enc_w, enc_h, target_fps, target_codec));
                    force_idr = true;
                    need_vcfg.store(true, Ordering::Release);
                }
                Err(err) => {
                    warn!(%err, "MfH264Encoder init failed");
                    if force_idr {
                        force_idr_flag.store(true, Ordering::Release);
                    }
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            }
        }

        let params_changed = last_enc_params != Some((enc_w, enc_h, target_fps, target_codec));
        if params_changed {
            force_idr = true;
        }

        // RustDesk-style pre-encode pacing: throttle FPS and pause BEFORE encoding when in_flight
        // hits the link's BDP cap, keeping relay latency flat without breaking the P-frame chain.
        if !force_idr {
            let pacing = flow.lock().unwrap().pre_encode_pacing(target_fps, lan_direct);
            if pacing.should_pause
                || drop_p_until_idr.load(Ordering::Acquire)
                || enc_tx.len() >= PRE_ENCODE_BACKPRESSURE_DEPTH
            {
                continue;
            }
            if let Some(last_start) = last_encode_start_at {
                let min_interval_ms = pacing.effective_min_interval_ms(target_fps);
                if (last_start.elapsed().as_millis() as u64) < min_interval_ms {
                    continue;
                }
            }
        }

        let should_enc = filter.should_encode(frame.frame_hash, enc_w, enc_h, force_idr);
        encoded_frames.store(filter.encoded_count(), Ordering::Release);
        skipped_frames.store(filter.skipped_count(), Ordering::Release);
        if !should_enc {
            continue;
        }

        let Some(ref mut enc) = encoder else {
            if force_idr {
                force_idr_flag.store(true, Ordering::Release);
            }
            continue;
        };

        let cur_br = target_bitrate_kbps.load(Ordering::Acquire);
        let requested_codec_changed =
            last_enc_params.is_some_and(|(_, _, _, prev_codec)| prev_codec != target_codec);
        if params_changed
            && (enc.dimensions() != (enc_w, enc_h)
                || enc.fps() != target_fps
                || requested_codec_changed)
        {
            if let Err(err) =
                enc.reconfigure_with_codec(enc_w, enc_h, target_fps, cur_br, target_codec)
            {
                warn!(%err, "MfH264Encoder reconfigure failed");
                if force_idr {
                    force_idr_flag.store(true, Ordering::Release);
                }
                continue;
            }
            info!(
                backend = enc.backend_name(),
                codec = ?enc.codec(),
                src_w = frame.width,
                src_h = frame.height,
                enc_w,
                enc_h,
                fps = enc.fps(),
                lan_direct,
                "MfH264Encoder reconfigured"
            );
            last_bitrate = cur_br;
            last_enc_params = Some((enc_w, enc_h, target_fps, target_codec));
            cur_epoch = media_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            seen_epoch = cur_epoch;
            need_vcfg.store(true, Ordering::Release);
            force_idr = true;
        } else {
            last_enc_params = Some((enc_w, enc_h, target_fps, target_codec));
            if cur_br != last_bitrate && enc.set_bitrate(cur_br).is_ok() {
                last_bitrate = cur_br;
            }
        }

        let encode_started = Instant::now();
        match enc.encode_to_size(&frame, enc_w, enc_h, force_idr) {
            Ok(encoded) => {
                last_encode_start_at = Some(encode_started);
                if !connected.load(Ordering::Acquire)
                    || session_gen.load(Ordering::Acquire) != cur_gen
                    || media_epoch.load(Ordering::Acquire) != cur_epoch
                {
                    need_vcfg.store(true, Ordering::Release);
                    force_idr_flag.store(true, Ordering::Release);
                    continue;
                }

                // If an async HW encoder emitted a buffered P-frame despite `force_idr`, keep
                // `force_idr_flag` armed so the very next frame (or static cache resend) retries.
                if force_idr && !encoded.is_idr {
                    force_idr_flag.store(true, Ordering::Release);
                }

                let active_codec = enc.codec();
                let vcfg = if let Some(ext) = encoded.sps_pps_extradata {
                    if last_pushed_extradata.as_ref() != Some(&ext) {
                        last_pushed_extradata = Some(ext.clone());
                        need_vcfg.store(true, Ordering::Release);
                    }
                    Some(VideoConfig {
                        codec: active_codec,
                        width: enc_w,
                        height: enc_h,
                        fps: enc.fps(),
                        extradata: ext,
                    })
                } else if (need_vcfg.load(Ordering::Acquire) || encoded.is_idr)
                    && !enc.extradata().is_empty()
                {
                    Some(VideoConfig {
                        codec: active_codec,
                        width: enc_w,
                        height: enc_h,
                        fps: enc.fps(),
                        extradata: enc.extradata().to_vec(),
                    })
                } else {
                    None
                };

                let pkt = MediaPacket {
                    session_gen: cur_gen,
                    media_epoch: cur_epoch,
                    width: enc_w,
                    height: enc_h,
                    video_config: vcfg,
                    video_frame: VideoFrame {
                        is_idr: encoded.is_idr,
                        data: encoded.data,
                    },
                };
                match enc_tx.push_preserving_priority(pkt, |p| {
                    p.video_frame.is_idr || p.video_config.is_some()
                }) {
                    Ok(Some(evicted)) => {
                        let same_epoch = evicted.session_gen == session_gen.load(Ordering::Acquire)
                            && evicted.media_epoch == media_epoch.load(Ordering::Acquire);
                        if same_epoch {
                            if evicted.video_config.is_some() {
                                need_vcfg.store(true, Ordering::Release);
                            }
                            // Any evicted encoded frame (IDR OR P-frame) breaks the H.264 reference
                            // chain for subsequent P-frames: immediately gate P-frames and force IDR.
                            drop_p_until_idr.store(true, Ordering::Release);
                            force_idr_flag.store(true, Ordering::Release);
                        }
                    }
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
            Err(err) => {
                warn!(%err, "MfH264Encoder frame encode failed");
                if force_idr {
                    force_idr_flag.store(true, Ordering::Release);
                }
            }
        }
    }
}
