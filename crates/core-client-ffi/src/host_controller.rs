//! UniFFI-exported Android Root Host controller hosting an `android`-platform peer inside the
//! same unified APK using `core-client`'s `HostSessionManager` and Noise-UDP 0-RTT directory.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;
use tokio::task::JoinHandle;

use core_client::{
    run_host_directory_announcer_with_directive, FileTrustStoreRepo, HostAnnounceStatus,
    HostHandle, HostPreviewUpload, HostScreenState, HostSessionManager, InputEvent,
    PreviewWatchDirective, RelayHostAcceptor, SessionConfig, SessionEvent, SessionState,
    TrustStoreRepository,
};
use core_proto::{
    ClipboardSync, HostLockState, HostPlatform, IdentityKeypair, VideoConfig, VideoFrame,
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

struct ActiveAndroidHost {
    handle: HostHandle,
    announce_status_tx: watch::Sender<HostAnnounceStatus>,
    preview_upload_tx: watch::Sender<Option<HostPreviewUpload>>,
    shutdown_tx: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn write_identity_atomic(path: &Path, secret: &[u8; 32]) -> Result<(), FfiError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            let mut b = fs::DirBuilder::new();
            b.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                b.mode(0o700);
            }
            b.create(parent).map_err(|e| FfiError::Storage {
                reason: format!("failed to create dir {}: {e}", parent.display()),
            })?;
        }
    }
    let tmp_path = path.with_extension("tmp");
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp_path).map_err(|e| FfiError::Storage {
        reason: format!("failed to create {}: {e}", tmp_path.display()),
    })?;
    file.write_all(secret).map_err(|e| FfiError::Storage {
        reason: format!("failed to write {}: {e}", tmp_path.display()),
    })?;
    file.sync_all().map_err(|e| FfiError::Storage {
        reason: format!("failed to sync {}: {e}", tmp_path.display()),
    })?;
    drop(file);
    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        FfiError::Storage {
            reason: format!("failed to rename identity file: {e}"),
        }
    })?;
    Ok(())
}

fn load_or_create_host_identity(path: &Path) -> Result<IdentityKeypair, FfiError> {
    if path.exists() {
        let raw = fs::read(path).map_err(|e| FfiError::Storage {
            reason: format!("failed to read {}: {e}", path.display()),
        })?;
        if raw.len() == 32 {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&raw);
            return Ok(IdentityKeypair::from_secret_bytes(arr));
        }
    }
    let id = IdentityKeypair::generate();
    write_identity_atomic(path, &id.secret_bytes())?;
    Ok(id)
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
    active: Mutex<Option<ActiveAndroidHost>>,
}

impl AndroidHostController {
    fn shutdown_active(&self) {
        let taken = self.active.lock().unwrap().take();
        self.running.store(false, Ordering::Release);
        if let Some(mut host) = taken {
            let _ = host.shutdown_tx.send(true);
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
            let listener = Arc::clone(&self.listener);
            guard_cb(|| listener.on_host_state_changed(false, None, "已停止".into()));
        }
    }

    fn active_handle(&self) -> Option<HostHandle> {
        self.active.lock().unwrap().as_ref().map(|a| a.handle.clone())
    }
}

impl Drop for AndroidHostController {
    fn drop(&mut self) {
        if let Some(host) = self.active.lock().unwrap().take() {
            let _ = host.shutdown_tx.send(true);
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
        let identity = load_or_create_host_identity(&dir.join(HOST_IDENTITY_FILE))?;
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
        self.shutdown_active();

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

        let preview_listener = Arc::clone(&self.listener);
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
                        let l = Arc::clone(&preview_listener);
                        guard_cb(|| {
                            l.on_preview_watch_changed(
                                dir.active,
                                dir.max_preview_bytes.min(u32::MAX as usize) as u32,
                                dir.quality.as_str().to_owned(),
                            );
                        });
                    }
                }
            }
        });

        let ev_listener = Arc::clone(&self.listener);
        let ev_status_tx = announce_status_tx.clone();
        let mut ev_shutdown = shutdown_rx.clone();
        let ev_task = rt.spawn(async move {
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
                                if !is_preview {
                                    ev_status_tx.send_modify(|s| {
                                        s.in_session = true;
                                        s.active_client_name = Some(device_name.clone());
                                    });
                                    let l = Arc::clone(&ev_listener);
                                    let name_c = device_name.clone();
                                    guard_cb(|| {
                                        l.on_host_state_changed(
                                            true,
                                            Some(name_c),
                                            format!("已连接：{device_name}"),
                                        );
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
                                    ev_status_tx.send_modify(|s| {
                                        s.in_session = false;
                                        s.active_client_name = None;
                                    });
                                    let l = Arc::clone(&ev_listener);
                                    guard_cb(|| {
                                        l.on_host_state_changed(true, None, "待机中".into());
                                    });
                                }
                            }
                            SessionEvent::Input(inp) => {
                                let l = Arc::clone(&ev_listener);
                                match inp {
                                    InputEvent::TouchEvent(te) => {
                                        let pts: Vec<FfiTouchPoint> =
                                            te.points.into_iter().map(Into::into).collect();
                                        guard_cb(|| l.on_input_touch(pts));
                                    }
                                    InputEvent::MouseMoveAbs(m) => {
                                        guard_cb(|| l.on_input_mouse_abs(m.x, m.y));
                                    }
                                    InputEvent::MouseButton(b) => {
                                        let btn: FfiMouseButton = b.button.into();
                                        guard_cb(|| l.on_input_mouse_button(btn, b.pressed));
                                    }
                                    InputEvent::MouseWheel(w) => {
                                        guard_cb(|| l.on_input_mouse_wheel(w.dx, w.dy));
                                    }
                                    InputEvent::KeyEvent(k) => {
                                        guard_cb(|| {
                                            l.on_input_key(k.scancode, k.vk, k.pressed, k.modifiers)
                                        });
                                    }
                                    InputEvent::UnicodeText(u) => {
                                        guard_cb(|| l.on_input_unicode(u.text));
                                    }
                                    InputEvent::MouseMoveRel(_) => {}
                                }
                            }
                            SessionEvent::Clipboard(cb) => {
                                let l = Arc::clone(&ev_listener);
                                guard_cb(|| l.on_clipboard(cb.seq_hash, cb.text));
                            }
                            SessionEvent::IdrRequested { reason } => {
                                let l = Arc::clone(&ev_listener);
                                let ffi_reason: FfiIdrReason = reason.into();
                                guard_cb(|| l.on_request_idr(ffi_reason));
                            }
                            SessionEvent::DisplayConfig(dc) => {
                                let l = Arc::clone(&ev_listener);
                                let ffi_dc: FfiDisplayConfig = dc.into();
                                guard_cb(|| l.on_display_config(ffi_dc));
                            }
                            SessionEvent::QualityConfig(qc) => {
                                let l = Arc::clone(&ev_listener);
                                let ffi_qc: FfiQualityConfig = qc.into();
                                guard_cb(|| l.on_quality_config(ffi_qc));
                            }
                            SessionEvent::SessionModeChanged(sm) => {
                                let l = Arc::clone(&ev_listener);
                                let ffi_sm: FfiSessionModeConfig = sm.into();
                                guard_cb(|| l.on_session_mode(ffi_sm));
                            }
                            SessionEvent::SystemAction(sa) => {
                                let l = Arc::clone(&ev_listener);
                                let ffi_sa: FfiSystemAction = sa.into();
                                guard_cb(|| l.on_system_action(ffi_sa));
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        *self.active.lock().unwrap() = Some(ActiveAndroidHost {
            handle,
            announce_status_tx,
            preview_upload_tx,
            shutdown_tx,
            tasks: vec![manager_task, ann_task, prev_task, ev_task],
        });
        self.running.store(true, Ordering::Release);
        let l = Arc::clone(&self.listener);
        guard_cb(|| l.on_host_state_changed(true, None, "待机中".into()));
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
        bridge::block_on(async move {
            let _ = tokio::time::timeout(MEDIA_SEND_TIMEOUT, sess.send_video_config(cfg)).await;
        })?;
        Ok(())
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
        let sess = handle.session().clone();
        bridge::block_on(async move {
            let _ = tokio::time::timeout(MEDIA_SEND_TIMEOUT, sess.send_video_frame(frame)).await;
        })?;
        Ok(())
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
        bridge::block_on(async move {
            let _ = tokio::time::timeout(CTRL_SEND_TIMEOUT, sess.send_host_lock_state(state)).await;
        })?;
        Ok(())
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
        bridge::block_on(async move {
            let _ = tokio::time::timeout(CTRL_SEND_TIMEOUT, sess.send_clipboard(sync)).await;
        })?;
        Ok(())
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
