use std::sync::{Arc, RwLock};
use std::time::Duration;

use rand::Rng;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use core_proto::{
    encode_cleartext, Channel, ClientAuthHandshake, Direction, Frame, FramePayload, IdrReason,
    IdentityKeypair, PingPong, RelayStatus, RequestIdr, RequestMonitors, Role,
};
use core_transport::{
    SendMetrics, Transport, TransportConnectConfig, TransportConnector, TransportMode,
};

use crate::config::{validate_endpoint_config, ClientCredential, SessionConfig};
use crate::error::ClientError;
use crate::heartbeat::HeartbeatTracker;
use crate::pairing::wait_for_peer_paired;
use crate::reconnect::ReconnectBackoff;
use crate::session::{
    decode_pre_auth_control, extract_media_wire_record, extract_wire_record, send_critical_event,
    AeadSession, SessionCommand, SessionEvent, SessionHandle, SessionState, SessionStats,
};

/// Client-side E2EE session engine managing:
/// - Relay registration (`"RP"` / `"RR"`)
/// - 2-RTT E2EE handshake (`AuthHello` -> `AuthChallenge` -> `AuthConfirm`)
/// - Post-`AuthConfirm` `Channel::Media` open + `RequestIdr(Initial | Recovery)`
/// - 2s `PING`/`PONG` heartbeat, EWMA RTT, `MediaAck`, and strict channel/Mode-A guards
/// - Bounded exponential-backoff auto-reconnect with fresh ephemeral X25519 keys per session
pub struct ClientSession;

impl ClientSession {
    /// Starts the client session engine and returns `(SessionHandle, event_rx, join_handle)`.
    pub fn connect(
        credential: ClientCredential,
        identity: IdentityKeypair,
        connector: Arc<dyn TransportConnector>,
        config: SessionConfig,
    ) -> Result<(SessionHandle, mpsc::Receiver<SessionEvent>, JoinHandle<()>), ClientError> {
        validate_endpoint_config(&credential.relay_config, config.allow_empty_token_for_test)?;
        config.capabilities.validate()?;

        let (cmd_tx, cmd_rx) = mpsc::channel(128);
        let (event_tx, event_rx) = mpsc::channel(512);
        let (state_tx, state_rx) = watch::channel(SessionState::Disconnected);
        let stats = Arc::new(RwLock::new(SessionStats::default()));

        let handle = SessionHandle {
            cmd_tx,
            state_rx,
            stats: Arc::clone(&stats),
        };

        let task = tokio::spawn(run_client_engine(
            credential,
            identity,
            connector,
            config,
            cmd_rx,
            event_tx,
            state_tx,
            stats,
        ));

        Ok((handle, event_rx, task))
    }
}

async fn set_state(
    state_tx: &watch::Sender<SessionState>,
    event_tx: &mpsc::Sender<SessionEvent>,
    new_state: SessionState,
) {
    let _ = state_tx.send(new_state.clone());
    send_critical_event(event_tx, SessionEvent::StateChanged(new_state)).await;
}

const fn is_lan_direct_kind(kind: core_transport::TransportKind) -> bool {
    matches!(
        kind,
        core_transport::TransportKind::WssLanDirect
            | core_transport::TransportKind::QuicLanDirect
            | core_transport::TransportKind::TcpLanDirect
    )
}

const LAN_FALLBACK_REPLAY_GRACE: Duration = Duration::from_secs(2);

#[allow(clippy::too_many_arguments)]
async fn run_client_engine(
    credential: ClientCredential,
    identity: IdentityKeypair,
    connector: Arc<dyn TransportConnector>,
    config: SessionConfig,
    mut cmd_rx: mpsc::Receiver<SessionCommand>,
    event_tx: mpsc::Sender<SessionEvent>,
    state_tx: watch::Sender<SessionState>,
    stats: Arc<RwLock<SessionStats>>,
) {
    let mut current_mode = config.transport_mode;
    let mut backoff = ReconnectBackoff::new(config.reconnect.clone());
    let mut ever_connected = false;
    let mut reconnect_count: u32 = 0;

    loop {
        set_state(&state_tx, &event_tx, SessionState::Connecting).await;
        let conn_id: u64 = rand::thread_rng().gen_range(1..=u64::MAX);
        let mut tcfg = TransportConnectConfig::new(
            Role::Client,
            credential.room_id.clone(),
            conn_id,
            credential.relay_config.clone(),
        );
        tcfg.mode = current_mode;
        tcfg.lan_listen_addr = config.lan_listen_addr;
        tcfg.lan_include_loopback = config.lan_include_loopback;
        tcfg.lan_direct_tls_sha256 = config.lan_direct_tls_sha256;
        tcfg.lan_direct_server_name = config.lan_direct_server_name.clone();
        tcfg.lan_probe_timeout_ms = config.lan_probe_timeout_ms;
        tcfg.lan_rtt_threshold_ms = config.lan_rtt_threshold_ms;
        tcfg.lan_allow_private_self_signed = config.lan_allow_private_self_signed;
        tcfg.lan_upgrade_control = config.lan_upgrade_control;

        let outcome = run_single_client_attempt(
            &credential,
            &identity,
            connector.as_ref(),
            tcfg,
            &config,
            &mut current_mode,
            ever_connected,
            &mut cmd_rx,
            &event_tx,
            &state_tx,
            &stats,
            &mut backoff,
            &mut reconnect_count,
        )
        .await;

        match outcome {
            AttemptOutcome::UserDisconnected => {
                set_state(&state_tx, &event_tx, SessionState::Disconnected).await;
                break;
            }
            AttemptOutcome::EstablishedThenFailed(err) => {
                ever_connected = true;
                if handle_attempt_error(
                    err,
                    &mut current_mode,
                    &mut backoff,
                    &mut cmd_rx,
                    &event_tx,
                    &state_tx,
                    &stats,
                )
                .await
                {
                    break;
                }
            }
            AttemptOutcome::FailedBeforeConnect(err) => {
                if handle_attempt_error(
                    err,
                    &mut current_mode,
                    &mut backoff,
                    &mut cmd_rx,
                    &event_tx,
                    &state_tx,
                    &stats,
                )
                .await
                {
                    break;
                }
            }
            AttemptOutcome::ModeSwitchRequested => {
                ever_connected = true;
                backoff.reset();
                continue;
            }
        }
    }
}

enum AttemptOutcome {
    UserDisconnected,
    ModeSwitchRequested,
    FailedBeforeConnect(ClientError),
    EstablishedThenFailed(ClientError),
}

async fn handle_attempt_error(
    err: ClientError,
    current_mode: &mut TransportMode,
    backoff: &mut ReconnectBackoff,
    cmd_rx: &mut mpsc::Receiver<SessionCommand>,
    event_tx: &mpsc::Sender<SessionEvent>,
    state_tx: &watch::Sender<SessionState>,
    stats: &Arc<RwLock<SessionStats>>,
) -> bool {
    {
        let mut s = stats.write().unwrap();
        s.active_transport = None;
    }

    if err.is_fatal_auth_or_kick() {
        match &err {
            ClientError::ReplacedByNewSession => {
                set_state(state_tx, event_tx, SessionState::Replaced).await;
            }
            ClientError::AuthRejected { code, reason } => {
                set_state(
                    state_tx,
                    event_tx,
                    SessionState::AuthRejected {
                        code: *code,
                        reason: reason.clone(),
                    },
                )
                .await;
            }
            _ => {
                set_state(
                    state_tx,
                    event_tx,
                    SessionState::Failed {
                        reason: err.to_string(),
                    },
                )
                .await;
            }
        }
        return true;
    }

    let Some(delay) = backoff.next_delay() else {
        set_state(
            state_tx,
            event_tx,
            SessionState::Failed {
                reason: err.to_string(),
            },
        )
        .await;
        return true;
    };

    set_state(
        state_tx,
        event_tx,
        SessionState::Reconnecting {
            attempt: backoff.attempt(),
            next_retry_ms: delay.as_millis() as u64,
        },
    )
    .await;

    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            biased;
            _ = &mut sleep => return false,
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(SessionCommand::Disconnect) | None => {
                        set_state(state_tx, event_tx, SessionState::Disconnected).await;
                        return true;
                    }
                    Some(SessionCommand::SendControl { reply, .. })
                    | Some(SessionCommand::SendMedia { reply, .. }) => {
                        let _ = reply.send(Err(ClientError::NotConnected));
                    }
                    Some(SessionCommand::SwitchTransportMode(new_mode)) => {
                        if *current_mode != new_mode {
                            *current_mode = new_mode;
                            backoff.reset();
                            return false;
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_single_client_attempt(
    credential: &ClientCredential,
    identity: &IdentityKeypair,
    connector: &dyn TransportConnector,
    tcfg: TransportConnectConfig,
    config: &SessionConfig,
    current_mode: &mut TransportMode,
    is_reconnect: bool,
    cmd_rx: &mut mpsc::Receiver<SessionCommand>,
    event_tx: &mpsc::Sender<SessionEvent>,
    state_tx: &watch::Sender<SessionState>,
    stats: &Arc<RwLock<SessionStats>>,
    backoff: &mut ReconnectBackoff,
    reconnect_count: &mut u32,
) -> AttemptOutcome {
    let transport: Box<dyn Transport> = tokio::select! {
        biased;
        cmd = drain_disconnect_while_connecting(cmd_rx) => {
            match cmd {
                Some(TransportModeOrDisconnect::Disconnect) | None => return AttemptOutcome::UserDisconnected,
                Some(TransportModeOrDisconnect::Mode(m)) => {
                    *current_mode = m;
                    return AttemptOutcome::ModeSwitchRequested;
                }
            }
        }
        res = connector.connect_control(tcfg) => {
            match res {
                Ok(t) => t,
                Err(e) => return AttemptOutcome::FailedBeforeConnect(e.into()),
            }
        }
    };
    let transport: Arc<dyn Transport> = Arc::from(transport);

    if transport.initial_control_status() == RelayStatus::RegisteredWaiting {
        set_state(state_tx, event_tx, SessionState::WaitingForPeer).await;
        let wait_outcome = tokio::select! {
            biased;
            cmd = drain_disconnect_while_connecting(cmd_rx) => Err(cmd),
            res = wait_for_peer_paired(transport.as_ref(), config.peer_wait_timeout) => Ok(res),
        };
        match wait_outcome {
            Err(Some(TransportModeOrDisconnect::Mode(m))) => {
                *current_mode = m;
                let _ = transport.close().await;
                return AttemptOutcome::ModeSwitchRequested;
            }
            Err(_) => {
                let _ = transport.close().await;
                return AttemptOutcome::UserDisconnected;
            }
            Ok(Err(e)) => {
                let _ = transport.close().await;
                return AttemptOutcome::FailedBeforeConnect(e);
            }
            Ok(Ok(())) => {}
        }
    }

    // 2-RTT E2EE Handshake in Mode A on Channel::Control.
    set_state(state_tx, event_tx, SessionState::Authenticating).await;
    let auth_outcome = tokio::select! {
        biased;
        cmd = drain_disconnect_while_connecting(cmd_rx) => Err(cmd),
        res = perform_client_e2ee_auth(
            transport.as_ref(),
            credential,
            identity,
            config,
            event_tx,
        ) => Ok(res),
    };

    let mut aead = match auth_outcome {
        Err(Some(TransportModeOrDisconnect::Mode(m))) => {
            *current_mode = m;
            let _ = transport.close().await;
            return AttemptOutcome::ModeSwitchRequested;
        }
        Err(_) => {
            let _ = transport.close().await;
            return AttemptOutcome::UserDisconnected;
        }
        Ok(Ok(a)) => a,
        Ok(Err(e)) => {
            let _ = transport.close().await;
            return AttemptOutcome::FailedBeforeConnect(e);
        }
    };

    // Open Media ONLY AFTER AuthConfirm succeeds.
    let media_outcome = tokio::select! {
        biased;
        cmd = drain_disconnect_while_connecting(cmd_rx) => Err(cmd),
        res = transport.open_media() => Ok(res),
    };
    match media_outcome {
        Err(Some(TransportModeOrDisconnect::Mode(m))) => {
            *current_mode = m;
            let _ = transport.close_media().await;
            let _ = transport.close().await;
            return AttemptOutcome::ModeSwitchRequested;
        }
        Err(_) => {
            let _ = transport.close_media().await;
            let _ = transport.close().await;
            return AttemptOutcome::UserDisconnected;
        }
        Ok(Err(e)) => {
            if let Some(auth_err) =
                drain_control_auth_reject(transport.as_ref(), &mut aead, true, event_tx).await
            {
                let _ = transport.close().await;
                return AttemptOutcome::FailedBeforeConnect(auth_err);
            }
            let _ = transport.close().await;
            return AttemptOutcome::FailedBeforeConnect(e.into());
        }
        Ok(Ok(())) => {}
    }

    backoff.reset();
    if is_reconnect {
        *reconnect_count = reconnect_count.saturating_add(1);
    }
    let active_kind = transport.kind();
    {
        let mut s = stats.write().unwrap();
        s.active_transport = Some(active_kind);
        s.reconnect_count = *reconnect_count;
    }

    set_state(
        state_tx,
        event_tx,
        SessionState::Connected {
            transport: active_kind,
        },
    )
    .await;
    send_critical_event(
        event_tx,
        SessionEvent::Authenticated {
            host_id_pub: credential.host_id_pub,
        },
    )
    .await;

    // Request IDR automatically on initial connect and reconnect recovery.
    let idr_reason = if is_reconnect {
        IdrReason::Recovery
    } else {
        IdrReason::Initial
    };
    if let Ok(enc) = aead.build_and_encrypt(
        Channel::Control,
        FramePayload::RequestIdr(RequestIdr { reason: idr_reason }),
    ) {
        if let Err(e) = transport.send(Channel::Control, &enc).await {
            if let Some(auth_err) =
                drain_control_auth_reject(transport.as_ref(), &mut aead, true, event_tx).await
            {
                let _ = transport.close().await;
                return AttemptOutcome::FailedBeforeConnect(auth_err);
            }
            let _ = transport.close().await;
            return AttemptOutcome::EstablishedThenFailed(e.into());
        }
    }

    if let Ok(enc) = aead.build_and_encrypt(
        Channel::Control,
        FramePayload::RequestMonitors(RequestMonitors {}),
    ) {
        let _ = transport.send(Channel::Control, &enc).await;
    }

    let mut initial_lan_cands: Option<core_proto::LanCandidates> = None;
    let mut stun_cands_rx: Option<oneshot::Receiver<Option<core_proto::LanCandidates>>> = None;
    if config.enable_lan_probe && *current_mode != TransportMode::ForceWss {
        if let Some(cands) = transport.local_lan_candidates() {
            if let Ok(enc) = aead.build_and_encrypt(
                Channel::Control,
                FramePayload::LanCandidates(cands.clone()),
            ) {
                let _ = transport.send(Channel::Control, &enc).await;
            }
            initial_lan_cands = Some(cands);
        }
        let (tx, rx) = oneshot::channel();
        let tr_stun = Arc::clone(&transport);
        tokio::spawn(async move {
            let _ = tx.send(tr_stun.discover_local_lan_candidates().await);
        });
        stun_cands_rx = Some(rx);
    }

    let mut saw_host_mode_b = false;
    let loop_res = run_active_client_loop(
        Arc::clone(&transport),
        &mut aead,
        config,
        current_mode,
        cmd_rx,
        event_tx,
        state_tx,
        stats,
        &mut saw_host_mode_b,
        initial_lan_cands,
        stun_cands_rx,
    )
    .await;

    let loop_res = match loop_res {
        Err(e) if !e.is_fatal_auth_or_kick() => {
            if let Some(auth_err) = drain_control_auth_reject(
                transport.as_ref(),
                &mut aead,
                !saw_host_mode_b,
                event_tx,
            )
            .await
            {
                Err(auth_err)
            } else {
                Err(e)
            }
        }
        other => other,
    };

    let _ = transport.close_media().await;
    let _ = transport.close().await;

    match loop_res {
        Ok(LoopExit::Disconnect) => AttemptOutcome::UserDisconnected,
        Ok(LoopExit::SwitchMode) => AttemptOutcome::ModeSwitchRequested,
        Err(e) => AttemptOutcome::EstablishedThenFailed(e),
    }
}

enum TransportModeOrDisconnect {
    Disconnect,
    Mode(TransportMode),
}

async fn drain_disconnect_while_connecting(
    cmd_rx: &mut mpsc::Receiver<SessionCommand>,
) -> Option<TransportModeOrDisconnect> {
    loop {
        match cmd_rx.recv().await {
            None | Some(SessionCommand::Disconnect) => {
                return Some(TransportModeOrDisconnect::Disconnect);
            }
            Some(SessionCommand::SwitchTransportMode(m)) => {
                return Some(TransportModeOrDisconnect::Mode(m));
            }
            Some(SessionCommand::SendControl { reply, .. })
            | Some(SessionCommand::SendMedia { reply, .. }) => {
                let _ = reply.send(Err(ClientError::NotConnected));
            }
        }
    }
}

async fn perform_client_e2ee_auth(
    transport: &dyn Transport,
    credential: &ClientCredential,
    identity: &IdentityKeypair,
    config: &SessionConfig,
    event_tx: &mpsc::Sender<SessionEvent>,
) -> Result<AeadSession, ClientError> {
    let (hs, hello) = ClientAuthHandshake::start(
        identity,
        credential.room_id.clone(),
        config.capabilities.clone(),
        Some(credential.host_id_pub),
    )?;
    let hello_frame = Frame::new(1, 0, FramePayload::AuthHello(hello))?;
    let hello_wire = encode_cleartext(&hello_frame)?;
    transport.send(Channel::Control, &hello_wire).await?;

    let chal_frame = tokio::time::timeout(config.handshake_timeout, async {
        loop {
            let msg = transport.recv(Channel::Control).await?;
            if let Some(bytes) = extract_wire_record(msg)? {
                return decode_pre_auth_control(&bytes);
            }
        }
    })
    .await
    .map_err(|_| ClientError::HandshakeTimeout)??;

    let challenge = match chal_frame.payload {
        FramePayload::AuthChallenge(c) => c,
        FramePayload::AuthReject(rej) => {
            let _ = event_tx.try_send(SessionEvent::AuthRejected {
                code: rej.code,
                reason: rej.reason.clone(),
            });
            return Err(ClientError::AuthRejected {
                code: rej.code,
                reason: rej.reason,
            });
        }
        other => {
            return Err(ClientError::Transport(format!(
                "expected AuthChallenge, got {:?}",
                other.frame_type()
            )));
        }
    };

    let (confirm, session_keys) = hs.process_challenge(&challenge, &credential.trust_secret)?;
    let confirm_frame = Frame::new(2, 0, FramePayload::AuthConfirm(confirm))?;
    let confirm_wire = encode_cleartext(&confirm_frame)?;
    transport.send(Channel::Control, &confirm_wire).await?;

    Ok(AeadSession::new(session_keys, Direction::ClientToHost))
}

async fn drain_control_auth_reject(
    transport: &dyn Transport,
    aead: &mut AeadSession,
    allow_pre_auth_reject: bool,
    event_tx: &mpsc::Sender<SessionEvent>,
) -> Option<ClientError> {
    let mut allow_pre_auth_reject = allow_pre_auth_reject;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
    while let Ok(Ok(msg)) = tokio::time::timeout_at(deadline, transport.recv(Channel::Control)).await
    {
        if let Ok(Some(bytes)) = extract_wire_record(msg) {
            match aead.decrypt_and_validate(Channel::Control, &bytes) {
                Ok(frame) => {
                    allow_pre_auth_reject = false;
                    if let FramePayload::AuthReject(rej) = frame.payload {
                        let _ = event_tx.try_send(SessionEvent::AuthRejected {
                            code: rej.code,
                            reason: rej.reason.clone(),
                        });
                        return Some(ClientError::AuthRejected {
                            code: rej.code,
                            reason: rej.reason,
                        });
                    }
                }
                Err(ClientError::CleartextRejectedPostAuth(ft)) => {
                    if allow_pre_auth_reject {
                        if let Ok(frame) = decode_pre_auth_control(&bytes) {
                            if let FramePayload::AuthReject(rej) = frame.payload {
                                let _ = event_tx.try_send(SessionEvent::AuthRejected {
                                    code: rej.code,
                                    reason: rej.reason.clone(),
                                });
                                return Some(ClientError::AuthRejected {
                                    code: rej.code,
                                    reason: rej.reason,
                                });
                            }
                        }
                    }
                    let err = ClientError::CleartextRejectedPostAuth(ft);
                    let _ = event_tx.try_send(SessionEvent::ProtocolViolation {
                        channel: Channel::Control,
                        error: err.to_string(),
                    });
                    return Some(err);
                }
                Err(_) => {}
            }
        }
    }
    None
}

enum LoopExit {
    Disconnect,
    SwitchMode,
}

async fn sync_client_transport_kind(
    transport: &dyn Transport,
    last_kind: &mut core_transport::TransportKind,
    state_tx: &watch::Sender<SessionState>,
    event_tx: &mpsc::Sender<SessionEvent>,
    stats: &Arc<RwLock<SessionStats>>,
    aead: &AeadSession,
    fallback_replay_floor: &mut Option<(u64, Instant)>,
) -> bool {
    let current_kind = transport.kind();
    if current_kind != *last_kind {
        let prev_kind = *last_kind;
        *last_kind = current_kind;
        if is_lan_direct_kind(prev_kind) && !is_lan_direct_kind(current_kind) {
            if let Some(floor) = aead.media_last_seen_nonce() {
                *fallback_replay_floor = Some((floor, Instant::now() + LAN_FALLBACK_REPLAY_GRACE));
            }
        } else if is_lan_direct_kind(current_kind) {
            *fallback_replay_floor = None;
        }
        {
            let mut s = stats.write().unwrap();
            s.active_transport = Some(current_kind);
        }
        set_state(
            state_tx,
            event_tx,
            SessionState::Connected {
                transport: current_kind,
            },
        )
        .await;
        true
    } else {
        false
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_active_client_loop(
    transport: Arc<dyn Transport>,
    aead: &mut AeadSession,
    config: &SessionConfig,
    current_mode: &mut TransportMode,
    cmd_rx: &mut mpsc::Receiver<SessionCommand>,
    event_tx: &mpsc::Sender<SessionEvent>,
    state_tx: &watch::Sender<SessionState>,
    stats: &Arc<RwLock<SessionStats>>,
    saw_host_mode_b: &mut bool,
    initial_lan_cands: Option<core_proto::LanCandidates>,
    mut stun_cands_rx: Option<oneshot::Receiver<Option<core_proto::LanCandidates>>>,
) -> Result<LoopExit, ClientError> {
    let mut last_kind = transport.kind();
    let mut tracker = HeartbeatTracker::new(
        config.heartbeat_interval,
        config.heartbeat_timeout,
        Instant::now(),
    );
    let tick_period = (config.heartbeat_interval / 2)
        .max(Duration::from_millis(50))
        .min(Duration::from_millis(500));
    let mut hb_ticker = tokio::time::interval(tick_period);
    hb_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let lan_notify = Arc::new(Notify::new());
    let mut lan_upgrade_task: Option<JoinHandle<()>> = None;

    const MEDIA_TX_QUEUE_CAP: usize = 16;
    let (media_tx, mut media_rx) =
        mpsc::channel::<(FramePayload, oneshot::Sender<Result<SendMetrics, ClientError>>)>(
            MEDIA_TX_QUEUE_CAP,
        );
    let (media_fatal_tx, mut media_fatal_rx) = mpsc::channel::<ClientError>(2);
    let (media_stop_tx, mut media_stop_rx) = watch::channel(false);
    let mut media_cipher = aead.take_media_sender();
    let media_transport = Arc::clone(&transport);
    let media_stats = Arc::clone(stats);
    let media_lan_notify = Arc::clone(&lan_notify);
    let mut media_last_kind = last_kind;
    let media_writer_task = tokio::spawn(async move {
        loop {
            let item = tokio::select! {
                biased;
                res = media_stop_rx.changed() => {
                    if res.is_err() || *media_stop_rx.borrow() {
                        break;
                    }
                    continue;
                }
                item = media_rx.recv() => match item {
                    Some(v) => v,
                    None => break,
                }
            };
            let (payload, reply) = item;
            let is_video = matches!(payload, FramePayload::VideoFrame(_));
            let (wire_seq, enc) = match media_cipher.build_and_encrypt(payload) {
                Ok(e) => e,
                Err(e) => {
                    let _ = reply.send(Err(ClientError::Transport(e.to_string())));
                    let _ = media_fatal_tx.try_send(e);
                    break;
                }
            };
            let send_res = tokio::select! {
                biased;
                res = media_stop_rx.changed() => {
                    if res.is_err() || *media_stop_rx.borrow() {
                        let _ = reply.send(Err(ClientError::Closed));
                        break;
                    }
                    continue;
                }
                r = media_transport.send(Channel::Media, &enc) => r,
            };
            let cur_kind = media_transport.kind();
            if cur_kind != media_last_kind {
                media_last_kind = cur_kind;
                media_lan_notify.notify_one();
            }
            match send_res {
                Ok(metrics) => {
                    {
                        let mut s = media_stats.write().unwrap();
                        s.tx_bytes = s.tx_bytes.saturating_add(enc.len() as u64);
                        s.last_media_send_stall_ms = metrics.send_stall_ms;
                        if is_video {
                            s.tx_video_frames = s.tx_video_frames.saturating_add(1);
                            s.last_sent_video_seq = wire_seq;
                        }
                    }
                    let _ = reply.send(Ok(metrics));
                }
                Err(e) => {
                    let ce = ClientError::from(e);
                    let _ = reply.send(Err(ClientError::Transport(ce.to_string())));
                    let _ = media_fatal_tx.try_send(ce);
                    break;
                }
            }
        }
    });

    let mut fallback_replay_floor: Option<(u64, Instant)> = None;

    let res = loop {
        tokio::select! {
            biased;

            _ = lan_notify.notified() => {
                let _ = sync_client_transport_kind(
                    transport.as_ref(),
                    &mut last_kind,
                    state_tx,
                    event_tx,
                    stats,
                    aead,
                    &mut fallback_replay_floor,
                )
                .await;
                // Request a fresh IDR immediately after switching onto direct LAN QUIC or falling
                // back to relay so Host emits a fresh VideoConfig + IDR on the active transport.
                let _ = send_encrypted(
                    transport.as_ref(),
                    aead,
                    Channel::Control,
                    FramePayload::RequestIdr(RequestIdr {
                        reason: IdrReason::Recovery,
                    }),
                    stats,
                )
                .await;
            }

            _ = transport.wait_kind_change(last_kind) => {
                if sync_client_transport_kind(
                    transport.as_ref(),
                    &mut last_kind,
                    state_tx,
                    event_tx,
                    stats,
                    aead,
                    &mut fallback_replay_floor,
                )
                .await
                {
                    let _ = send_encrypted(
                        transport.as_ref(),
                        aead,
                        Channel::Control,
                        FramePayload::RequestIdr(RequestIdr {
                            reason: IdrReason::Recovery,
                        }),
                        stats,
                    )
                    .await;
                }
            }

            stun_res = async {
                if let Some(rx) = stun_cands_rx.as_mut() {
                    rx.await
                } else {
                    std::future::pending().await
                }
            }, if stun_cands_rx.is_some() => {
                stun_cands_rx = None;
                if let Ok(Some(cands)) = stun_res {
                    if !is_lan_direct_kind(transport.kind())
                        && initial_lan_cands.as_ref() != Some(&cands)
                    {
                        let _ = send_encrypted(
                            transport.as_ref(),
                            aead,
                            Channel::Control,
                            FramePayload::LanCandidates(cands),
                            stats,
                        )
                        .await;
                    }
                }
            }

            maybe_err = media_fatal_rx.recv() => {
                if let Some(err) = maybe_err {
                    break Err(err);
                }
                break Err(ClientError::Closed);
            }

            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(SessionCommand::Disconnect) | None => {
                        break Ok(LoopExit::Disconnect);
                    }
                    Some(SessionCommand::SwitchTransportMode(new_mode)) => {
                        if *current_mode != new_mode {
                            *current_mode = new_mode;
                            break Ok(LoopExit::SwitchMode);
                        }
                    }
                    Some(SessionCommand::SendControl { payload, reply }) => {
                        let res = send_encrypted(transport.as_ref(), aead, Channel::Control, payload, stats).await;
                        let _ = reply.send(res);
                    }
                    Some(SessionCommand::SendMedia { payload, reply }) => {
                        if let Err(err) = media_tx.try_send((payload, reply)) {
                            match err {
                                mpsc::error::TrySendError::Full((_, r)) => {
                                    let _ = r.send(Err(ClientError::Transport(
                                        "media send queue full (backpressure)".into(),
                                    )));
                                }
                                mpsc::error::TrySendError::Closed((_, r)) => {
                                    let _ = r.send(Err(ClientError::Closed));
                                }
                            }
                        }
                    }
                }
            }

            ctrl_res = transport.recv(Channel::Control) => {
                let msg = match ctrl_res {
                    Ok(m) => m,
                    Err(e) => break Err(e.into()),
                };
                let bytes = match extract_wire_record(msg) {
                    Ok(Some(b)) => b,
                    Ok(None) => continue,
                    Err(e) => break Err(e),
                };
                let now = Instant::now();
                tracker.on_rx_any(now);
                {
                    let mut s = stats.write().unwrap();
                    s.rx_bytes = s.rx_bytes.saturating_add(bytes.len() as u64);
                    s.rx_control_frames = s.rx_control_frames.saturating_add(1);
                }
                let frame = match aead.decrypt_and_validate(Channel::Control, &bytes) {
                    Ok(f) => {
                        *saw_host_mode_b = true;
                        f
                    }
                    Err(ClientError::CleartextRejectedPostAuth(_)) if !*saw_host_mode_b => {
                        if let Ok(pre_frame) = decode_pre_auth_control(&bytes) {
                            if let FramePayload::AuthReject(rej) = pre_frame.payload {
                                let _ = event_tx.try_send(SessionEvent::AuthRejected {
                                    code: rej.code,
                                    reason: rej.reason.clone(),
                                });
                                break Err(ClientError::AuthRejected {
                                    code: rej.code,
                                    reason: rej.reason,
                                });
                            }
                        }
                        let err = ClientError::CleartextRejectedPostAuth(
                            bytes.get(1).copied().unwrap_or(0),
                        );
                        let _ = event_tx.try_send(SessionEvent::ProtocolViolation {
                            channel: Channel::Control,
                            error: err.to_string(),
                        });
                        break Err(err);
                    }
                    Err(ClientError::Proto(core_proto::ProtoError::InvalidFrameType(ft))) => {
                        tracing::warn!(
                            frame_type = ft,
                            "ignoring unknown post-auth Mode B control frame type on client"
                        );
                        continue;
                    }
                    Err(e) => {
                        let _ = event_tx.try_send(SessionEvent::ProtocolViolation {
                            channel: Channel::Control,
                            error: e.to_string(),
                        });
                        break Err(e);
                    }
                };
                match dispatch_client_control_frame(
                    frame,
                    &transport,
                    aead,
                    config,
                    *current_mode,
                    &mut tracker,
                    now,
                    event_tx,
                    stats,
                    &mut lan_upgrade_task,
                    &lan_notify,
                )
                .await
                {
                    Ok(Some(exit_err)) => break Err(exit_err),
                    Ok(None) => {}
                    Err(e) => break Err(e),
                }
                if sync_client_transport_kind(
                    transport.as_ref(),
                    &mut last_kind,
                    state_tx,
                    event_tx,
                    stats,
                    aead,
                    &mut fallback_replay_floor,
                )
                .await
                {
                    let _ = send_encrypted(
                        transport.as_ref(),
                        aead,
                        Channel::Control,
                        FramePayload::RequestIdr(RequestIdr {
                            reason: IdrReason::Recovery,
                        }),
                        stats,
                    )
                    .await;
                }
            }

            media_res = transport.recv(Channel::Media) => {
                let msg = match media_res {
                    Ok(m) => m,
                    Err(e) => break Err(e.into()),
                };
                if sync_client_transport_kind(
                    transport.as_ref(),
                    &mut last_kind,
                    state_tx,
                    event_tx,
                    stats,
                    aead,
                    &mut fallback_replay_floor,
                )
                .await
                {
                    let _ = send_encrypted(
                        transport.as_ref(),
                        aead,
                        Channel::Control,
                        FramePayload::RequestIdr(RequestIdr {
                            reason: IdrReason::Recovery,
                        }),
                        stats,
                    )
                    .await;
                }
                let bytes = match extract_media_wire_record(msg) {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = event_tx.try_send(SessionEvent::ProtocolViolation {
                            channel: Channel::Media,
                            error: e.to_string(),
                        });
                        break Err(e);
                    }
                };
                tracker.on_rx_any(Instant::now());
                {
                    let mut s = stats.write().unwrap();
                    s.rx_bytes = s.rx_bytes.saturating_add(bytes.len() as u64);
                }
                let frame = match aead.decrypt_and_validate(Channel::Media, &bytes) {
                    Ok(f) => {
                        *saw_host_mode_b = true;
                        // FIFO relay stream delivered a fresh post-fallback nonce; close grace window.
                        if fallback_replay_floor.is_some() {
                            fallback_replay_floor = None;
                        }
                        f
                    }
                    Err(ClientError::Proto(core_proto::ProtoError::ReplayNonce { nonce, .. }))
                        if fallback_replay_floor
                            .is_some_and(|(floor, deadline)| nonce <= floor && Instant::now() <= deadline) =>
                    {
                        // Strictly discard stale lower-nonce pre-upgrade relay media packet that
                        // was already in flight before LAN direct reverted back to relay.
                        tracing::debug!(nonce, "discarded stale pre-upgrade relay media packet after LAN fallback");
                        continue;
                    }
                    Err(e) => {
                        let _ = event_tx.try_send(SessionEvent::ProtocolViolation {
                            channel: Channel::Media,
                            error: e.to_string(),
                        });
                        break Err(e);
                    }
                };
                dispatch_client_media_frame(frame, event_tx, stats).await;
            }

            _ = hb_ticker.tick() => {
                if sync_client_transport_kind(
                    transport.as_ref(),
                    &mut last_kind,
                    state_tx,
                    event_tx,
                    stats,
                    aead,
                    &mut fallback_replay_floor,
                )
                .await
                {
                    let _ = send_encrypted(
                        transport.as_ref(),
                        aead,
                        Channel::Control,
                        FramePayload::RequestIdr(RequestIdr {
                            reason: IdrReason::Recovery,
                        }),
                        stats,
                    )
                    .await;
                }
                let now = Instant::now();
                if let Some(elapsed_ms) = tracker.is_timed_out(now) {
                    break Err(ClientError::HeartbeatTimeout { elapsed_ms });
                }
                if let Some(ping) = tracker.next_ping_if_due(now) {
                    let enc = match aead.build_and_encrypt(Channel::Control, FramePayload::PingPong(ping)) {
                        Ok(e) => e,
                        Err(e) => break Err(e),
                    };
                    if let Err(e) = transport.send(Channel::Control, &enc).await {
                        break Err(e.into());
                    }
                    let mut s = stats.write().unwrap();
                    s.tx_bytes = s.tx_bytes.saturating_add(enc.len() as u64);
                    s.tx_control_frames = s.tx_control_frames.saturating_add(1);
                }
            }
        }
    };

    let _ = media_stop_tx.send(true);
    media_writer_task.abort();
    if let Some(t) = lan_upgrade_task.take() {
        t.abort();
    }
    res
}

async fn send_encrypted(
    transport: &dyn Transport,
    aead: &mut AeadSession,
    channel: Channel,
    payload: FramePayload,
    stats: &Arc<RwLock<SessionStats>>,
) -> Result<core_transport::SendMetrics, ClientError> {
    let is_video = matches!(payload, FramePayload::VideoFrame(_));
    let enc = aead.build_and_encrypt(channel, payload)?;
    let metrics = transport.send(channel, &enc).await?;
    let mut s = stats.write().unwrap();
    s.tx_bytes = s.tx_bytes.saturating_add(enc.len() as u64);
    match channel {
        Channel::Control => s.tx_control_frames = s.tx_control_frames.saturating_add(1),
        Channel::Media => {
            s.last_media_send_stall_ms = metrics.send_stall_ms;
            if is_video {
                s.tx_video_frames = s.tx_video_frames.saturating_add(1);
            }
        }
    }
    Ok(metrics)
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_client_control_frame(
    frame: Frame,
    transport: &Arc<dyn Transport>,
    aead: &mut AeadSession,
    config: &SessionConfig,
    current_mode: TransportMode,
    tracker: &mut HeartbeatTracker,
    now: Instant,
    event_tx: &mpsc::Sender<SessionEvent>,
    stats: &Arc<RwLock<SessionStats>>,
    lan_upgrade_task: &mut Option<JoinHandle<()>>,
    lan_notify: &Arc<Notify>,
) -> Result<Option<ClientError>, ClientError> {
    match frame.payload {
        FramePayload::PingPong(pp) => {
            if !pp.is_pong {
                let pong = tracker.on_rx_ping(pp, now);
                let enc =
                    aead.build_and_encrypt(Channel::Control, FramePayload::PingPong(pong))?;
                transport.send(Channel::Control, &enc).await?;
            } else if let Some(rtt_ms) = tracker.on_rx_pong(pp, now) {
                let snap = {
                    let mut s = stats.write().unwrap();
                    s.last_rtt_ms = rtt_ms;
                    s.ewma_rtt_ms = tracker.ewma_rtt_ms();
                    s.min_rtt_ms = tracker.min_rtt_ms();
                    s.clone()
                };
                let _ = event_tx.try_send(SessionEvent::StatsUpdated(snap));
            }
        }
        FramePayload::AuthReject(rej) => {
            let _ = event_tx.try_send(SessionEvent::AuthRejected {
                code: rej.code,
                reason: rej.reason.clone(),
            });
            return Ok(Some(ClientError::AuthRejected {
                code: rej.code,
                reason: rej.reason,
            }));
        }
        FramePayload::CursorState(cs) => {
            let _ = event_tx.try_send(SessionEvent::CursorState(cs));
        }
        FramePayload::CursorImage(ci) => {
            let _ = event_tx.try_send(SessionEvent::CursorImage(ci));
        }
        FramePayload::ClipboardSync(cb) => {
            let _ = event_tx.try_send(SessionEvent::Clipboard(cb));
        }
        FramePayload::LanCandidates(cands) => {
            if config.enable_lan_probe
                && current_mode != TransportMode::ForceWss
                && !is_lan_direct_kind(transport.kind())
            {
                if let Some(prev) = lan_upgrade_task.take() {
                    prev.abort();
                }
                let tr = Arc::clone(transport);
                let stats_clone = Arc::clone(stats);
                let notify = Arc::clone(lan_notify);
                *lan_upgrade_task = Some(tokio::spawn(async move {
                    if let Ok(Some(new_kind)) = tr.try_lan_upgrade(cands).await {
                        {
                            let mut s = stats_clone.write().unwrap();
                            s.active_transport = Some(new_kind);
                        }
                        notify.notify_one();
                    }
                }));
            }
        }
        FramePayload::RequestIdr(req) => {
            let _ = event_tx.try_send(SessionEvent::IdrRequested { reason: req.reason });
        }
        FramePayload::MediaAck(ack) => {
            let _ = event_tx.try_send(SessionEvent::MediaAck(ack));
        }
        FramePayload::DisplayConfig(dc) => {
            let _ = event_tx.try_send(SessionEvent::DisplayConfig(dc));
        }
        FramePayload::QualityConfig(qc) => {
            let _ = event_tx.try_send(SessionEvent::QualityConfig(qc));
        }
        FramePayload::MonitorList(ml) => {
            send_critical_event(event_tx, SessionEvent::MonitorList(ml)).await;
        }
        _ => {
            // Unexpected pre-auth or host-only frame on authenticated Client Control channel.
            let msg = format!(
                "unexpected control frame {:?} on client",
                frame.header.frame_type
            );
            let _ = event_tx.try_send(SessionEvent::ProtocolViolation {
                channel: Channel::Control,
                error: msg.clone(),
            });
            return Ok(Some(ClientError::Transport(msg)));
        }
    }
    let _ = std::mem::size_of::<PingPong>();
    Ok(None)
}

async fn dispatch_client_media_frame(
    frame: Frame,
    event_tx: &mpsc::Sender<SessionEvent>,
    stats: &Arc<RwLock<SessionStats>>,
) {
    match frame.payload {
        FramePayload::VideoConfig(vc) => {
            send_critical_event(event_tx, SessionEvent::VideoConfig(vc)).await;
        }
        FramePayload::VideoFrame(vf) => {
            let is_idr = vf.is_idr;
            {
                let mut s = stats.write().unwrap();
                s.rx_video_frames = s.rx_video_frames.saturating_add(1);
                s.last_decoded_video_seq = frame.header.seq_id;
            }
            let ev = SessionEvent::VideoFrame {
                seq_id: frame.header.seq_id,
                timestamp_us: frame.header.timestamp_us,
                frame: vf,
            };
            if is_idr {
                send_critical_event(event_tx, ev).await;
            } else {
                let _ = event_tx.try_send(ev);
            }
        }
        FramePayload::AudioConfig(ac) => {
            send_critical_event(event_tx, SessionEvent::AudioConfig(ac)).await;
        }
        FramePayload::AudioFrame(af) => {
            let _ = event_tx.try_send(SessionEvent::AudioFrame {
                seq_id: frame.header.seq_id,
                timestamp_us: frame.header.timestamp_us,
                frame: af,
            });
        }
        _ => {}
    }
}
