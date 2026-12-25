use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use tokio::task::JoinHandle;

use core_client::{
    clear_relay_config_uri, discover_online_hosts, enroll_with_vps_key, fetch_relay_geo_policy,
    load_relay_config_uri, run_directory_watcher_with_quality, save_relay_config_uri,
    set_relay_geo_policy, ClientCredential, ClientError, ClientSession, CredentialStore,
    FileCredentialStore, InMemoryCredentialStore, PreviewQualityPreset, SessionConfig,
    SessionHandle, SessionState,
};
use core_proto::frame::MAX_UNICODE_TEXT_LEN;
use core_proto::{
    ClipboardSync, DisplayConfig, KeyEvent, MediaAck, MouseButtonEvent, MouseMoveAbs,
    MouseMoveRel, MouseWheel, QualityConfig, SessionMode, SessionModeConfig, SystemAction,
    TouchEvent,
};
use core_transport::{DefaultTransportConnector, NetworkRouteCache, SendMetrics, TransportConnector};

use crate::bridge::{
    self, forward_session_events, CallbackDispatcher, CallbackItem, DirectoryCallbackDispatcher,
    DirectoryWatcherListener, RateTracker, SessionListener,
};
use crate::error::FfiError;
use crate::pairing::{
    execute_pair_with_bundle, execute_pair_with_code, parse_transport_mode,
    validate_ffi_relay_config,
};
use crate::types::{
    FfiClientCapabilities, FfiDisplayConfig, FfiFecMode, FfiGeoPolicyMode, FfiHostLockState,
    FfiIdrReason, FfiMonitorList, FfiMouseButton, FfiOnlineHost, FfiPairedHost, FfiQualityConfig,
    FfiRelayConfig, FfiRelayGeoPolicyStatus, FfiSavedRelayConfig, FfiSessionModeConfig,
    FfiSessionState, FfiSessionStats, FfiSystemAction, FfiTouchPoint, FfiTransportMode,
};

const SEND_TIMEOUT: Duration = Duration::from_secs(5);
const DISCONNECT_WAIT_TIMEOUT: Duration = Duration::from_millis(300);

struct ActiveSession {
    handle: SessionHandle,
    session_task: JoinHandle<()>,
    forwarder_task: JoinHandle<()>,
}

struct ActiveDirectoryWatch {
    stop_tx: tokio::sync::watch::Sender<bool>,
    quality_tx: tokio::sync::watch::Sender<PreviewQualityPreset>,
    cb_dispatcher: Arc<DirectoryCallbackDispatcher>,
    task: JoinHandle<()>,
}

fn shutdown_active_session(mut active: ActiveSession) {
    let _ = bridge::block_on(async {
        let _ = tokio::time::timeout(
            Duration::from_millis(100),
            active.handle.disconnect(),
        )
        .await;
        if tokio::time::timeout(DISCONNECT_WAIT_TIMEOUT, &mut active.session_task)
            .await
            .is_err()
        {
            active.session_task.abort();
            let _ = tokio::time::timeout(Duration::from_millis(50), &mut active.session_task).await;
        }
        if tokio::time::timeout(Duration::from_millis(150), &mut active.forwarder_task)
            .await
            .is_err()
        {
            active.forwarder_task.abort();
            let _ =
                tokio::time::timeout(Duration::from_millis(50), &mut active.forwarder_task).await;
        }
    });
}

fn abort_or_close_session(handle: SessionHandle, mut session_task: JoinHandle<()>) {
    let _ = bridge::block_on(async {
        let _ = tokio::time::timeout(Duration::from_millis(100), handle.disconnect()).await;
        if tokio::time::timeout(DISCONNECT_WAIT_TIMEOUT, &mut session_task)
            .await
            .is_err()
        {
            session_task.abort();
            let _ = tokio::time::timeout(Duration::from_millis(50), &mut session_task).await;
        }
    });
}

/// UniFFI-exported stateful controller managing client identity, pairing credentials,
/// transport selection, session lifecycle, event callbacks, and input/control senders.
#[derive(uniffi::Object)]
pub struct SessionController {
    storage_dir: Option<PathBuf>,
    mem_relay_uri: RwLock<Option<String>>,
    store: Arc<dyn CredentialStore>,
    connector: Arc<dyn TransportConnector>,
    dispatcher: Arc<CallbackDispatcher>,
    config: RwLock<SessionConfig>,
    active: Mutex<Option<ActiveSession>>,
    directory_watch: Mutex<Option<ActiveDirectoryWatch>>,
    desired_preview_quality: RwLock<PreviewQualityPreset>,
    lifecycle_gen: Arc<AtomicU64>,
    last_state: Arc<RwLock<FfiSessionState>>,
    last_monitors: Arc<RwLock<FfiMonitorList>>,
    last_lock_state: Arc<RwLock<FfiHostLockState>>,
    last_video_dual_atlas: Arc<AtomicBool>,
    direct_video_pull_enabled: Arc<AtomicBool>,
    direct_video_queue: Arc<crate::direct_pull::DirectVideoQueue>,
    direct_video_queue_handle: u64,
    last_room_id: RwLock<Option<String>>,
    rate_tracker: Arc<Mutex<RateTracker>>,
}

impl SessionController {
    /// Rust-only constructor allowing tests to inject a custom `CredentialStore`,
    /// `TransportConnector`, and `SessionConfig`.
    pub fn new_with_connector(
        store: Arc<dyn CredentialStore>,
        connector: Arc<dyn TransportConnector>,
        config: SessionConfig,
        listener: Box<dyn SessionListener>,
    ) -> Result<Arc<Self>, FfiError> {
        Self::new_with_storage_and_connector(None, store, connector, config, listener)
    }

    fn new_with_storage_and_connector(
        storage_dir: Option<PathBuf>,
        store: Arc<dyn CredentialStore>,
        connector: Arc<dyn TransportConnector>,
        config: SessionConfig,
        listener: Box<dyn SessionListener>,
    ) -> Result<Arc<Self>, FfiError> {
        let _ = store.load_or_create_identity()?;
        let dispatcher = Arc::new(CallbackDispatcher::spawn(Arc::from(listener))?);
        let direct_video_queue = Arc::new(crate::direct_pull::DirectVideoQueue::new());
        let direct_video_queue_handle =
            crate::direct_pull::register_queue(Arc::clone(&direct_video_queue));
        Ok(Arc::new(Self {
            storage_dir,
            mem_relay_uri: RwLock::new(None),
            store,
            connector,
            dispatcher,
            config: RwLock::new(config),
            active: Mutex::new(None),
            directory_watch: Mutex::new(None),
            desired_preview_quality: RwLock::new(PreviewQualityPreset::Hd),
            lifecycle_gen: Arc::new(AtomicU64::new(0)),
            last_state: Arc::new(RwLock::new(FfiSessionState::Disconnected)),
            last_monitors: Arc::new(RwLock::new(FfiMonitorList::default())),
            last_lock_state: Arc::new(RwLock::new(FfiHostLockState::default())),
            last_video_dual_atlas: Arc::new(AtomicBool::new(false)),
            direct_video_pull_enabled: Arc::new(AtomicBool::new(false)),
            direct_video_queue,
            direct_video_queue_handle,
            last_room_id: RwLock::new(None),
            rate_tracker: Arc::new(Mutex::new(RateTracker::new())),
        }))
    }

    fn set_state_and_emit_for_gen(
        &self,
        my_gen: u64,
        next_state: FfiSessionState,
        force_emit: bool,
    ) -> bool {
        let mut state_guard = self.last_state.write().unwrap();
        if self.lifecycle_gen.load(Ordering::SeqCst) != my_gen {
            return false;
        }
        if !force_emit && *state_guard == next_state {
            return false;
        }
        *state_guard = next_state.clone();
        self.dispatcher
            .push_for_gen(my_gen, CallbackItem::StateChanged(next_state));
        true
    }

    fn connect_with_credential(
        &self,
        cred: ClientCredential,
        identity: core_proto::IdentityKeypair,
    ) -> Result<(), FfiError> {
        self.connect_with_credential_and_mode(cred, identity, None)
    }

    fn connect_with_credential_and_mode(
        &self,
        cred: ClientCredential,
        identity: core_proto::IdentityKeypair,
        initial_session_mode: Option<SessionModeConfig>,
    ) -> Result<(), FfiError> {
        let is_preview = initial_session_mode
            .as_ref()
            .is_some_and(|m| m.mode == SessionMode::Preview);
        if !is_preview {
            self.stop_directory_watch();
        }
        let my_gen = self.lifecycle_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let mut purged_state = self.dispatcher.purge_before_gen(my_gen);
        self.direct_video_queue.purge_before_gen(my_gen);
        self.direct_video_queue.reopen();
        if let Some(prev_active) = self.active.lock().unwrap().take() {
            shutdown_active_session(prev_active);
        }

        if self.lifecycle_gen.load(Ordering::SeqCst) != my_gen {
            return Err(FfiError::Transport {
                reason: "connect superseded by concurrent lifecycle operation".into(),
            });
        }
        purged_state |= self.dispatcher.purge_before_gen(my_gen);
        self.direct_video_queue.purge_before_gen(my_gen);
        self.last_video_dual_atlas.store(false, Ordering::Release);

        {
            let mut room_guard = self.last_room_id.write().unwrap();
            if self.lifecycle_gen.load(Ordering::SeqCst) != my_gen {
                return Err(FfiError::Transport {
                    reason: "connect superseded by concurrent lifecycle operation".into(),
                });
            }
            *room_guard = Some(cred.room_id.clone());
        }
        {
            let mut monitors_guard = self.last_monitors.write().unwrap();
            if self.lifecycle_gen.load(Ordering::SeqCst) != my_gen {
                return Err(FfiError::Transport {
                    reason: "connect superseded by concurrent lifecycle operation".into(),
                });
            }
            *monitors_guard = FfiMonitorList::default();
        }
        {
            let mut lock_guard = self.last_lock_state.write().unwrap();
            if self.lifecycle_gen.load(Ordering::SeqCst) != my_gen {
                return Err(FfiError::Transport {
                    reason: "connect superseded by concurrent lifecycle operation".into(),
                });
            }
            *lock_guard = FfiHostLockState::default();
        }
        {
            let mut rt_guard = self.rate_tracker.lock().unwrap();
            if self.lifecycle_gen.load(Ordering::SeqCst) != my_gen {
                return Err(FfiError::Transport {
                    reason: "connect superseded by concurrent lifecycle operation".into(),
                });
            }
            rt_guard.reset();
        }

        let mut cfg = self.config.read().unwrap().clone();
        if cred.relay_config.is_noise_udp() {
            cfg.transport_mode = if cfg.transport_mode == core_transport::TransportMode::NoiseUdp {
                core_transport::TransportMode::NoiseUdp
            } else {
                core_transport::TransportMode::Auto
            };
        }
        cfg.initial_session_mode = initial_session_mode;
        if is_preview {
            cfg.reconnect.enabled = false;
        }
        let rt = bridge::runtime()?;

        let connect_res = {
            let _guard = rt.enter();
            ClientSession::connect(cred, identity, Arc::clone(&self.connector), cfg)
        };
        let (handle, event_rx, session_task) = match connect_res {
            Ok(parts) => parts,
            Err(e) => {
                self.set_state_and_emit_for_gen(my_gen, FfiSessionState::Disconnected, purged_state);
                return Err(e.into());
            }
        };

        let mut active_guard = self.active.lock().unwrap();
        if self.lifecycle_gen.load(Ordering::SeqCst) != my_gen {
            drop(active_guard);
            abort_or_close_session(handle, session_task);
            return Err(FfiError::Transport {
                reason: "connect superseded by concurrent lifecycle operation".into(),
            });
        }

        let forwarder_task = rt.spawn(forward_session_events(
            event_rx,
            Arc::clone(&self.dispatcher),
            Arc::clone(&self.last_state),
            Arc::clone(&self.last_monitors),
            Arc::clone(&self.last_lock_state),
            Arc::clone(&self.last_video_dual_atlas),
            Arc::clone(&self.direct_video_pull_enabled),
            Arc::clone(&self.direct_video_queue),
            Arc::clone(&self.rate_tracker),
            Arc::clone(&self.lifecycle_gen),
            my_gen,
        ));

        *active_guard = Some(ActiveSession {
            handle,
            session_task,
            forwarder_task,
        });
        Ok(())
    }

    fn active_session_handle(&self) -> Option<SessionHandle> {
        self.active
            .lock()
            .unwrap()
            .as_ref()
            .map(|a| a.handle.clone())
    }

    fn require_connected_handle(&self) -> Result<SessionHandle, FfiError> {
        let guard = self.active.lock().unwrap();
        let Some(active) = guard.as_ref() else {
            return Err(FfiError::NotConnected);
        };
        if !matches!(active.handle.state(), SessionState::Connected { .. }) {
            return Err(FfiError::NotConnected);
        }
        Ok(active.handle.clone())
    }

    fn send_with_timeout<F>(&self, fut: F) -> Result<(), FfiError>
    where
        F: std::future::Future<Output = Result<SendMetrics, ClientError>> + Send,
    {
        let res = bridge::block_on(async move { tokio::time::timeout(SEND_TIMEOUT, fut).await })?;
        match res {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Err(FfiError::Timeout {
                reason: "session send timed out".into(),
            }),
        }
    }

    fn begin_pairing_state(&self) -> Option<u64> {
        let active_guard = self.active.lock().unwrap();
        if active_guard.is_some() {
            return None;
        }
        let gen = self.lifecycle_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let purged_state = self.dispatcher.purge_before_gen(gen);
        drop(active_guard);

        self.set_state_and_emit_for_gen(gen, FfiSessionState::Pairing, purged_state);
        Some(gen)
    }

    fn finish_pairing_state(&self, pair_gen: Option<u64>) {
        let Some(gen) = pair_gen else {
            return;
        };
        if self.active.lock().unwrap().is_some() {
            return;
        }
        self.set_state_and_emit_for_gen(gen, FfiSessionState::Disconnected, false);
    }
}

impl Drop for SessionController {
    fn drop(&mut self) {
        self.stop_directory_watch();
        self.dispatcher.close_and_clear();
        self.direct_video_queue.close_and_clear();
        crate::direct_pull::unregister_queue(self.direct_video_queue_handle);
        if let Some(active) = self.active.lock().unwrap().take() {
            active.session_task.abort();
            active.forwarder_task.abort();
        }
    }
}

#[uniffi::export]
impl SessionController {
    /// Creates a persistent `SessionController` storing Ed25519 identity and paired credentials
    /// under `<storage_dir>/credentials.postcard`.
    #[uniffi::constructor]
    pub fn new(
        storage_dir: String,
        listener: Box<dyn SessionListener>,
    ) -> Result<Arc<Self>, FfiError> {
        if storage_dir.trim().is_empty() {
            return Err(FfiError::Storage {
                reason: "storage_dir must not be empty".into(),
            });
        }
        let dir = PathBuf::from(&storage_dir);
        if !dir.exists() {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(&dir).map_err(|e| FfiError::Storage {
                reason: format!("failed to create storage_dir '{}': {e}", dir.display()),
            })?;
        }
        let store: Arc<dyn CredentialStore> =
            Arc::new(FileCredentialStore::new(dir.join("credentials.postcard")));
        let connector: Arc<dyn TransportConnector> =
            Arc::new(DefaultTransportConnector::new(Arc::new(NetworkRouteCache::default())));
        let cfg = SessionConfig {
            transport_mode: core_transport::TransportMode::ForceQuic,
            ..SessionConfig::default()
        };
        Self::new_with_storage_and_connector(
            Some(dir),
            store,
            connector,
            cfg,
            listener,
        )
    }

    /// Creates an ephemeral in-memory `SessionController` (useful for tests or transient sessions).
    #[uniffi::constructor]
    pub fn new_in_memory(listener: Box<dyn SessionListener>) -> Arc<Self> {
        let store: Arc<dyn CredentialStore> = Arc::new(InMemoryCredentialStore::new());
        let connector: Arc<dyn TransportConnector> =
            Arc::new(DefaultTransportConnector::new(Arc::new(NetworkRouteCache::default())));
        Self::new_with_connector(store, connector, SessionConfig::default(), listener)
            .expect("in-memory SessionController initialization cannot fail")
    }

    /// Returns this client's stable 16-char hex `device_id` derived from its Ed25519 public key.
    pub fn device_id(&self) -> Result<String, FfiError> {
        let identity = self.store.load_or_create_identity()?;
        Ok(identity.device_id())
    }

    /// Lists all paired hosts stored in the credential store.
    pub fn list_paired_hosts(&self) -> Result<Vec<FfiPairedHost>, FfiError> {
        let creds = self.store.list_credentials()?;
        Ok(creds.into_iter().map(FfiPairedHost::from).collect())
    }

    /// Saves a personal VPS `rp-cfg://v1/...` URI to persistent storage (or in-memory store).
    pub fn save_relay_config_uri(&self, uri: String) -> Result<FfiRelayConfig, FfiError> {
        let trimmed = uri.trim().to_owned();
        if let Some(ref dir) = self.storage_dir {
            let cfg = save_relay_config_uri(&dir.join("relay_config.txt"), &trimmed)?;
            Ok(FfiRelayConfig::from(cfg))
        } else {
            let cfg = core_proto::RelayEndpointConfig::from_uri(&trimmed)?;
            let allow_empty = self.config.read().unwrap().allow_empty_token_for_test;
            core_client::validate_endpoint_config(&cfg, allow_empty)?;
            *self.mem_relay_uri.write().unwrap() = Some(trimmed);
            Ok(FfiRelayConfig::from(cfg))
        }
    }

    /// Loads the saved personal VPS URI (`rp-udp://v1/...` or legacy `rp-cfg://v1/...`) and parsed config.
    pub fn load_saved_relay_config(&self) -> Result<Option<FfiSavedRelayConfig>, FfiError> {
        let loaded = if let Some(ref dir) = self.storage_dir {
            load_relay_config_uri(&dir.join("relay_config.txt"))?
        } else {
            let guard = self.mem_relay_uri.read().unwrap();
            match guard.as_deref() {
                Some(uri) => {
                    let cfg = core_proto::RelayEndpointConfig::from_uri(uri)?;
                    Some((uri.to_owned(), cfg))
                }
                None => None,
            }
        };
        Ok(loaded.map(|(uri, cfg)| {
            let addr = cfg.udp_addr().unwrap_or_default();
            let key_uri = cfg.to_key_uri().ok();
            FfiSavedRelayConfig {
                uri,
                addr,
                key_uri,
                config: FfiRelayConfig::from(cfg),
            }
        }))
    }

    /// Saves decoupled relay domain/address (`host` or `host:port`) and `rp-key://v1/...` key.
    ///
    /// Also accepts a combined `rp-udp://v1/...` or legacy `rp-cfg://v1/...` URI in either field,
    /// and allows editing `addr` alone when `key_uri` is blank (reusing the saved relay's key).
    pub fn save_relay_addr_and_key(
        &self,
        addr: String,
        key_uri: String,
    ) -> Result<FfiRelayConfig, FfiError> {
        let trimmed_addr = addr.trim();
        let trimmed_key = key_uri.trim();

        let cfg = if trimmed_key.starts_with(core_proto::RELAY_UDP_URI_PREFIX)
            || trimmed_key.starts_with(core_proto::RELAY_CONFIG_URI_PREFIX)
        {
            let parsed = core_proto::RelayEndpointConfig::from_uri(trimmed_key)?;
            if !trimmed_addr.is_empty() {
                parsed.with_addr(trimmed_addr)?
            } else {
                parsed
            }
        } else if trimmed_addr.starts_with(core_proto::RELAY_UDP_URI_PREFIX)
            || trimmed_addr.starts_with(core_proto::RELAY_CONFIG_URI_PREFIX)
        {
            core_proto::RelayEndpointConfig::from_uri(trimmed_addr)?
        } else if !trimmed_key.is_empty() {
            if trimmed_addr.is_empty() {
                return Err(FfiError::InvalidInput {
                    reason: "中继域名或地址不能为空".into(),
                });
            }
            core_proto::RelayEndpointConfig::from_key_and_addr(trimmed_key, trimmed_addr)?
        } else {
            if trimmed_addr.is_empty() {
                return Err(FfiError::InvalidInput {
                    reason: "请输入中继域名/地址或认证密钥".into(),
                });
            }
            let existing = self.load_saved_relay_config()?.ok_or_else(|| FfiError::InvalidInput {
                reason: "首次配置请粘贴 rp-key://v1/... 密钥".into(),
            })?;
            let existing_cfg = core_proto::RelayEndpointConfig::try_from(existing.config)?;
            existing_cfg.with_addr(trimmed_addr)?
        };

        let uri = cfg.to_uri()?;
        self.save_relay_config_uri(uri)
    }

    /// Updates adaptive RS-FEC parity mode (`Auto`, `Always`, or `Off`) for Noise-UDP media.
    pub fn set_fec_mode(&self, mode: FfiFecMode) {
        self.config.write().unwrap().fec_mode = mode.into();
    }

    /// Returns the currently configured adaptive RS-FEC parity mode.
    pub fn fec_mode(&self) -> FfiFecMode {
        self.config.read().unwrap().fec_mode.into()
    }

    /// Clears the saved personal VPS URI.
    pub fn clear_saved_relay_config(&self) -> Result<(), FfiError> {
        if let Some(ref dir) = self.storage_dir {
            clear_relay_config_uri(&dir.join("relay_config.txt"))?;
        }
        *self.mem_relay_uri.write().unwrap() = None;
        Ok(())
    }

    /// Queries the personal VPS `/v1/directory` for all online PCs sharing this `relay_config`.
    pub fn discover_online_hosts(
        &self,
        relay_config: FfiRelayConfig,
    ) -> Result<Vec<FfiOnlineHost>, FfiError> {
        let allow_empty = self.config.read().unwrap().allow_empty_token_for_test;
        let endpoint = validate_ffi_relay_config(relay_config, allow_empty)?;
        let hosts = bridge::block_on(async move {
            discover_online_hosts(&endpoint, Duration::from_secs(8)).await
        })??;
        Ok(hosts.into_iter().map(FfiOnlineHost::from).collect())
    }

    /// Starts a live `/v1/directory` watcher streaming online host updates and decrypted preview
    /// thumbnails to `listener` off Tokio worker threads. Stops any previously active watcher first.
    pub fn start_directory_watch(
        &self,
        relay_config: FfiRelayConfig,
        listener: Box<dyn DirectoryWatcherListener>,
    ) -> Result<(), FfiError> {
        let allow_empty = self.config.read().unwrap().allow_empty_token_for_test;
        let endpoint = validate_ffi_relay_config(relay_config, allow_empty)?;
        let rt = bridge::runtime()?;
        let cb_dispatcher = Arc::new(DirectoryCallbackDispatcher::spawn(Arc::from(listener))?);
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let initial_quality = *self.desired_preview_quality.read().unwrap();
        let (quality_tx, quality_rx) = tokio::sync::watch::channel(initial_quality);
        let cb_hosts = Arc::clone(&cb_dispatcher);
        let cb_prev = Arc::clone(&cb_dispatcher);

        let prev = {
            let mut watch_guard = self.directory_watch.lock().unwrap();
            let prev = watch_guard.take();
            if let Some(ref p) = prev {
                let _ = p.stop_tx.send(true);
                p.cb_dispatcher.close_and_clear();
                p.task.abort();
            }
            let task = rt.spawn(async move {
                run_directory_watcher_with_quality(
                    endpoint,
                    quality_rx,
                    stop_rx,
                    move |hosts| {
                        let mapped: Vec<FfiOnlineHost> =
                            hosts.into_iter().map(FfiOnlineHost::from).collect();
                        cb_hosts.push_hosts(mapped);
                    },
                    move |preview| {
                        cb_prev.push_preview(preview.into());
                    },
                )
                .await;
            });
            *watch_guard = Some(ActiveDirectoryWatch {
                stop_tx,
                quality_tx,
                cb_dispatcher,
                task,
            });
            prev
        };
        // Drop (and join) the previous callback thread outside `directory_watch` to avoid AB-BA deadlock.
        drop(prev);
        Ok(())
    }

    /// Updates the desired out-of-session home preview clarity tier (`"standard"`, `"hd"`, or
    /// `"ultra"`). If a directory watcher is active, propagates the update live without reconnect.
    pub fn set_preview_quality(&self, quality: String) {
        let preset = PreviewQualityPreset::from_wire_str(&quality);
        *self.desired_preview_quality.write().unwrap() = preset;
        if let Some(w) = self.directory_watch.lock().unwrap().as_ref() {
            let _ = w.quality_tx.send_if_modified(|cur| {
                if *cur != preset {
                    *cur = preset;
                    true
                } else {
                    false
                }
            });
        }
    }

    /// Stops any active `/v1/directory` live watcher immediately.
    pub fn stop_directory_watch(&self) {
        let prev = self.directory_watch.lock().unwrap().take();
        if let Some(prev) = prev {
            let _ = prev.stop_tx.send(true);
            prev.cb_dispatcher.close_and_clear();
            prev.task.abort();
            // Explicitly drop after `directory_watch` lock is released to prevent AB-BA deadlock.
            drop(prev);
        }
    }

    /// Queries the VPS `/v1/directory` for the active GeoIP access-guard policy & statistics.
    pub fn fetch_relay_geo_policy(
        &self,
        relay_config: FfiRelayConfig,
    ) -> Result<FfiRelayGeoPolicyStatus, FfiError> {
        let allow_empty = self.config.read().unwrap().allow_empty_token_for_test;
        let endpoint = validate_ffi_relay_config(relay_config, allow_empty)?;
        let status = bridge::block_on(async move {
            fetch_relay_geo_policy(&endpoint, Duration::from_secs(8)).await
        })??;
        Ok(status.into())
    }

    /// Updates the live VPS GeoIP access-guard policy (`Auto`, `BlockCn`, `BlockNonCn`, or `AllowAll`)
    /// over `/v1/directory` and returns the updated status snapshot.
    pub fn set_relay_geo_policy(
        &self,
        relay_config: FfiRelayConfig,
        mode: FfiGeoPolicyMode,
    ) -> Result<FfiRelayGeoPolicyStatus, FfiError> {
        let allow_empty = self.config.read().unwrap().allow_empty_token_for_test;
        let endpoint = validate_ffi_relay_config(relay_config, allow_empty)?;
        let status = bridge::block_on(async move {
            set_relay_geo_policy(&endpoint, mode.into(), Duration::from_secs(8)).await
        })??;
        Ok(status.into())
    }

    /// Connects to an online host discovered on the personal VPS.
    ///
    /// If no valid cached credential exists (or `force_enroll` is true), transparently performs
    /// VPS-Key X25519 enrollment (`VPSKEY`, no expiring pairing code) and immediately connects.
    /// Blocked/revoked devices remain strictly rejected by the host.
    pub fn connect_online_host(
        &self,
        relay_config: FfiRelayConfig,
        room_id: String,
        host_id_pub_hex: String,
        device_name: String,
        force_enroll: bool,
    ) -> Result<FfiPairedHost, FfiError> {
        if room_id.trim().is_empty() {
            return Err(FfiError::InvalidInput {
                reason: "room_id must not be empty".into(),
            });
        }
        let pub_bytes = hex::decode(host_id_pub_hex.trim()).map_err(|e| FfiError::InvalidInput {
            reason: format!("invalid host_id_pub_hex: {e}"),
        })?;
        let host_id_pub: [u8; 32] = pub_bytes.try_into().map_err(|_| FfiError::InvalidInput {
            reason: "host_id_pub_hex must decode to 32 bytes".into(),
        })?;

        let cfg = self.config.read().unwrap().clone();
        let endpoint = validate_ffi_relay_config(relay_config, cfg.allow_empty_token_for_test)?;
        let identity = self.store.load_or_create_identity()?;

        let cached = if !force_enroll {
            self.store
                .load_credential(&room_id)?
                .filter(|c| c.host_id_pub == host_id_pub)
        } else {
            None
        };

        let cred = if let Some(mut existing) = cached {
            if existing.relay_config != endpoint {
                existing.relay_config = endpoint;
                self.store.save_credential(&existing)?;
            }
            existing
        } else {
            let connector = Arc::clone(&self.connector);
            let store = Arc::clone(&self.store);
            let id_clone = identity.clone();
            let room_clone = room_id.clone();
            let clean_name = if device_name.trim().is_empty() {
                "Android".to_owned()
            } else {
                device_name.trim().chars().take(64).collect()
            };
            let pair_gen = self.begin_pairing_state();
            let res = bridge::block_on(async move {
                enroll_with_vps_key(
                    &endpoint,
                    &room_clone,
                    host_id_pub,
                    &id_clone,
                    &clean_name,
                    connector,
                    store.as_ref(),
                    &cfg,
                )
                .await
            });
            match res {
                Ok(Ok(cred)) => cred,
                Ok(Err(e)) => {
                    self.finish_pairing_state(pair_gen);
                    return Err(e.into());
                }
                Err(e) => {
                    self.finish_pairing_state(pair_gen);
                    return Err(e);
                }
            }
        };

        let paired = FfiPairedHost::from(cred.clone());
        self.connect_with_credential(cred, identity)?;
        Ok(paired)
    }

    /// Connects to an online host in read-only, non-preempting live preview mode while keeping
    /// the `/v1/directory` watcher alive and without mutating `self.config`.
    pub fn connect_online_host_preview(
        &self,
        relay_config: FfiRelayConfig,
        room_id: String,
        host_id_pub_hex: String,
        device_name: String,
        mode_config: FfiSessionModeConfig,
    ) -> Result<FfiPairedHost, FfiError> {
        if room_id.trim().is_empty() {
            return Err(FfiError::InvalidInput {
                reason: "room_id must not be empty".into(),
            });
        }
        let pub_bytes = hex::decode(host_id_pub_hex.trim()).map_err(|e| FfiError::InvalidInput {
            reason: format!("invalid host_id_pub_hex: {e}"),
        })?;
        let host_id_pub: [u8; 32] = pub_bytes.try_into().map_err(|_| FfiError::InvalidInput {
            reason: "host_id_pub_hex must decode to 32 bytes".into(),
        })?;

        let cfg = self.config.read().unwrap().clone();
        let endpoint = validate_ffi_relay_config(relay_config, cfg.allow_empty_token_for_test)?;
        let identity = self.store.load_or_create_identity()?;

        let cached = self
            .store
            .load_credential(&room_id)?
            .filter(|c| c.host_id_pub == host_id_pub);

        let cred = if let Some(mut existing) = cached {
            if existing.relay_config != endpoint {
                existing.relay_config = endpoint;
                self.store.save_credential(&existing)?;
            }
            existing
        } else {
            let connector = Arc::clone(&self.connector);
            let store = Arc::clone(&self.store);
            let id_clone = identity.clone();
            let room_clone = room_id.clone();
            let clean_name = if device_name.trim().is_empty() {
                "Android".to_owned()
            } else {
                device_name.trim().chars().take(64).collect()
            };
            bridge::block_on(async move {
                enroll_with_vps_key(
                    &endpoint,
                    &room_clone,
                    host_id_pub,
                    &id_clone,
                    &clean_name,
                    connector,
                    store.as_ref(),
                    &cfg,
                )
                .await
            })??
        };

        let paired = FfiPairedHost::from(cred.clone());
        let proto_mode = SessionModeConfig::from(mode_config);
        self.connect_with_credential_and_mode(cred, identity, Some(proto_mode))?;
        Ok(paired)
    }

    /// Returns whether the latest received `VideoConfig` describes a stacked dual-monitor atlas.
    pub fn is_video_dual_atlas(&self) -> bool {
        self.last_video_dual_atlas.load(Ordering::Acquire)
    }

    /// Toggles zero-copy Rust -> Android `DirectByteBuffer` video frame pulling and returns the
    /// queue handle to pass to `NativeVideoPull.nativePollFrame`.
    pub fn enable_direct_video_pull(&self, enabled: bool) -> u64 {
        self.direct_video_pull_enabled
            .store(enabled, Ordering::Release);
        if enabled {
            self.direct_video_queue.reopen();
            self.direct_video_queue_handle
        } else {
            self.direct_video_queue.close_and_clear();
            0
        }
    }

    /// Requests an in-place session mode transition (e.g. `Preview` -> `Interactive` upgrade).
    pub fn set_session_mode(&self, config: FfiSessionModeConfig) -> Result<(), FfiError> {
        let handle = self.require_connected_handle()?;
        let proto_cfg = SessionModeConfig::from(config);
        if proto_cfg.mode == SessionMode::Interactive {
            self.stop_directory_watch();
        }
        self.send_with_timeout(async move { handle.send_session_mode(proto_cfg).await })
    }

    /// Removes a paired host credential by `room_id`. Returns `true` if one existed.
    pub fn remove_paired_host(&self, room_id: String) -> Result<bool, FfiError> {
        Ok(self.store.remove_credential(&room_id)?)
    }

    /// Updates the preferred transport mode (`Auto`, `ForceWss`, `ForceQuic`) and switches any
    /// active session immediately.
    pub fn set_transport_mode(&self, mode: FfiTransportMode) -> Result<(), FfiError> {
        let transport_mode: core_transport::TransportMode = mode.into();
        self.config.write().unwrap().transport_mode = transport_mode;
        self.connector.clear_route_cache();

        if let Some(handle) = self.active_session_handle() {
            let _ = bridge::block_on(async move {
                let _ = tokio::time::timeout(
                    SEND_TIMEOUT,
                    handle.switch_transport_mode(transport_mode),
                )
                .await;
            });
        }
        Ok(())
    }

    /// Parses and applies a raw integer transport mode (`0 = Auto`, `1 = ForceWss`, `2 = ForceQuic`).
    pub fn set_transport_mode_raw(&self, raw: i32) -> Result<(), FfiError> {
        let mode = parse_transport_mode(raw)?;
        self.set_transport_mode(mode)
    }

    /// Clears any cached transport route decisions (e.g. `PreferWss`) after a network handover
    /// such as Wi-Fi <-> 5G or before an explicit user reconnect.
    pub fn clear_route_cache(&self) {
        self.connector.clear_route_cache();
    }

    /// Enables or disables P2P/LAN auto-direct upgrade in controller config (for future sessions)
    /// and applies immediately to any active session without disconnecting.
    pub fn set_p2p_enabled(&self, enabled: bool) {
        self.config.write().unwrap().enable_lan_probe = enabled;
        if let Some(handle) = self.active_session_handle() {
            let _ = bridge::block_on(async move {
                let _ = tokio::time::timeout(SEND_TIMEOUT, handle.set_p2p_enabled(enabled)).await;
            });
        }
    }

    /// Returns whether P2P/LAN auto-direct upgrade is enabled in controller config.
    pub fn p2p_enabled(&self) -> bool {
        self.config.read().unwrap().enable_lan_probe
    }

    /// Notifies the controller of a network change (e.g. Wi-Fi <-> 5G handover): clears cached
    /// relay route decisions and immediately refreshes P2P/STUN candidates on any active session.
    pub fn notify_network_changed(&self) {
        self.connector.clear_route_cache();
        if let Some(handle) = self.active_session_handle() {
            let _ = bridge::block_on(async move {
                let _ =
                    tokio::time::timeout(SEND_TIMEOUT, handle.refresh_p2p_candidates()).await;
            });
        }
    }

    /// Returns the currently configured transport mode.
    pub fn transport_mode(&self) -> FfiTransportMode {
        self.config.read().unwrap().transport_mode.into()
    }

    /// Updates advertised client display/codec capabilities.
    pub fn set_capabilities(&self, caps: FfiClientCapabilities) -> Result<(), FfiError> {
        let validated = core_proto::ClientCapabilities::try_from(caps)?;
        self.config.write().unwrap().capabilities = validated;
        Ok(())
    }

    /// Enables or disables local test relaxations (`allow_empty_token_for_test` and loopback LAN).
    pub fn set_allow_insecure_local(&self, allow: bool) {
        let mut cfg = self.config.write().unwrap();
        cfg.allow_empty_token_for_test = allow;
        cfg.lan_include_loopback = allow;
    }

    /// Performs first-time pairing using an `rp-pair://v1/...` bundle URI and persists credentials.
    pub fn pair_with_bundle(
        &self,
        bundle_uri: String,
        device_name: String,
    ) -> Result<FfiPairedHost, FfiError> {
        let cfg = self.config.read().unwrap().clone();
        let connector = Arc::clone(&self.connector);
        let store = Arc::clone(&self.store);

        let pair_gen = self.begin_pairing_state();

        let res = bridge::block_on(async move {
            execute_pair_with_bundle(&bundle_uri, &device_name, connector, store.as_ref(), &cfg)
                .await
        });

        self.finish_pairing_state(pair_gen);

        let cred = res??;
        Ok(FfiPairedHost::from(cred))
    }

    /// Performs first-time pairing using a relay config, `room_id`, `[A-Z0-9]{6,8}` `pairing_code`,
    /// and optional pinned `host_id_pub`.
    pub fn pair_with_code(
        &self,
        relay_config: FfiRelayConfig,
        room_id: String,
        pairing_code: String,
        host_id_pub: Option<Vec<u8>>,
        device_name: String,
    ) -> Result<FfiPairedHost, FfiError> {
        let cfg = self.config.read().unwrap().clone();
        let connector = Arc::clone(&self.connector);
        let store = Arc::clone(&self.store);

        let pair_gen = self.begin_pairing_state();

        let res = bridge::block_on(async move {
            execute_pair_with_code(
                relay_config,
                room_id,
                pairing_code,
                host_id_pub,
                device_name,
                connector,
                store.as_ref(),
                &cfg,
            )
            .await
        });

        self.finish_pairing_state(pair_gen);

        let cred = res??;
        Ok(FfiPairedHost::from(cred))
    }

    /// Connects to a previously paired `room_id` using its stored relay configuration.
    pub fn connect(&self, room_id: String) -> Result<(), FfiError> {
        if room_id.trim().is_empty() {
            return Err(FfiError::InvalidInput {
                reason: "room_id must not be empty".into(),
            });
        }
        let cred = self
            .store
            .load_credential(&room_id)?
            .ok_or_else(|| FfiError::PairingFailed {
                reason: format!("no paired credential stored for room '{room_id}'"),
            })?;
        let identity = self.store.load_or_create_identity()?;
        self.connect_with_credential(cred, identity)
    }

    /// Updates the stored relay endpoint for a paired `room_id` and connects.
    pub fn connect_with_relay_config(
        &self,
        room_id: String,
        relay_config: FfiRelayConfig,
    ) -> Result<(), FfiError> {
        if room_id.trim().is_empty() {
            return Err(FfiError::InvalidInput {
                reason: "room_id must not be empty".into(),
            });
        }
        let allow_empty = self.config.read().unwrap().allow_empty_token_for_test;
        let endpoint = validate_ffi_relay_config(relay_config, allow_empty)?;

        let mut cred = self
            .store
            .load_credential(&room_id)?
            .ok_or_else(|| FfiError::PairingFailed {
                reason: format!("no paired credential stored for room '{room_id}'"),
            })?;
        cred.relay_config = endpoint;
        self.store.save_credential(&cred)?;
        let identity = self.store.load_or_create_identity()?;
        self.connect_with_credential(cred, identity)
    }

    /// Reconnects to the most recently connected `room_id`.
    pub fn reconnect(&self) -> Result<(), FfiError> {
        let room_id = self
            .last_room_id
            .read()
            .unwrap()
            .clone()
            .ok_or(FfiError::NotConnected)?;
        self.connect(room_id)
    }

    /// Disconnects any active session cleanly without deadlocking if invoked from a callback.
    pub fn disconnect(&self) {
        let my_gen = self.lifecycle_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let mut purged_state = self.dispatcher.purge_before_gen(my_gen);
        self.direct_video_queue.purge_before_gen(my_gen);
        let taken = self.active.lock().unwrap().take();
        if let Some(active) = taken {
            shutdown_active_session(active);
        }
        if self.lifecycle_gen.load(Ordering::SeqCst) != my_gen {
            return;
        }
        purged_state |= self.dispatcher.purge_before_gen(my_gen);
        self.direct_video_queue.purge_before_gen(my_gen);
        self.last_video_dual_atlas.store(false, Ordering::Release);
        {
            let mut monitors_guard = self.last_monitors.write().unwrap();
            if self.lifecycle_gen.load(Ordering::SeqCst) != my_gen {
                return;
            }
            *monitors_guard = FfiMonitorList::default();
        }
        {
            let mut lock_guard = self.last_lock_state.write().unwrap();
            if self.lifecycle_gen.load(Ordering::SeqCst) != my_gen {
                return;
            }
            *lock_guard = FfiHostLockState::default();
        }
        self.set_state_and_emit_for_gen(my_gen, FfiSessionState::Disconnected, purged_state);
    }

    /// Returns the current session state.
    pub fn state(&self) -> FfiSessionState {
        let active_state = self
            .active
            .lock()
            .unwrap()
            .as_ref()
            .map(|a| FfiSessionState::from(a.handle.state()));
        match active_state {
            Some(s) => s,
            None => self.last_state.read().unwrap().clone(),
        }
    }

    /// Returns the latest session statistics including computed `rx_bitrate_kbps` and `rx_fps`.
    pub fn stats(&self) -> FfiSessionStats {
        let handle = self
            .active
            .lock()
            .unwrap()
            .as_ref()
            .map(|a| a.handle.clone());
        match handle {
            Some(h) => {
                let raw = h.stats();
                self.rate_tracker.lock().unwrap().compute(&raw)
            }
            None => FfiSessionStats::default(),
        }
    }

    pub fn send_mouse_move_rel(&self, dx: i32, dy: i32) -> Result<(), FfiError> {
        let handle = self.require_connected_handle()?;
        handle
            .try_send_control(core_proto::FramePayload::MouseMoveRel(MouseMoveRel {
                dx,
                dy,
            }))
            .map_err(Into::into)
    }

    pub fn send_mouse_move_abs(&self, x: u16, y: u16) -> Result<(), FfiError> {
        let handle = self.require_connected_handle()?;
        handle
            .try_send_control(core_proto::FramePayload::MouseMoveAbs(MouseMoveAbs {
                x,
                y,
            }))
            .map_err(Into::into)
    }

    pub fn send_mouse_button(&self, button: FfiMouseButton, pressed: bool) -> Result<(), FfiError> {
        let handle = self.require_connected_handle()?;
        let ev = MouseButtonEvent {
            button: button.into(),
            pressed,
        };
        handle
            .try_send_control(core_proto::FramePayload::MouseButton(ev))
            .map_err(Into::into)
    }

    pub fn send_mouse_wheel(&self, dx: i16, dy: i16) -> Result<(), FfiError> {
        let handle = self.require_connected_handle()?;
        handle
            .try_send_control(core_proto::FramePayload::MouseWheel(MouseWheel {
                dx,
                dy,
            }))
            .map_err(Into::into)
    }

    pub fn send_touch_event(&self, points: Vec<FfiTouchPoint>) -> Result<(), FfiError> {
        let handle = self.require_connected_handle()?;
        let ev = TouchEvent {
            points: points.into_iter().map(Into::into).collect(),
        };
        ev.validate()?;
        handle
            .try_send_control(core_proto::FramePayload::TouchEvent(ev))
            .map_err(Into::into)
    }

    pub fn send_key_event(
        &self,
        scancode: u16,
        vk: u16,
        pressed: bool,
        modifiers: u8,
    ) -> Result<(), FfiError> {
        let handle = self.require_connected_handle()?;
        let ev = KeyEvent {
            scancode,
            vk,
            pressed,
            modifiers,
        };
        handle
            .try_send_control(core_proto::FramePayload::KeyEvent(ev))
            .map_err(Into::into)
    }

    pub fn send_unicode_text(&self, text: String) -> Result<(), FfiError> {
        let handle = self.require_connected_handle()?;
        if text.is_empty() {
            return Ok(());
        }
        if text.len() > MAX_UNICODE_TEXT_LEN {
            return Err(FfiError::InvalidInput {
                reason: format!(
                    "unicode text length {} exceeds maximum {MAX_UNICODE_TEXT_LEN}",
                    text.len()
                ),
            });
        }
        self.send_with_timeout(async move { handle.send_unicode_text(text).await })
    }

    pub fn send_clipboard(&self, seq_hash: u64, text: String) -> Result<(), FfiError> {
        let handle = self.require_connected_handle()?;
        let sync = ClipboardSync { seq_hash, text };
        sync.validate()?;
        self.send_with_timeout(async move { handle.send_clipboard(sync).await })
    }

    pub fn send_display_config(&self, config: FfiDisplayConfig) -> Result<(), FfiError> {
        let handle = self.require_connected_handle()?;
        let cfg = DisplayConfig::try_from(config)?;
        self.send_with_timeout(async move { handle.send_display_config(cfg).await })
    }

    pub fn send_quality_config(&self, config: FfiQualityConfig) -> Result<(), FfiError> {
        let handle = self.require_connected_handle()?;
        let cfg = QualityConfig::try_from(config)?;
        self.send_with_timeout(async move { handle.send_quality_config(cfg).await })
    }

    pub fn send_media_ack(
        &self,
        last_decoded_seq: u32,
        decode_ms: u16,
        recv_queue_depth: u16,
    ) -> Result<(), FfiError> {
        let handle = self.require_connected_handle()?;
        let ack = MediaAck {
            last_decoded_seq,
            decode_ms,
            recv_queue_depth,
        };
        handle
            .try_send_control(core_proto::FramePayload::MediaAck(ack))
            .map_err(Into::into)
    }

    pub fn request_idr(&self, reason: FfiIdrReason) -> Result<(), FfiError> {
        let handle = self.require_connected_handle()?;
        let idr_reason: core_proto::IdrReason = reason.into();
        handle
            .try_send_control(core_proto::FramePayload::RequestIdr(
                core_proto::RequestIdr { reason: idr_reason },
            ))
            .map_err(Into::into)
    }

    /// Returns the most recently received host monitor list snapshot (empty when disconnected
    /// or connected to a legacy host).
    pub fn monitor_list(&self) -> FfiMonitorList {
        self.last_monitors.read().unwrap().clone()
    }

    /// Requests a fresh `MONITOR_LIST` snapshot from the connected host (e.g. after monitor hot-plug).
    pub fn request_monitor_list(&self) -> Result<(), FfiError> {
        let handle = self.require_connected_handle()?;
        self.send_with_timeout(async move { handle.request_monitors().await })
    }

    /// Live-switches the actively captured host monitor to `monitor_index` (`0` = primary).
    pub fn switch_monitor(&self, monitor_index: u32) -> Result<(), FfiError> {
        let handle = self.require_connected_handle()?;
        self.send_with_timeout(async move { handle.switch_monitor(monitor_index).await })
    }

    /// Returns the most recently received host lock/service status snapshot.
    pub fn host_lock_state(&self) -> FfiHostLockState {
        self.last_lock_state.read().unwrap().clone()
    }

    /// Sends an authenticated E2EE system action (`LockScreen`, `Restart`, `Shutdown`,
    /// `QueryLockState`, or `UnlockScreen`) to the connected Windows host.
    pub fn send_system_action(&self, action: FfiSystemAction) -> Result<(), FfiError> {
        let handle = self.require_connected_handle()?;
        let proto_action = SystemAction::try_from(action)?;
        self.send_with_timeout(async move { handle.send_system_action(proto_action).await })
    }
}
