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
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle as ThreadJoinHandle;
use std::time::{Duration, Instant};

use core_client::{
    run_host_directory_announcer, validate_endpoint_config, FileTrustStoreRepo,
    HostAnnounceStatus, HostHandle, HostSessionManager, HostTransportAcceptor, RelayHostAcceptor,
    SessionConfig, SessionEvent, SessionState, TrustStoreRepository,
};
use core_proto::{FlowConfig, RelayEndpointConfig, VideoCodec, VideoConfig, VideoFrame};
use core_transport::{DefaultTransportConnector, NetworkRouteCache, TransportMode};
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
use crate::ipc::{run_ipc_server, HostIpcState};
use crate::pipeline::{BoundedDropOldestChannel, StaticFrameFilter, PIPELINE_CHANNEL_CAP};

#[derive(Debug, Clone)]
struct MediaPacket {
    session_gen: u64,
    media_epoch: u64,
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

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (capture_reconfigure_tx, capture_reconfigure_rx) = watch::channel((
            init_disp.target_width,
            init_disp.target_height,
            init_disp.fps,
        ));
        let encode_reconfigure_rx = capture_reconfigure_tx.subscribe();

        let cap_to_enc = BoundedDropOldestChannel::new(PIPELINE_CHANNEL_CAP);
        let enc_to_tx = BoundedDropOldestChannel::new(PIPELINE_CHANNEL_CAP);

        let session_connected = Arc::new(AtomicBool::new(false));
        let session_generation = Arc::new(AtomicU64::new(0));
        let media_epoch = Arc::new(AtomicU64::new(0));
        let need_video_config_flag = Arc::new(AtomicBool::new(true));
        let force_idr_flag = Arc::new(AtomicBool::new(true));
        let flow_skip_pframe = Arc::new(AtomicBool::new(false));
        let target_bitrate_kbps = Arc::new(AtomicU32::new(flow.lock().unwrap().target_bitrate_kbps()));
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
            let cap_w = init_disp.target_width;
            let cap_h = init_disp.target_height;
            let cap_fps = init_disp.fps;
            let cap_tx = Arc::clone(&cap_to_enc);
            let cap_bounds = dispatcher.capture_bounds_handle();
            let connected = Arc::clone(&session_connected);
            let static_cap = Arc::clone(&static_capture);
            let mut reconf_rx = capture_reconfigure_rx;
            let shut_rx = shutdown_rx.clone();
            let t = std::thread::Builder::new()
                .name("host-capture".into())
                .spawn(move || {
                    run_capture_thread(
                        cap_w,
                        cap_h,
                        cap_fps,
                        cap_mode,
                        cap_tx,
                        cap_bounds,
                        connected,
                        static_cap,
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
            let skip_p = Arc::clone(&flow_skip_pframe);
            let bitrate_atomic = Arc::clone(&target_bitrate_kbps);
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
                        skip_p,
                        bitrate_atomic,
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
            let skip_p = Arc::clone(&flow_skip_pframe);
            let bitrate_atomic = Arc::clone(&target_bitrate_kbps);
            let rtt_atomic = Arc::clone(&ewma_rtt_ms);
            let start_instant = Instant::now();
            let mut shut_rx = shutdown_rx.clone();

            async_tasks.push(tokio::spawn(async move {
                let mut flow_tick = tokio::time::interval(Duration::from_millis(100));
                flow_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut last_known_vcfg: Option<VideoConfig> = None;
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
                                let rtt = rtt_atomic.load(Ordering::Acquire);
                                let mut f = flow_ref.lock().unwrap();
                                let last_stall = f.last_send_stall_ms();
                                let decision = f.evaluate_tick(last_stall, rtt, now_ms);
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
                    if let Some(ref vc) = pkt.video_config {
                        if !vc.extradata.is_empty() {
                            last_known_vcfg = Some(vc.clone());
                        }
                    }

                    // Enforce strict per-epoch VideoConfig -> IDR -> P-frames invariant.
                    if sent_vcfg_epoch != Some(pkt.media_epoch)
                        || need_vcfg.load(Ordering::Acquire)
                    {
                        if !pkt.video_frame.is_idr {
                            idr_flag.store(true, Ordering::Release);
                            continue;
                        }
                        let vc = pkt
                            .video_config
                            .clone()
                            .filter(|v| !v.extradata.is_empty())
                            .or_else(|| last_known_vcfg.clone());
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
                        match session.send_video_config(vcfg).await {
                            Ok(_) => {
                                sent_vcfg_epoch = Some(pkt.media_epoch);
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

                    if sent_idr_epoch != Some(pkt.media_epoch) && !pkt.video_frame.is_idr {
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
                            }
                            let now_ms = start_instant.elapsed().as_millis() as u64;
                            let rtt = rtt_atomic.load(Ordering::Acquire);
                            let mut f = flow_ref.lock().unwrap();
                            f.record_sent_video_frame(metrics.send_stall_ms);
                            let decision = f.evaluate_tick(metrics.send_stall_ms, rtt, now_ms);
                            skip_p.store(decision.should_skip_pframe, Ordering::Release);
                            bitrate_atomic.store(decision.target_bitrate_kbps, Ordering::Release);
                            if decision.force_idr || f.take_pending_force_idr() {
                                idr_flag.store(true, Ordering::Release);
                            }
                        }
                        Err(err) => {
                            debug!(%err, "send_video_frame stopped");
                            if is_idr && sent_idr_epoch != Some(pkt.media_epoch) {
                                idr_flag.store(true, Ordering::Release);
                            }
                        }
                    }
                }
            }));
        }

        // 4. Async Session Event Dispatcher Task
        if let (Some(handle), Some(mut rx)) = (host_handle.clone(), event_rx) {
            let sess_poll = handle.session().clone();
            let ipc = Arc::clone(&ipc_state);
            let disp_mgr = Arc::clone(&display_mgr);
            let ctrl = Arc::clone(&dispatcher);
            let flow_ref = Arc::clone(&flow);
            let connected = Arc::clone(&session_connected);
            let sess_gen = Arc::clone(&session_generation);
            let media_epoch_ref = Arc::clone(&media_epoch);
            let need_vcfg = Arc::clone(&need_video_config_flag);
            let idr_flag = Arc::clone(&force_idr_flag);
            let skip_p = Arc::clone(&flow_skip_pframe);
            let bitrate_atomic = Arc::clone(&target_bitrate_kbps);
            let rtt_atomic = Arc::clone(&ewma_rtt_ms);
            let reconf_tx = ipc.capture_reconfigure_tx.clone();
            let start_instant = Instant::now();
            let mut shut_rx = shutdown_rx.clone();

            async_tasks.push(tokio::spawn(async move {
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
                            sess_gen.fetch_add(1, Ordering::AcqRel);
                            media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                            connected.store(false, Ordering::Release);
                            ipc.active_sessions.store(0, Ordering::Release);
                            need_vcfg.store(true, Ordering::Release);
                            idr_flag.store(true, Ordering::Release);
                            ipc.announce_status_tx.send_modify(|st| {
                                st.in_session = false;
                                st.active_client_name = None;
                            });
                        }
                        SessionEvent::PeerAuthenticated { device_id, device_name, .. } => {
                            info!(%device_id, %device_name, "client authenticated");
                            ipc.device_audit.record_connect(&device_id, &device_name);
                            connected.store(false, Ordering::Release);
                            sess_gen.fetch_add(1, Ordering::AcqRel);
                            media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                            ctrl.reset_session_caches();
                            {
                                let mut f = flow_ref.lock().unwrap();
                                f.reset_for_new_session();
                                bitrate_atomic.store(f.target_bitrate_kbps(), Ordering::Release);
                                skip_p.store(false, Ordering::Release);
                            }
                            need_vcfg.store(true, Ordering::Release);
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
                            sess_gen.fetch_add(1, Ordering::AcqRel);
                            media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                            ipc.active_sessions.store(0, Ordering::Release);
                            connected.store(false, Ordering::Release);
                            need_vcfg.store(true, Ordering::Release);
                            idr_flag.store(true, Ordering::Release);
                            if let Err(err) = disp_mgr.restore() {
                                warn!(%err, "failed to restore display on disconnect");
                            } else {
                                let restored = disp_mgr.current();
                                let _ = reconf_tx.send((
                                    restored.target_width,
                                    restored.target_height,
                                    restored.fps,
                                ));
                                ipc.announce_status_tx.send_modify(|st| {
                                    st.width = restored.target_width;
                                    st.height = restored.target_height;
                                    st.fps = restored.fps;
                                    st.in_session = false;
                                    st.active_client_name = None;
                                });
                            }
                        }
                        SessionEvent::MediaAck(ack) => {
                            let now_ms = start_instant.elapsed().as_millis() as u64;
                            let rtt = rtt_atomic.load(Ordering::Acquire);
                            let mut f = flow_ref.lock().unwrap();
                            f.on_media_ack(ack);
                            let last_stall = f.last_send_stall_ms();
                            let decision = f.evaluate_tick(last_stall, rtt, now_ms);
                            skip_p.store(decision.should_skip_pframe, Ordering::Release);
                            bitrate_atomic.store(decision.target_bitrate_kbps, Ordering::Release);
                            if decision.force_idr || f.take_pending_force_idr() {
                                idr_flag.store(true, Ordering::Release);
                            }
                        }
                        SessionEvent::IdrRequested { reason } => {
                            media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                            need_vcfg.store(true, Ordering::Release);
                            flow_ref.lock().unwrap().on_idr_requested(reason);
                            idr_flag.store(true, Ordering::Release);
                        }
                        SessionEvent::DisplayConfig(dc) => {
                            let prev = disp_mgr.current();
                            match disp_mgr.apply_config(dc) {
                                Ok(next) => {
                                    if next.target_width != prev.target_width
                                        || next.target_height != prev.target_height
                                        || next.fps != prev.fps
                                    {
                                        media_epoch_ref.fetch_add(1, Ordering::AcqRel);
                                        need_vcfg.store(true, Ordering::Release);
                                        let _ = reconf_tx.send((
                                            next.target_width,
                                            next.target_height,
                                            next.fps,
                                        ));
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
                            }
                        }
                        SessionEvent::Input(input_ev) => {
                            match ctrl.dispatch_input(&input_ev) {
                                Ok(Some(cursor_state)) => {
                                    let _ = handle.session().send_cursor_state(cursor_state).await;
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

            // 5. Cursor Shape & Local Clipboard Poller Task
            let ctrl_poll = Arc::clone(&dispatcher);
            let connected_poll = Arc::clone(&session_connected);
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
                        _ = tick.tick() => {
                            if !connected_poll.load(Ordering::Acquire) {
                                continue;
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
    init_w: u16,
    init_h: u16,
    init_fps: u8,
    mode: crate::config::CaptureMode,
    cap_tx: Arc<BoundedDropOldestChannel<CapturedFrame>>,
    capture_bounds: Arc<RwLock<CaptureBounds>>,
    connected: Arc<AtomicBool>,
    static_capture: Arc<AtomicBool>,
    reconf_rx: &mut watch::Receiver<(u16, u16, u8)>,
    shutdown_rx: watch::Receiver<bool>,
) {
    let mut capturer: Option<AutoCapturer> = None;
    let mut target = (init_w.max(2) & !1, init_h.max(2) & !1, init_fps.max(1));
    let mut last_static = static_capture.load(Ordering::Acquire);
    let mut last_bounds = *capture_bounds.read().unwrap();

    while !*shutdown_rx.borrow() {
        if reconf_rx.has_changed().unwrap_or(false) {
            let next = *reconf_rx.borrow_and_update();
            target = (next.0.max(2) & !1, next.1.max(2) & !1, next.2.max(1));
            if let Some(ref mut c) = capturer {
                let _ = c.set_target_mode(target.0, target.1, target.2);
            }
        }

        if !connected.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }

        if capturer.is_none() {
            match AutoCapturer::new(target.0, target.1, target.2, mode) {
                Ok(mut c) => {
                    last_static = static_capture.load(Ordering::Acquire);
                    c.set_static_mode(last_static);
                    let bounds = c.capture_bounds();
                    *capture_bounds.write().unwrap() = bounds;
                    last_bounds = bounds;
                    info!(
                        capturer = c.name(),
                        dims = ?c.dimensions(),
                        ?bounds,
                        "capture initialized"
                    );
                    capturer = Some(c);
                }
                Err(err) => {
                    warn!(%err, "capture init unavailable; retrying");
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
            }
        }

        let tick_start = Instant::now();
        let fps = target.2.max(1) as u64;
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
                    if cap_tx.push(frame).is_err() {
                        break;
                    }
                }
                Ok(None) => {}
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
    mut reconf_rx: watch::Receiver<(u16, u16, u8)>,
    need_vcfg: Arc<AtomicBool>,
    force_idr_flag: Arc<AtomicBool>,
    skip_pframe_flag: Arc<AtomicBool>,
    target_bitrate_kbps: Arc<AtomicU32>,
    encoded_frames: Arc<AtomicU64>,
    skipped_frames: Arc<AtomicU64>,
) {
    let mut encoder: Option<MfH264Encoder> = None;
    let mut filter = StaticFrameFilter::new();
    let mut seen_gen = session_gen.load(Ordering::Acquire);
    let mut seen_epoch = media_epoch.load(Ordering::Acquire);
    let mut last_bitrate = init_bitrate_kbps;
    let mut target_fps = init_fps.max(1);
    let mut last_enc_params: Option<(u16, u16, u8)> = None;

    while let Some(frame) = cap_rx.pop_blocking() {
        if reconf_rx.has_changed().unwrap_or(false) {
            let (_, _, next_fps) = *reconf_rx.borrow_and_update();
            target_fps = next_fps.max(1);
        }

        if !connected.load(Ordering::Acquire) {
            continue;
        }

        let cur_gen = session_gen.load(Ordering::Acquire);
        let mut cur_epoch = media_epoch.load(Ordering::Acquire);
        if cur_gen != seen_gen {
            seen_gen = cur_gen;
            seen_epoch = cur_epoch;
            filter.reset();
            need_vcfg.store(true, Ordering::Release);
            force_idr_flag.store(true, Ordering::Release);
            let (_, _, next_fps) = *reconf_rx.borrow_and_update();
            target_fps = next_fps.max(1);
        } else if cur_epoch != seen_epoch {
            seen_epoch = cur_epoch;
            filter.reset();
            let (_, _, next_fps) = *reconf_rx.borrow_and_update();
            target_fps = next_fps.max(1);
        }

        let mut force_idr = force_idr_flag.swap(false, Ordering::AcqRel);
        if encoder.is_none() {
            let br = target_bitrate_kbps.load(Ordering::Acquire);
            match MfH264Encoder::new(frame.width, frame.height, target_fps, br, preference) {
                Ok(enc) => {
                    info!(
                        backend = enc.backend_name(),
                        w = frame.width,
                        h = frame.height,
                        fps = enc.fps(),
                        requested_fps = target_fps,
                        "MfH264Encoder initialized"
                    );
                    encoder = Some(enc);
                    last_bitrate = br;
                    last_enc_params = Some((frame.width, frame.height, target_fps));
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

        let params_changed = last_enc_params != Some((frame.width, frame.height, target_fps));
        if params_changed {
            force_idr = true;
        }

        if skip_pframe_flag.load(Ordering::Acquire) && !force_idr {
            continue;
        }

        let should_enc = filter.should_encode(frame.frame_hash, frame.width, frame.height, force_idr);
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
        if params_changed
            && (enc.dimensions() != (frame.width, frame.height) || enc.fps() != target_fps)
        {
            if let Err(err) = enc.reconfigure(frame.width, frame.height, target_fps, cur_br) {
                warn!(%err, "MfH264Encoder reconfigure failed");
                if force_idr {
                    force_idr_flag.store(true, Ordering::Release);
                }
                continue;
            }
            last_bitrate = cur_br;
            last_enc_params = Some((frame.width, frame.height, target_fps));
            cur_epoch = media_epoch.fetch_add(1, Ordering::AcqRel) + 1;
            seen_epoch = cur_epoch;
            need_vcfg.store(true, Ordering::Release);
            force_idr = true;
        } else {
            last_enc_params = Some((frame.width, frame.height, target_fps));
            if cur_br != last_bitrate && enc.set_bitrate(cur_br).is_ok() {
                last_bitrate = cur_br;
            }
        }

        match enc.encode(&frame, force_idr) {
            Ok(encoded) => {
                if !connected.load(Ordering::Acquire)
                    || session_gen.load(Ordering::Acquire) != cur_gen
                    || media_epoch.load(Ordering::Acquire) != cur_epoch
                {
                    need_vcfg.store(true, Ordering::Release);
                    force_idr_flag.store(true, Ordering::Release);
                    continue;
                }

                // Do NOT clear `need_vcfg` here: Async Media Sender Task clears it
                // only after `session.send_video_config` succeeds for `cur_epoch`.
                let vcfg = if let Some(ext) = encoded.sps_pps_extradata {
                    Some(VideoConfig {
                        codec: VideoCodec::H264,
                        width: frame.width,
                        height: frame.height,
                        fps: enc.fps(),
                        extradata: ext,
                    })
                } else if need_vcfg.load(Ordering::Acquire) && !enc.extradata().is_empty() {
                    Some(VideoConfig {
                        codec: VideoCodec::H264,
                        width: frame.width,
                        height: frame.height,
                        fps: enc.fps(),
                        extradata: enc.extradata().to_vec(),
                    })
                } else {
                    None
                };

                let pkt = MediaPacket {
                    session_gen: cur_gen,
                    media_epoch: cur_epoch,
                    video_config: vcfg,
                    video_frame: VideoFrame {
                        is_idr: encoded.is_idr,
                        data: encoded.data,
                    },
                };
                match enc_tx.push_returning_evicted(pkt) {
                    Ok(Some(evicted)) => {
                        if (evicted.video_frame.is_idr || evicted.video_config.is_some())
                            && evicted.session_gen == session_gen.load(Ordering::Acquire)
                            && evicted.media_epoch == media_epoch.load(Ordering::Acquire)
                        {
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
