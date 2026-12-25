//! UniFFI-exported Android Root Host controller hosting an `android`-platform peer inside the
//! same unified APK using `core-client`'s `HostSessionManager` and Noise-UDP 0-RTT directory.

use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, ThreadId};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;
use tokio::task::JoinHandle;

use core_client::{
    load_or_create_host_identity_file, run_host_directory_announcer_with_directive,
    FileTrustStoreRepo, HostAnnounceStatus, HostHandle, HostPreviewUpload, HostScreenState,
    HostSessionManager, InputEvent, PreviewWatchDirective, RelayHostAcceptor, SessionConfig,
    SessionEvent, SessionState, TrustStoreRepository,
};
use core_proto::{
    ClipboardSync, FramePayload, HostLockState, HostPlatform, IdentityKeypair, SessionMode,
    VideoConfig, VideoFrame,
};
use core_transport::{DefaultTransportConnector, NetworkRouteCache, TransportMode};

use crate::bridge;
use crate::error::FfiError;
use crate::pairing::validate_ffi_relay_config;
use crate::types::{
    FfiDisplayConfig, FfiFecMode, FfiHostScreenState, FfiIdrReason, FfiMouseButton,
    FfiQualityConfig, FfiRelayConfig, FfiSessionModeConfig, FfiSystemAction, FfiTouchPoint,
    FfiVideoCodec,
};

const HOST_IDENTITY_FILE: &str = "android_host_identity.key";
const HOST_TRUST_FILE: &str = "android_host_trust.postcard";
const MEDIA_SEND_TIMEOUT: Duration = Duration::from_millis(500);
const CTRL_SEND_TIMEOUT: Duration = Duration::from_secs(3);

/// UniFFI callback interface implemented by Android's `AndroidHostService` to forward decoded
/// remote input, control requests, and preview-watch toggles into `RootHostDaemon`.
#[uniffi::export(callback_interface)]
pub trait HostEventListener: Send + Sync {
    fn on_host_state_changed(
        &self,
        running: bool,
        connected_client: Option<String>,
        status_text: String,
    );
    fn on_input_touch(&self, points: Vec<FfiTouchPoint>);
    fn on_input_mouse_abs(&self, x: u16, y: u16);
    fn on_input_mouse_button(&self, button: FfiMouseButton, pressed: bool);
    fn on_input_mouse_wheel(&self, dx: i16, dy: i16);
    fn on_input_key(&self, scancode: u16, vk: u16, pressed: bool, modifiers: u8);
    fn on_input_unicode(&self, text: String);
    fn on_clipboard(&self, seq_hash: u64, text: String);
    fn on_request_idr(&self, reason: FfiIdrReason);
    fn on_display_config(&self, config: FfiDisplayConfig);
    fn on_quality_config(&self, config: FfiQualityConfig);
    fn on_session_mode(&self, config: FfiSessionModeConfig);
    fn on_system_action(&self, action: FfiSystemAction);
    fn on_preview_watch_changed(&self, active: bool, max_bytes: u32, quality: String);
}

enum HostCallbackItem {
    StateChanged {
        running: bool,
        connected_client: Option<String>,
        status_text: String,
    },
    InputTouch(Vec<FfiTouchPoint>),
    InputMouseAbs {
        x: u16,
        y: u16,
    },
    InputMouseButton {
        button: FfiMouseButton,
        pressed: bool,
    },
    InputMouseWheel {
        dx: i16,
        dy: i16,
    },
    InputKey {
        scancode: u16,
        vk: u16,
        pressed: bool,
        modifiers: u8,
    },
    InputUnicode(String),
    Clipboard {
        seq_hash: u64,
        text: String,
    },
    RequestIdr(FfiIdrReason),
    DisplayConfig(FfiDisplayConfig),
    QualityConfig(FfiQualityConfig),
    SessionMode(FfiSessionModeConfig),
    SystemAction(FfiSystemAction),
    PreviewWatchChanged {
        active: bool,
        max_bytes: u32,
        quality: String,
    },
}

const MAX_COALESCIBLE_HOST_CB: usize = 256;

struct HostCallbackInner {
    queue: VecDeque<HostCallbackItem>,
    latest_mouse_abs: Option<(u16, u16)>,
    latest_preview_watch: Option<(bool, u32, String)>,
    closed: bool,
}

struct HostCallbackState {
    mutex: Mutex<HostCallbackInner>,
    cvar: Condvar,
}

struct HostCallbackDispatcher {
    state: Arc<HostCallbackState>,
    thread_id: ThreadId,
    join_handle: Mutex<Option<thread::JoinHandle<()>>>,
}

impl HostCallbackDispatcher {
    fn spawn(listener: Arc<dyn HostEventListener>) -> Result<Self, FfiError> {
        let state = Arc::new(HostCallbackState {
            mutex: Mutex::new(HostCallbackInner {
                queue: VecDeque::with_capacity(64),
                latest_mouse_abs: None,
                latest_preview_watch: None,
                closed: false,
            }),
            cvar: Condvar::new(),
        });
        let thread_state = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name("rp-ffi-host-cb".into())
            .spawn(move || loop {
                let item = {
                    let mut inner = thread_state.mutex.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if inner.closed {
                            break None;
                        }
                        if let Some((active, max_bytes, quality)) =
                            inner.latest_preview_watch.take()
                        {
                            break Some(HostCallbackItem::PreviewWatchChanged {
                                active,
                                max_bytes,
                                quality,
                            });
                        }
                        if let Some(ev) = inner.queue.pop_front() {
                            break Some(ev);
                        }
                        if let Some((x, y)) = inner.latest_mouse_abs.take() {
                            break Some(HostCallbackItem::InputMouseAbs { x, y });
                        }
                        inner = thread_state
                            .cvar
                            .wait(inner)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                };
                let Some(item) = item else { break };
                guard_cb(|| match item {
                    HostCallbackItem::StateChanged {
                        running,
                        connected_client,
                        status_text,
                    } => listener.on_host_state_changed(running, connected_client, status_text),
                    HostCallbackItem::InputTouch(pts) => listener.on_input_touch(pts),
                    HostCallbackItem::InputMouseAbs { x, y } => listener.on_input_mouse_abs(x, y),
                    HostCallbackItem::InputMouseButton { button, pressed } => {
                        listener.on_input_mouse_button(button, pressed)
                    }
                    HostCallbackItem::InputMouseWheel { dx, dy } => {
                        listener.on_input_mouse_wheel(dx, dy)
                    }
                    HostCallbackItem::InputKey {
                        scancode,
                        vk,
                        pressed,
                        modifiers,
                    } => listener.on_input_key(scancode, vk, pressed, modifiers),
                    HostCallbackItem::InputUnicode(text) => listener.on_input_unicode(text),
                    HostCallbackItem::Clipboard { seq_hash, text } => {
                        listener.on_clipboard(seq_hash, text)
                    }
                    HostCallbackItem::RequestIdr(r) => listener.on_request_idr(r),
                    HostCallbackItem::DisplayConfig(dc) => listener.on_display_config(dc),
                    HostCallbackItem::QualityConfig(qc) => listener.on_quality_config(qc),
                    HostCallbackItem::SessionMode(sm) => listener.on_session_mode(sm),
                    HostCallbackItem::SystemAction(sa) => listener.on_system_action(sa),
                    HostCallbackItem::PreviewWatchChanged {
                        active,
                        max_bytes,
                        quality,
                    } => listener.on_preview_watch_changed(active, max_bytes, quality),
                });
            })
            .map_err(|e| FfiError::Transport {
                reason: format!("failed to spawn host callback thread: {e}"),
            })?;
        let thread_id = handle.thread().id();
        Ok(Self {
            state,
            thread_id,
            join_handle: Mutex::new(Some(handle)),
        })
    }

    fn push(&self, item: HostCallbackItem) {
        let mut inner = self.state.mutex.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return;
        }
        match item {
            HostCallbackItem::InputMouseAbs { x, y } => {
                inner.latest_mouse_abs = Some((x, y));
            }
            HostCallbackItem::PreviewWatchChanged {
                active,
                max_bytes,
                quality,
            } => {
                inner.latest_preview_watch = Some((active, max_bytes, quality));
            }
            HostCallbackItem::InputTouch(_) | HostCallbackItem::InputMouseWheel { .. }
                if inner.queue.len() >= MAX_COALESCIBLE_HOST_CB =>
            {
                if let Some(pos) = inner.queue.iter().position(|it| {
                    matches!(
                        it,
                        HostCallbackItem::InputTouch(_) | HostCallbackItem::InputMouseWheel { .. }
                    )
                }) {
                    inner.queue.remove(pos);
                }
                inner.queue.push_back(item);
            }
            other => {
                inner.queue.push_back(other);
            }
        }
        self.state.cvar.notify_one();
    }

    fn close_and_clear(&self) {
        let mut inner = self.state.mutex.lock().unwrap_or_else(|e| e.into_inner());
        inner.closed = true;
        inner.queue.clear();
        inner.latest_mouse_abs = None;
        inner.latest_preview_watch = None;
        self.state.cvar.notify_all();
    }
}

impl Drop for HostCallbackDispatcher {
    fn drop(&mut self) {
        self.close_and_clear();
        if thread::current().id() != self.thread_id
            && tokio::runtime::Handle::try_current().is_err()
        {
            if let Some(handle) = self
                .join_handle
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                let _ = handle.join();
            }
        }
    }
}

struct ActiveAndroidHost {
    handle: HostHandle,
    announce_status_tx: watch::Sender<HostAnnounceStatus>,
    preview_upload_tx: watch::Sender<Option<HostPreviewUpload>>,
    cb_dispatcher: Arc<HostCallbackDispatcher>,
    shutdown_tx: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn guard_cb(f: impl FnOnce()) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
}

/// Persistent Android Root host controller embedded inside the unified APK.
#[derive(uniffi::Object)]
pub struct AndroidHostController {
    _storage_dir: PathBuf,
    identity: IdentityKeypair,
    room_id: String,
    host_id_pub_hex: String,
    trust_repo: Arc<dyn TrustStoreRepository>,
    listener: Arc<dyn HostEventListener>,
    running: AtomicBool,
    lifecycle_mu: Mutex<()>,
    active: Mutex<Option<ActiveAndroidHost>>,
}

impl AndroidHostController {
    fn shutdown_active_locked(&self) {
        let taken = self.active.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.running.store(false, Ordering::Release);
        if let Some(mut host) = taken {
            host.cb_dispatcher.close_and_clear();
            let _ = host.shutdown_tx.send(true);
            host.handle.signal_shutdown();
            let _ = bridge::block_on(async move {
                let _ = tokio::time::timeout(Duration::from_millis(400), host.handle.shutdown())
                    .await;
                for mut t in host.tasks.drain(..) {
                    if tokio::time::timeout(Duration::from_millis(200), &mut t)
                        .await
                        .is_err()
                    {
                        t.abort();
                    }
                }
            });
            drop(host.cb_dispatcher);
        }
    }

    fn shutdown_active(&self) {
        let had_active = {
            let _lifecycle = self.lifecycle_mu.lock().unwrap_or_else(|e| e.into_inner());
            let had = self.active.lock().unwrap_or_else(|e| e.into_inner()).is_some();
            self.shutdown_active_locked();
            had
        };
        if had_active {
            let listener = Arc::clone(&self.listener);
            guard_cb(|| listener.on_host_state_changed(false, None, "已停止".into()));
        }
    }

    fn active_handle(&self) -> Option<HostHandle> {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|a| a.handle.clone())
    }
}

impl Drop for AndroidHostController {
    fn drop(&mut self) {
        if let Some(host) = self.active.lock().unwrap_or_else(|e| e.into_inner()).take() {
            host.cb_dispatcher.close_and_clear();
            let _ = host.shutdown_tx.send(true);
            host.handle.signal_shutdown();
            for t in host.tasks {
                t.abort();
            }
        }
    }
}

#[uniffi::export]
impl AndroidHostController {
    #[uniffi::constructor]
    pub fn new(
        storage_dir: String,
        listener: Box<dyn HostEventListener>,
    ) -> Result<Arc<Self>, FfiError> {
        if storage_dir.trim().is_empty() {
            return Err(FfiError::Storage {
                reason: "storage_dir must not be empty".into(),
            });
        }
        let dir = PathBuf::from(&storage_dir);
        if !dir.exists() {
            let mut b = fs::DirBuilder::new();
            b.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                b.mode(0o700);
            }
            b.create(&dir).map_err(|e| FfiError::Storage {
                reason: format!("failed to create storage_dir {}: {e}", dir.display()),
            })?;
        }
        let identity = load_or_create_host_identity_file(&dir.join(HOST_IDENTITY_FILE))?;
        let dev_id = identity.device_id();
        let room_id = format!("mob-{}", &dev_id[..dev_id.len().min(12)]);
        let host_id_pub_hex = hex::encode(identity.public_bytes());
        let trust_repo: Arc<dyn TrustStoreRepository> =
            Arc::new(FileTrustStoreRepo::new(dir.join(HOST_TRUST_FILE)));

        Ok(Arc::new(Self {
            _storage_dir: dir,
            identity,
            room_id,
            host_id_pub_hex,
            trust_repo,
            listener: Arc::from(listener),
            running: AtomicBool::new(false),
            lifecycle_mu: Mutex::new(()),
            active: Mutex::new(None),
        }))
    }

    pub fn room_id(&self) -> String {
        self.room_id.clone()
    }

    pub fn host_id_pub_hex(&self) -> String {
        self.host_id_pub_hex.clone()
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &self,
        relay_config: FfiRelayConfig,
        host_name: String,
        width: u16,
        height: u16,
        fps: u8,
        fec_mode: FfiFecMode,
        p2p_enabled: bool,
    ) -> Result<(), FfiError> {
        let endpoint = validate_ffi_relay_config(relay_config, false)?;
        let _lifecycle = self.lifecycle_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.shutdown_active_locked();

        let cb_dispatcher = Arc::new(HostCallbackDispatcher::spawn(Arc::clone(&self.listener))?);

        let transport_mode = if endpoint.is_noise_udp() {
            TransportMode::NoiseUdp
        } else {
            TransportMode::ForceQuic
        };
        let proto_fec = fec_mode.into();
        let connector = Arc::new(DefaultTransportConnector::new(Arc::new(
            NetworkRouteCache::default(),
        )));
        let acceptor = Arc::new(
            RelayHostAcceptor::new(
                self.room_id.clone(),
                endpoint.clone(),
                connector,
                transport_mode,
            )
            .with_fec_mode(proto_fec),
        );

        let cfg = SessionConfig {
            transport_mode,
            fec_mode: proto_fec,
            enable_lan_probe: p2p_enabled,
            allow_vps_key_auto_enroll: true,
            vps_enroll_relay_token: Some(endpoint.relay_token.clone()),
            ..Default::default()
        };

        let rt = bridge::runtime()?;
        let (handle, mut event_rx, manager_task) = {
            let _guard = rt.enter();
            HostSessionManager::start(
                self.room_id.clone(),
                self.identity.clone(),
                Arc::clone(&self.trust_repo),
                acceptor,
                cfg,
            )?
        };

        let clean_name = {
            let t = host_name.trim();
            if t.is_empty() {
                "Android-Host".to_owned()
            } else {
                t.chars().take(64).collect()
            }
        };
        let (announce_status_tx, announce_status_rx) = watch::channel(HostAnnounceStatus {
            room_id: self.room_id.clone(),
            host_name: clean_name,
            host_id_pub: self.identity.public_bytes(),
            width: width.max(2),
            height: height.max(2),
            fps: fps.max(1),
            in_session: false,
            active_client_name: None,
            locked: false,
            screen_state: HostScreenState::Active,
            platform: HostPlatform::Android,
        });
        let (preview_directive_tx, mut preview_directive_rx) =
            watch::channel(PreviewWatchDirective::default());
        let (preview_upload_tx, preview_upload_rx) =
            watch::channel::<Option<HostPreviewUpload>>(None);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let ann_ep = endpoint.clone();
        let ann_shutdown = shutdown_rx.clone();
        let ann_task = rt.spawn(async move {
            run_host_directory_announcer_with_directive(
                ann_ep,
                announce_status_rx,
                preview_directive_tx,
                preview_upload_rx,
                ann_shutdown,
            )
            .await;
        });

        let preview_cb = Arc::clone(&cb_dispatcher);
        let mut prev_shutdown = shutdown_rx.clone();
        let prev_task = rt.spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    r = prev_shutdown.changed() => {
                        if r.is_err() || *prev_shutdown.borrow() {
                            break;
                        }
                    }
                    ch = preview_directive_rx.changed() => {
                        if ch.is_err() {
                            break;
                        }
                        let dir = *preview_directive_rx.borrow_and_update();
                        preview_cb.push(HostCallbackItem::PreviewWatchChanged {
                            active: dir.active,
                            max_bytes: dir.max_preview_bytes.min(u32::MAX as usize) as u32,
                            quality: dir.quality.as_str().to_owned(),
                        });
                    }
                }
            }
        });

        let ev_cb = Arc::clone(&cb_dispatcher);
        let ev_status_tx = announce_status_tx.clone();
        let mut ev_shutdown = shutdown_rx.clone();
        let ev_task = rt.spawn(async move {
            let mut preview_peer_name: Option<String> = None;
            let mut active_peer_name: Option<String> = None;
            loop {
                tokio::select! {
                    biased;
                    r = ev_shutdown.changed() => {
                        if r.is_err() || *ev_shutdown.borrow() {
                            break;
                        }
                    }
                    ev_opt = event_rx.recv() => {
                        let Some(ev) = ev_opt else {
                            break;
                        };
                        match ev {
                            SessionEvent::PeerAuthenticated { device_name, is_preview, .. } => {
                                if is_preview {
                                    preview_peer_name = Some(device_name);
                                } else {
                                    active_peer_name = Some(device_name.clone());
                                    ev_status_tx.send_modify(|s| {
                                        s.in_session = true;
                                        s.active_client_name = Some(device_name.clone());
                                    });
                                    ev_cb.push(HostCallbackItem::StateChanged {
                                        running: true,
                                        connected_client: Some(device_name.clone()),
                                        status_text: format!("已连接：{device_name}"),
                                    });
                                }
                            }
                            SessionEvent::StateChanged(st) => {
                                if matches!(
                                    st,
                                    SessionState::Disconnected
                                        | SessionState::Failed { .. }
                                        | SessionState::Replaced
                                ) {
                                    preview_peer_name = None;
                                    active_peer_name = None;
                                    ev_status_tx.send_modify(|s| {
                                        s.in_session = false;
                                        s.active_client_name = None;
                                    });
                                    ev_cb.push(HostCallbackItem::StateChanged {
                                        running: true,
                                        connected_client: None,
                                        status_text: "待机中".into(),
                                    });
                                }
                            }
                            SessionEvent::Input(inp) => match inp {
                                InputEvent::TouchEvent(te) => {
                                    let pts: Vec<FfiTouchPoint> =
                                        te.points.into_iter().map(Into::into).collect();
                                    ev_cb.push(HostCallbackItem::InputTouch(pts));
                                }
                                InputEvent::MouseMoveAbs(m) => {
                                    ev_cb.push(HostCallbackItem::InputMouseAbs { x: m.x, y: m.y });
                                }
                                InputEvent::MouseButton(b) => {
                                    ev_cb.push(HostCallbackItem::InputMouseButton {
                                        button: b.button.into(),
                                        pressed: b.pressed,
                                    });
                                }
                                InputEvent::MouseWheel(w) => {
                                    ev_cb.push(HostCallbackItem::InputMouseWheel {
                                        dx: w.dx,
                                        dy: w.dy,
                                    });
                                }
                                InputEvent::KeyEvent(k) => {
                                    ev_cb.push(HostCallbackItem::InputKey {
                                        scancode: k.scancode,
                                        vk: k.vk,
                                        pressed: k.pressed,
                                        modifiers: k.modifiers,
                                    });
                                }
                                InputEvent::UnicodeText(u) => {
                                    ev_cb.push(HostCallbackItem::InputUnicode(u.text));
                                }
                                InputEvent::MouseMoveRel(_) => {}
                            },
                            SessionEvent::Clipboard(cb) => {
                                ev_cb.push(HostCallbackItem::Clipboard {
                                    seq_hash: cb.seq_hash,
                                    text: cb.text,
                                });
                            }
                            SessionEvent::IdrRequested { reason } => {
                                ev_cb.push(HostCallbackItem::RequestIdr(reason.into()));
                            }
                            SessionEvent::DisplayConfig(dc) => {
                                ev_cb.push(HostCallbackItem::DisplayConfig(dc.into()));
                            }
                            SessionEvent::QualityConfig(qc) => {
                                ev_cb.push(HostCallbackItem::QualityConfig(qc.into()));
                            }
                            SessionEvent::SessionModeChanged(sm) => {
                                if sm.mode == SessionMode::Interactive {
                                    if active_peer_name.is_none() {
                                        let name = preview_peer_name
                                            .clone()
                                            .unwrap_or_else(|| "客户端".into());
                                        active_peer_name = Some(name.clone());
                                        ev_status_tx.send_modify(|s| {
                                            s.in_session = true;
                                            s.active_client_name = Some(name.clone());
                                        });
                                        ev_cb.push(HostCallbackItem::StateChanged {
                                            running: true,
                                            connected_client: Some(name.clone()),
                                            status_text: format!("已连接：{name}"),
                                        });
                                    }
                                } else {
                                    active_peer_name = None;
                                    ev_status_tx.send_modify(|s| {
                                        s.in_session = false;
                                        s.active_client_name = None;
                                    });
                                    ev_cb.push(HostCallbackItem::StateChanged {
                                        running: true,
                                        connected_client: None,
                                        status_text: "待机中".into(),
                                    });
                                }
                                ev_cb.push(HostCallbackItem::SessionMode(sm.into()));
                            }
                            SessionEvent::SystemAction(sa) => {
                                ev_cb.push(HostCallbackItem::SystemAction(sa.into()));
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        cb_dispatcher.push(HostCallbackItem::StateChanged {
            running: true,
            connected_client: None,
            status_text: "待机中".into(),
        });
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveAndroidHost {
            handle,
            announce_status_tx,
            preview_upload_tx,
            cb_dispatcher,
            shutdown_tx,
            tasks: vec![manager_task, ann_task, prev_task, ev_task],
        });
        self.running.store(true, Ordering::Release);
        Ok(())
    }

    pub fn stop(&self) {
        self.shutdown_active();
    }

    pub fn send_video_config(
        &self,
        codec: FfiVideoCodec,
        width: u16,
        height: u16,
        fps: u8,
        extradata: Vec<u8>,
    ) -> Result<(), FfiError> {
        let Some(handle) = self.active_handle() else {
            return Ok(());
        };
        if !matches!(handle.state(), SessionState::Connected { .. }) {
            return Ok(());
        }
        let cfg = VideoConfig {
            codec: codec.into(),
            width,
            height,
            fps,
            extradata,
            is_dual_atlas: false,
        };
        let sess = handle.session().clone();
        match bridge::block_on(async move {
            tokio::time::timeout(MEDIA_SEND_TIMEOUT, sess.send_video_config(cfg)).await
        })? {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Err(FfiError::Timeout {
                reason: "send_video_config timed out".into(),
            }),
        }
    }

    pub fn send_video_frame(
        &self,
        timestamp_us: u64,
        is_idr: bool,
        data: Vec<u8>,
    ) -> Result<(), FfiError> {
        let Some(handle) = self.active_handle() else {
            return Ok(());
        };
        if !matches!(handle.state(), SessionState::Connected { .. }) {
            return Ok(());
        }
        let _ = timestamp_us;
        let frame = VideoFrame { is_idr, data };
        handle
            .session()
            .try_send_media(FramePayload::VideoFrame(frame))
            .map_err(Into::into)
    }

    pub fn update_host_status(
        &self,
        width: u16,
        height: u16,
        fps: u8,
        locked: bool,
        screen_state: FfiHostScreenState,
    ) {
        if let Some(active) = self.active.lock().unwrap().as_ref() {
            let proto_state: HostScreenState = screen_state.into();
            active.announce_status_tx.send_modify(|s| {
                if width >= 2 {
                    s.width = width;
                }
                if height >= 2 {
                    s.height = height;
                }
                if fps >= 1 {
                    s.fps = fps;
                }
                s.locked = locked;
                s.screen_state = proto_state;
            });
        }
    }

    pub fn send_host_lock_state(
        &self,
        locked: bool,
        service_ready: bool,
        status_hint: Option<String>,
    ) -> Result<(), FfiError> {
        let Some(handle) = self.active_handle() else {
            return Ok(());
        };
        if !matches!(handle.state(), SessionState::Connected { .. }) {
            return Ok(());
        }
        let state = HostLockState {
            locked,
            service_ready,
            status_hint,
            uipi_blocked_seq: 0,
        };
        let sess = handle.session().clone();
        match bridge::block_on(async move {
            tokio::time::timeout(CTRL_SEND_TIMEOUT, sess.send_host_lock_state(state)).await
        })? {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Err(FfiError::Timeout {
                reason: "send_host_lock_state timed out".into(),
            }),
        }
    }

    pub fn send_clipboard(&self, seq_hash: u64, text: String) -> Result<(), FfiError> {
        let Some(handle) = self.active_handle() else {
            return Ok(());
        };
        if !matches!(handle.state(), SessionState::Connected { .. }) {
            return Ok(());
        }
        let sync = ClipboardSync { seq_hash, text };
        sync.validate()?;
        let sess = handle.session().clone();
        match bridge::block_on(async move {
            tokio::time::timeout(CTRL_SEND_TIMEOUT, sess.send_clipboard(sync)).await
        })? {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Err(FfiError::Timeout {
                reason: "send_clipboard timed out".into(),
            }),
        }
    }

    pub fn publish_preview_jpeg(
        &self,
        width: u16,
        height: u16,
        locked: bool,
        screen_state: FfiHostScreenState,
        jpeg_bytes: Vec<u8>,
    ) {
        if let Some(active) = self.active.lock().unwrap().as_ref() {
            let proto_state: HostScreenState = screen_state.into();
            let _ = active.preview_upload_tx.send(Some(HostPreviewUpload {
                screen_state: proto_state,
                locked,
                width,
                height,
                captured_at_ms: unix_now_ms(),
                jpeg_bytes: if jpeg_bytes.is_empty() {
                    None
                } else {
                    Some(jpeg_bytes)
                },
            }));
        }
    }
}
