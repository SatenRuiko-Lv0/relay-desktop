use std::sync::{Arc, RwLock};
use std::time::Duration;

use rand::Rng;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use core_proto::{
    encode_cleartext, Channel, ClientAuthHandshake, Direction, Frame, FramePayload, IdrReason,
    IdentityKeypair, RelayStatus, RequestIdr, RequestMonitors, Role,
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
    clear_stats_transport, decode_pre_auth_control, extract_aead_nonce, extract_media_wire_record,
    extract_wire_record, handle_p2p_refresh_candidates, handle_p2p_set_enabled,
    is_lan_direct_kind, live_ewma_rtt_ms, send_critical_event, spawn_lan_relay_keepalive_task,
    stop_writer_task, sync_stats_direct_fields, wait_watch_true, AeadSession,
    LanUpgradeCoordinator, P2pRefreshState, SessionCommand, SessionEvent, SessionHandle,
    SessionState, SessionStats, LAN_FALLBACK_REPLAY_GRACE,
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

fn normalize_noise_mode(mode: TransportMode) -> TransportMode {
    if mode == TransportMode::NoiseUdp {
        TransportMode::NoiseUdp
    } else {
        TransportMode::Auto
    }
}

const CLIENT_CTRL_WRITE_TIMEOUT: Duration = Duration::from_secs(8);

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
    let is_noise_udp = credential.relay_config.is_noise_udp();
    let mut current_mode = if is_noise_udp {
        normalize_noise_mode(config.transport_mode)
    } else {
        config.transport_mode
    };
    let mut p2p_enabled = config.enable_lan_probe;
    let mut current_session_mode = config.initial_session_mode;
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
        tcfg.stun_servers = config.stun_servers.clone();
        tcfg.fec_mode = config.fec_mode;

        let outcome = run_single_client_attempt(
            &credential,
            &identity,
            connector.as_ref(),
            tcfg,
            &config,
            &mut current_mode,
            &mut p2p_enabled,
            &mut current_session_mode,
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
                    is_noise_udp,
                    &mut current_mode,
                    &mut p2p_enabled,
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
                    is_noise_udp,
                    &mut current_mode,
                    &mut p2p_enabled,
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
            AttemptOutcome::ModeSwitchRequested { was_connected } => {
                if was_connected {
                    ever_connected = true;
                }
                backoff.reset();
                continue;
            }
        }
    }
}

enum AttemptOutcome {
    UserDisconnected,
    ModeSwitchRequested { was_connected: bool },
    FailedBeforeConnect(ClientError),
    EstablishedThenFailed(ClientError),
}

#[allow(clippy::too_many_arguments)]
async fn handle_attempt_error(
    err: ClientError,
    is_noise_udp: bool,
    current_mode: &mut TransportMode,
    p2p_enabled: &mut bool,
    backoff: &mut ReconnectBackoff,
    cmd_rx: &mut mpsc::Receiver<SessionCommand>,
    event_tx: &mpsc::Sender<SessionEvent>,
    state_tx: &watch::Sender<SessionState>,
    stats: &Arc<RwLock<SessionStats>>,
) -> bool {
    clear_stats_transport(stats);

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
                        let effective = if is_noise_udp {
                            normalize_noise_mode(new_mode)
                        } else {
                            new_mode
                        };
                        if *current_mode != effective {
                            *current_mode = effective;
                            backoff.reset();
                            return false;
                        }
                    }
                    Some(SessionCommand::SetP2pEnabled(en)) => {
                        *p2p_enabled = en;
                    }
                    Some(SessionCommand::RefreshP2pCandidates) => {}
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
    p2p_enabled: &mut bool,
    current_session_mode: &mut Option<core_proto::SessionModeConfig>,
    is_reconnect: bool,
    cmd_rx: &mut mpsc::Receiver<SessionCommand>,
    event_tx: &mpsc::Sender<SessionEvent>,
    state_tx: &watch::Sender<SessionState>,
    stats: &Arc<RwLock<SessionStats>>,
    backoff: &mut ReconnectBackoff,
    reconnect_count: &mut u32,
) -> AttemptOutcome {
    let is_noise_udp = credential.relay_config.is_noise_udp();
    let transport: Box<dyn Transport> = tokio::select! {
        biased;
        cmd = drain_disconnect_while_connecting(cmd_rx, p2p_enabled, is_noise_udp) => {
            match cmd {
                Some(TransportModeOrDisconnect::Disconnect) | None => return AttemptOutcome::UserDisconnected,
                Some(TransportModeOrDisconnect::Mode(m)) => {
                    *current_mode = m;
                    return AttemptOutcome::ModeSwitchRequested { was_connected: false };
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
            cmd = drain_disconnect_while_connecting(cmd_rx, p2p_enabled, is_noise_udp) => Err(cmd),
            res = wait_for_peer_paired(transport.as_ref(), config.peer_wait_timeout) => Ok(res),
        };
        match wait_outcome {
            Err(Some(TransportModeOrDisconnect::Mode(m))) => {
                *current_mode = m;
                let _ = transport.close().await;
                return AttemptOutcome::ModeSwitchRequested { was_connected: false };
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
        cmd = drain_disconnect_while_connecting(cmd_rx, p2p_enabled, is_noise_udp) => Err(cmd),
        res = perform_client_e2ee_auth(
            transport.as_ref(),
            credential,
            identity,
            config,
            *current_session_mode,
            event_tx,
        ) => Ok(res),
    };

    let mut aead = match auth_outcome {
        Err(Some(TransportModeOrDisconnect::Mode(m))) => {
            *current_mode = m;
            let _ = transport.close().await;
            return AttemptOutcome::ModeSwitchRequested { was_connected: false };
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
        cmd = drain_disconnect_while_connecting(cmd_rx, p2p_enabled, is_noise_udp) => Err(cmd),
        res = transport.open_media() => Ok(res),
    };
    match media_outcome {
        Err(Some(TransportModeOrDisconnect::Mode(m))) => {
            *current_mode = m;
            let _ = transport.close_media().await;
            let _ = transport.close().await;
            return AttemptOutcome::ModeSwitchRequested { was_connected: false };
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
        s.direct_path = transport.direct_path_kind();
        s.direct_control_active = transport.direct_control_active();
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

    // Send initial preview mode directive immediately after open_media before RequestIdr.
    if let Some(mode_cfg) = *current_session_mode {
        if mode_cfg.mode == core_proto::SessionMode::Preview {
            if let Err(outcome) = send_startup_control(
                transport.as_ref(),
                &mut aead,
                FramePayload::SessionModeConfig(mode_cfg),
                event_tx,
            )
            .await
            {
                return outcome;
            }
        }
    }

    // Request IDR automatically on initial connect and reconnect recovery.
    let idr_reason = if is_reconnect {
        IdrReason::Recovery
    } else {
        IdrReason::Initial
    };
    if let Err(outcome) = send_startup_control(
        transport.as_ref(),
        &mut aead,
        FramePayload::RequestIdr(RequestIdr { reason: idr_reason }),
        event_tx,
    )
    .await
    {
        return outcome;
    }

    if let Err(outcome) = send_startup_control(
        transport.as_ref(),
        &mut aead,
        FramePayload::RequestMonitors(RequestMonitors {}),
        event_tx,
    )
    .await
    {
        return outcome;
    }

    if let Err(outcome) = send_startup_control(
        transport.as_ref(),
        &mut aead,
        FramePayload::SystemAction(core_proto::SystemAction::QueryLockState),
        event_tx,
    )
    .await
    {
        return outcome;
    }

    let mut initial_lan_cands: Option<core_proto::LanCandidates> = None;
    let mut stun_cands: Option<(
        oneshot::Receiver<Option<core_proto::LanCandidates>>,
        tokio::task::JoinHandle<()>,
    )> = None;
    if *p2p_enabled && *current_mode != TransportMode::ForceWss {
        if let Some(cands) = transport.local_lan_candidates() {
            if let Err(outcome) = send_startup_control(
                transport.as_ref(),
                &mut aead,
                FramePayload::LanCandidates(cands.clone()),
                event_tx,
            )
            .await
            {
                return outcome;
            }
            initial_lan_cands = Some(cands);
        }
        stun_cands = Some(P2pRefreshState::spawn_discovery_task(&transport));
    }

    let mut saw_host_mode_b = false;
    let loop_res = run_active_client_loop(
        Arc::clone(&transport),
        &mut aead,
        config,
        is_noise_udp,
        current_mode,
        p2p_enabled,
        current_session_mode,
        backoff,
        cmd_rx,
        event_tx,
        state_tx,
        stats,
        &mut saw_host_mode_b,
        initial_lan_cands,
        stun_cands,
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
        Ok(LoopExit::SwitchMode) => AttemptOutcome::ModeSwitchRequested { was_connected: true },
        Err(e) => AttemptOutcome::EstablishedThenFailed(e),
    }
}

async fn send_startup_control(
    transport: &dyn Transport,
    aead: &mut AeadSession,
    payload: FramePayload,
    event_tx: &mpsc::Sender<SessionEvent>,
) -> Result<(), AttemptOutcome> {
    let enc = match aead.build_and_encrypt(Channel::Control, payload) {
        Ok(enc) => enc,
        Err(e) => {
            let _ = transport.close().await;
            return Err(AttemptOutcome::EstablishedThenFailed(e));
        }
    };
    if let Err(e) = transport.send(Channel::Control, &enc).await {
        if let Some(auth_err) =
            drain_control_auth_reject(transport, aead, true, event_tx).await
        {
            let _ = transport.close().await;
            return Err(AttemptOutcome::FailedBeforeConnect(auth_err));
        }
        let _ = transport.close().await;
        return Err(AttemptOutcome::EstablishedThenFailed(e.into()));
    }
    Ok(())
}

enum TransportModeOrDisconnect {
    Disconnect,
    Mode(TransportMode),
}

async fn drain_disconnect_while_connecting(
    cmd_rx: &mut mpsc::Receiver<SessionCommand>,
    p2p_enabled: &mut bool,
    is_noise_udp: bool,
) -> Option<TransportModeOrDisconnect> {
    loop {
        match cmd_rx.recv().await {
            None | Some(SessionCommand::Disconnect) => {
                return Some(TransportModeOrDisconnect::Disconnect);
            }
            Some(SessionCommand::SwitchTransportMode(m)) => {
                let effective = if is_noise_udp {
                    normalize_noise_mode(m)
                } else {
                    m
                };
                return Some(TransportModeOrDisconnect::Mode(effective));
            }
            Some(SessionCommand::SetP2pEnabled(en)) => {
                *p2p_enabled = en;
            }
            Some(SessionCommand::RefreshP2pCandidates) => {}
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
    session_mode: Option<core_proto::SessionModeConfig>,
    event_tx: &mpsc::Sender<SessionEvent>,
) -> Result<AeadSession, ClientError> {
    let is_preview = session_mode
        .is_some_and(|m| m.mode == core_proto::SessionMode::Preview);
    let (hs, hello) = ClientAuthHandshake::start_with_preview(
        identity,
        credential.room_id.clone(),
        config.capabilities.clone(),
        Some(credential.host_id_pub),
        is_preview,
    )?;
    let hello_frame = Frame::new(1, 0, FramePayload::AuthHello(hello))?;
    let hello_wire = encode_cleartext(&hello_frame)?;
    tokio::time::timeout(
        config.handshake_timeout,
        transport.send(Channel::Control, &hello_wire),
    )
    .await
    .map_err(|_| ClientError::HandshakeTimeout)??;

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
    tokio::time::timeout(
        config.handshake_timeout,
        transport.send(Channel::Control, &confirm_wire),
    )
    .await
    .map_err(|_| ClientError::HandshakeTimeout)??;

    Ok(AeadSession::new(session_keys, Direction::ClientToHost))
}

async fn drain_control_auth_reject(
    transport: &dyn Transport,
    aead: &mut AeadSession,
    allow_pre_auth_reject: bool,
    event_tx: &mpsc::Sender<SessionEvent>,
) -> Option<ClientError> {
    let mut allow_pre_auth_reject = allow_pre_auth_reject;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(400);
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

#[allow(clippy::too_many_arguments)]
async fn sync_client_transport_kind(
    transport: &dyn Transport,
    last_kind: &mut core_transport::TransportKind,
    state_tx: &watch::Sender<SessionState>,
    event_tx: &mpsc::Sender<SessionEvent>,
    stats: &Arc<RwLock<SessionStats>>,
    aead: &AeadSession,
    fallback_replay_floor: &mut Option<(u64, Instant)>,
    ctrl_fallback_replay_floor: &mut Option<(u64, Instant)>,
    p2p_state: &mut P2pRefreshState,
) -> bool {
    let current_kind = transport.kind();
    let current_path = transport.direct_path_kind();
    let current_ctrl = transport.direct_control_active();
    if current_kind != *last_kind {
        let prev_kind = *last_kind;
        *last_kind = current_kind;
        if is_lan_direct_kind(prev_kind) && !is_lan_direct_kind(current_kind) {
            let deadline = Instant::now() + LAN_FALLBACK_REPLAY_GRACE;
            if let Some(floor) = aead.media_last_seen_nonce() {
                *fallback_replay_floor = Some((floor, deadline));
            }
            if let Some(floor) = aead.control_last_seen_nonce() {
                *ctrl_fallback_replay_floor = Some((floor, deadline));
            }
            p2p_state.schedule_fallback_retry(Instant::now());
        } else if is_lan_direct_kind(current_kind) {
            *fallback_replay_floor = None;
            *ctrl_fallback_replay_floor = None;
            p2p_state.on_direct_connected();
        }
        sync_stats_direct_fields(stats, transport, current_kind);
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
        let mut s = stats.write().unwrap();
        if s.direct_path != current_path || s.direct_control_active != current_ctrl {
            s.direct_path = current_path;
            s.direct_control_active = current_ctrl;
        }
        false
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_active_client_loop(
    transport: Arc<dyn Transport>,
    aead: &mut AeadSession,
    config: &SessionConfig,
    is_noise_udp: bool,
    current_mode: &mut TransportMode,
    p2p_enabled: &mut bool,
    current_session_mode: &mut Option<core_proto::SessionModeConfig>,
    backoff: &mut ReconnectBackoff,
    cmd_rx: &mut mpsc::Receiver<SessionCommand>,
    event_tx: &mpsc::Sender<SessionEvent>,
    state_tx: &watch::Sender<SessionState>,
    stats: &Arc<RwLock<SessionStats>>,
    saw_host_mode_b: &mut bool,
    initial_lan_cands: Option<core_proto::LanCandidates>,
    stun_cands: Option<(
        oneshot::Receiver<Option<core_proto::LanCandidates>>,
        tokio::task::JoinHandle<()>,
    )>,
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
    let mut lan_upgrader = LanUpgradeCoordinator::new();
    let mut p2p_state = P2pRefreshState::new(*p2p_enabled, initial_lan_cands.clone(), stun_cands);
    let relay_keepalive_task = spawn_lan_relay_keepalive_task(Arc::clone(&transport));

    const CTRL_URGENT_QUEUE_CAP: usize = 256;
    const CTRL_BULK_QUEUE_CAP: usize = 32;
    type CtrlReply = oneshot::Sender<Result<SendMetrics, ClientError>>;
    type CtrlItem = (FramePayload, Option<CtrlReply>);
    type MoveRelItem = (core_proto::MouseMoveRel, Option<CtrlReply>);
    let (ctrl_urgent_tx, mut ctrl_urgent_rx) = mpsc::channel::<CtrlItem>(CTRL_URGENT_QUEUE_CAP);
    let (ctrl_bulk_tx, mut ctrl_bulk_rx) = mpsc::channel::<CtrlItem>(CTRL_BULK_QUEUE_CAP);
    let latest_ack_slot: Arc<std::sync::Mutex<Option<CtrlItem>>> =
        Arc::new(std::sync::Mutex::new(None));
    let latest_ack_slot_tx = Arc::clone(&latest_ack_slot);
    let latest_move_abs_slot: Arc<std::sync::Mutex<Option<CtrlItem>>> =
        Arc::new(std::sync::Mutex::new(None));
    let latest_move_abs_slot_tx = Arc::clone(&latest_move_abs_slot);
    let latest_move_rel_slot: Arc<std::sync::Mutex<Option<MoveRelItem>>> =
        Arc::new(std::sync::Mutex::new(None));
    let latest_move_rel_slot_tx = Arc::clone(&latest_move_rel_slot);
    let latest_ack_notify = Arc::new(Notify::new());
    let latest_ack_notify_tx = Arc::clone(&latest_ack_notify);
    let (ctrl_fatal_tx, mut ctrl_fatal_rx) = mpsc::channel::<ClientError>(2);
    let (ctrl_stop_tx, mut ctrl_stop_rx) = watch::channel(false);
    let mut ctrl_cipher = aead.take_control_sender();
    let ctrl_transport = Arc::clone(&transport);
    let ctrl_stats = Arc::clone(stats);
    let ctrl_lan_notify = Arc::clone(&lan_notify);
    let mut ctrl_last_kind = last_kind;
    let ctrl_writer_task = tokio::spawn(async move {
        let take_coalesced_move = |abs_slot: &std::sync::Mutex<Option<CtrlItem>>,
                                   rel_slot: &std::sync::Mutex<Option<MoveRelItem>>|
         -> Option<CtrlItem> {
            if let Some(v) = abs_slot.lock().unwrap().take() {
                return Some(v);
            }
            rel_slot
                .lock()
                .unwrap()
                .take()
                .map(|(ev, r)| (FramePayload::MouseMoveRel(ev), r))
        };
        loop {
            if *ctrl_stop_rx.borrow() {
                break;
            }
            let next_item: Option<CtrlItem> = if let Ok(v) = ctrl_urgent_rx.try_recv() {
                Some(v)
            } else {
                let ack_taken = { latest_ack_slot.lock().unwrap().take() };
                if let Some(v) = ack_taken {
                    Some(v)
                } else if let Some(v) =
                    take_coalesced_move(&latest_move_abs_slot, &latest_move_rel_slot)
                {
                    Some(v)
                } else if let Ok(v) = ctrl_bulk_rx.try_recv() {
                    Some(v)
                } else {
                    tokio::select! {
                        biased;
                        _ = wait_watch_true(&mut ctrl_stop_rx) => None,
                        item = ctrl_urgent_rx.recv() => item,
                        _ = latest_ack_notify.notified() => {
                            let taken = { latest_ack_slot.lock().unwrap().take() }
                                .or_else(|| take_coalesced_move(&latest_move_abs_slot, &latest_move_rel_slot));
                            match taken {
                                Some(v) => Some(v),
                                None => continue,
                            }
                        }
                        item = ctrl_bulk_rx.recv() => item,
                    }
                }
            };
            let Some((payload, reply)) = next_item else {
                break;
            };
            let is_internal_heartbeat = matches!(payload, FramePayload::PingPong(_));
            let enc = match ctrl_cipher.build_and_encrypt(payload) {
                Ok(e) => e,
                Err(e) if matches!(e, ClientError::Proto(core_proto::ProtoError::NonceOverflow)) => {
                    if let Some(r) = reply {
                        let _ = r.send(Err(ClientError::Proto(core_proto::ProtoError::NonceOverflow)));
                    }
                    let _ = ctrl_fatal_tx.try_send(e);
                    break;
                }
                Err(e) => {
                    if let Some(r) = reply {
                        let _ = r.send(Err(e));
                    }
                    continue;
                }
            };
            let send_outcome = tokio::select! {
                biased;
                _ = wait_watch_true(&mut ctrl_stop_rx) => {
                    if let Some(r) = reply {
                        let _ = r.send(Err(ClientError::Closed));
                    }
                    break;
                }
                r = tokio::time::timeout(
                    CLIENT_CTRL_WRITE_TIMEOUT,
                    ctrl_transport.send(Channel::Control, &enc),
                ) => r,
            };
            let cur_kind = ctrl_transport.kind();
            if cur_kind != ctrl_last_kind {
                ctrl_last_kind = cur_kind;
                ctrl_lan_notify.notify_one();
            }
            match send_outcome {
                Ok(Ok(metrics)) => {
                    {
                        let mut s = ctrl_stats.write().unwrap();
                        s.tx_bytes = s.tx_bytes.saturating_add(enc.len() as u64);
                        s.tx_control_frames = s.tx_control_frames.saturating_add(1);
                    }
                    if let Some(r) = reply {
                        let _ = r.send(Ok(metrics));
                    }
                }
                Ok(Err(e)) => {
                    let ce = ClientError::from(e);
                    if let Some(r) = reply {
                        let _ = r.send(Err(ClientError::Transport(ce.to_string())));
                    }
                    if is_internal_heartbeat
                        || matches!(
                            ce,
                            ClientError::Closed
                                | ClientError::Transport(_)
                                | ClientError::PeerDisconnected(_)
                        )
                    {
                        let _ = ctrl_fatal_tx.try_send(ce);
                        break;
                    }
                }
                Err(_) => {
                    let ce = ClientError::Transport("client control send timed out".into());
                    if let Some(r) = reply {
                        let _ = r.send(Err(ClientError::Transport(ce.to_string())));
                    }
                    let _ = ctrl_fatal_tx.try_send(ce);
                    break;
                }
            }
        }
    });

    let queue_ctrl = |payload: FramePayload,
                      reply: Option<oneshot::Sender<Result<SendMetrics, ClientError>>>| {
        let push_urgent = |item: CtrlItem| {
            if let Err(err) = ctrl_urgent_tx.try_send(item) {
                let maybe_r = match err {
                    mpsc::error::TrySendError::Full((_, r)) => {
                        r.map(|tx| (tx, ClientError::Transport("control send queue full".into())))
                    }
                    mpsc::error::TrySendError::Closed((_, r)) => {
                        r.map(|tx| (tx, ClientError::Closed))
                    }
                };
                if let Some((tx, ce)) = maybe_r {
                    let _ = tx.send(Err(ce));
                }
            }
        };
        let flush_pending_moves = || {
            if ctrl_urgent_tx.capacity() <= 2 {
                return;
            }
            if let Some(item) = latest_move_abs_slot_tx.lock().unwrap().take() {
                push_urgent(item);
            }
            if let Some((ev, r)) = latest_move_rel_slot_tx.lock().unwrap().take() {
                push_urgent((FramePayload::MouseMoveRel(ev), r));
            }
        };
        match payload {
            FramePayload::MediaAck(_) => {
                if let Some((_, Some(prev_reply))) =
                    latest_ack_slot_tx.lock().unwrap().replace((payload, reply))
                {
                    let _ = prev_reply.send(Ok(SendMetrics { send_stall_ms: 0 }));
                }
                latest_ack_notify_tx.notify_one();
            }
            FramePayload::MouseMoveAbs(_) if ctrl_urgent_tx.capacity() <= CTRL_URGENT_QUEUE_CAP / 2 => {
                // Under congestion, coalesce mouse moves in a separate slot so discrete input,
                // heartbeats, and RequestIdr can always claim the reserved urgent lane.
                if let Some((_, Some(prev_reply))) =
                    latest_move_abs_slot_tx.lock().unwrap().replace((payload, reply))
                {
                    let _ = prev_reply.send(Ok(SendMetrics { send_stall_ms: 0 }));
                }
                latest_ack_notify_tx.notify_one();
            }
            FramePayload::MouseMoveRel(ev) if ctrl_urgent_tx.capacity() <= CTRL_URGENT_QUEUE_CAP / 2 => {
                let mut slot = latest_move_rel_slot_tx.lock().unwrap();
                if let Some((prev_ev, prev_reply)) = slot.take() {
                    if let Some(tx) = prev_reply {
                        let _ = tx.send(Ok(SendMetrics { send_stall_ms: 0 }));
                    }
                    *slot = Some((
                        core_proto::MouseMoveRel {
                            dx: prev_ev.dx.saturating_add(ev.dx),
                            dy: prev_ev.dy.saturating_add(ev.dy),
                        },
                        reply,
                    ));
                } else {
                    *slot = Some((ev, reply));
                }
                drop(slot);
                latest_ack_notify_tx.notify_one();
            }
            FramePayload::ClipboardSync(_) => {
                if let Err(err) = ctrl_bulk_tx.try_send((payload, reply)) {
                    let maybe_r = match err {
                        mpsc::error::TrySendError::Full((_, r)) => {
                            r.map(|tx| (tx, ClientError::Transport("clipboard send queue full".into())))
                        }
                        mpsc::error::TrySendError::Closed((_, r)) => {
                            r.map(|tx| (tx, ClientError::Closed))
                        }
                    };
                    if let Some((tx, ce)) = maybe_r {
                        let _ = tx.send(Err(ce));
                    }
                }
            }
            other => {
                // Flush any coalesced pending mouse move ahead of pointer/input events so clicks
                // and wheel actions always execute at the latest cursor position.
                if matches!(
                    other,
                    FramePayload::MouseMoveAbs(_)
                        | FramePayload::MouseMoveRel(_)
                        | FramePayload::MouseButton(_)
                        | FramePayload::MouseWheel(_)
                        | FramePayload::KeyEvent(_)
                        | FramePayload::TouchEvent(_)
                ) {
                    flush_pending_moves();
                }
                push_urgent((other, reply));
            }
        }
    };

    // Probe RTT immediately at t = 0 under normal heartbeat intervals (respecting tests/callers
    // that configure long deferred intervals such as 60s to observe quiet post-auth control channels).
    if config.heartbeat_interval <= Duration::from_secs(10) {
        queue_ctrl(
            FramePayload::PingPong(tracker.take_initial_ping(Instant::now())),
            None,
        );
    }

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
                _ = wait_watch_true(&mut media_stop_rx) => break,
                item = media_rx.recv() => match item {
                    Some(v) => v,
                    None => break,
                }
            };
            let (payload, reply) = item;
            let is_video = matches!(payload, FramePayload::VideoFrame(_));
            let (wire_seq, enc) = match media_cipher.build_and_encrypt(payload) {
                Ok(e) => e,
                Err(e) if matches!(e, ClientError::Proto(core_proto::ProtoError::NonceOverflow)) => {
                    let _ = reply.send(Err(ClientError::Proto(core_proto::ProtoError::NonceOverflow)));
                    let _ = media_fatal_tx.try_send(e);
                    break;
                }
                Err(e) => {
                    let _ = reply.send(Err(e));
                    continue;
                }
            };
            let send_res = tokio::select! {
                biased;
                _ = wait_watch_true(&mut media_stop_rx) => {
                    let _ = reply.send(Err(ClientError::Closed));
                    break;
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
    let mut ctrl_fallback_replay_floor: Option<(u64, Instant)> = None;
    let mut video_discontinuity_pending = false;
    let mut last_drop_ack_at: Option<Instant> = None;
    let mut last_discontinuity_idr_at: Option<Instant> = None;
    let mut last_loss_idr_at: Option<Instant> = Some(Instant::now());
    let mut video_guard = VideoContinuityGuard::new();
    let video_timer = tokio::time::sleep_until(Instant::now() + Duration::from_secs(3600));
    tokio::pin!(video_timer);
    let mut armed_video_deadline: Option<Instant> = None;
    let p2p_retry_timer = tokio::time::sleep_until(Instant::now() + Duration::from_secs(3600));
    tokio::pin!(p2p_retry_timer);
    let mut armed_p2p_retry_deadline: Option<Instant> = None;

    let res = loop {
        let next_video_deadline = video_guard.next_timeout_deadline();
        if next_video_deadline != armed_video_deadline {
            armed_video_deadline = next_video_deadline;
            if let Some(d) = next_video_deadline {
                video_timer.as_mut().reset(d);
            }
        }
        let next_p2p_deadline = p2p_state.retry_at;
        if next_p2p_deadline != armed_p2p_retry_deadline {
            armed_p2p_retry_deadline = next_p2p_deadline;
            if let Some(d) = next_p2p_deadline {
                p2p_retry_timer.as_mut().reset(d);
            }
        }
        tokio::select! {
            biased;

            _ = lan_notify.notified() => {
                if sync_client_transport_kind(
                    transport.as_ref(),
                    &mut last_kind,
                    state_tx,
                    event_tx,
                    stats,
                    aead,
                    &mut fallback_replay_floor,
                    &mut ctrl_fallback_replay_floor,
                    &mut p2p_state,
                )
                .await
                {
                    video_guard.on_transport_switch(Instant::now());
                    last_loss_idr_at = Some(Instant::now());
                    // Request a fresh IDR immediately after switching onto direct LAN QUIC or falling
                    // back to relay so Host emits a fresh VideoConfig + IDR on the active transport.
                    queue_ctrl(
                        FramePayload::RequestIdr(RequestIdr {
                            reason: IdrReason::Recovery,
                        }),
                        None,
                    );
                }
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
                    &mut ctrl_fallback_replay_floor,
                    &mut p2p_state,
                )
                .await
                {
                    video_guard.on_transport_switch(Instant::now());
                    last_loss_idr_at = Some(Instant::now());
                    queue_ctrl(
                        FramePayload::RequestIdr(RequestIdr {
                            reason: IdrReason::Recovery,
                        }),
                        None,
                    );
                }
            }

            _ = &mut video_timer, if armed_video_deadline.is_some() => {
                armed_video_deadline = None;
                let now = Instant::now();
                match video_guard.poll_timeout_action(now) {
                    Some(VideoTimeoutAction::Discontinuity { last_seq_id }) => {
                        video_discontinuity_pending = true;
                        send_critical_event(
                            event_tx,
                            SessionEvent::VideoDiscontinuity { last_seq_id },
                        )
                        .await;
                        if last_drop_ack_at
                            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(80))
                        {
                            last_drop_ack_at = Some(now);
                            queue_ctrl(
                                FramePayload::MediaAck(core_proto::MediaAck {
                                    last_decoded_seq: last_seq_id,
                                    decode_ms: 0,
                                    recv_queue_depth: 0,
                                }),
                                None,
                            );
                        }
                        if last_loss_idr_at.is_none_or(|t| {
                            now.saturating_duration_since(t)
                                >= effective_idr_cooldown(tracker.ewma_rtt_ms())
                        }) {
                            last_loss_idr_at = Some(now);
                            queue_ctrl(
                                FramePayload::RequestIdr(RequestIdr {
                                    reason: IdrReason::PacketLoss,
                                }),
                                None,
                            );
                        }
                    }
                    Some(VideoTimeoutAction::RetryIdr) => {
                        queue_ctrl(
                            FramePayload::RequestIdr(RequestIdr {
                                reason: IdrReason::Recovery,
                            }),
                            None,
                        );
                    }
                    None => {}
                }
            }

            stun_res = async {
                if let Some(rx) = p2p_state.discovery_rx.as_mut() {
                    rx.await
                } else {
                    std::future::pending().await
                }
            }, if p2p_state.discovery_rx.is_some() => {
                p2p_state.clear_discovery();
                if let Ok(Some(cands)) = stun_res {
                    if let Some(to_send) = p2p_state.on_discovery_finished(cands) {
                        if !is_lan_direct_kind(transport.kind()) && p2p_state.enabled {
                            queue_ctrl(FramePayload::LanCandidates(to_send), None);
                        }
                    }
                }
            }

            _ = &mut p2p_retry_timer, if armed_p2p_retry_deadline.is_some() => {
                armed_p2p_retry_deadline = None;
                p2p_state.retry_at = None;
                if p2p_state.enabled && !is_lan_direct_kind(transport.kind()) {
                    p2p_state.schedule_fallback_retry(Instant::now());
                    handle_p2p_refresh_candidates(
                        *current_mode != TransportMode::ForceWss,
                        &mut p2p_state,
                        &mut lan_upgrader,
                        &transport,
                        stats,
                        &lan_notify,
                        live_ewma_rtt_ms(tracker.ewma_rtt_ms()),
                    );
                }
            }

            maybe_err = ctrl_fatal_rx.recv() => {
                if let Some(err) = maybe_err {
                    break Err(err);
                }
                break Err(ClientError::Closed);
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
                        let effective = if is_noise_udp {
                            normalize_noise_mode(new_mode)
                        } else {
                            new_mode
                        };
                        if *current_mode != effective {
                            *current_mode = effective;
                            break Ok(LoopExit::SwitchMode);
                        }
                    }
                    Some(SessionCommand::SetP2pEnabled(enabled)) => {
                        *p2p_enabled = enabled;
                        handle_p2p_set_enabled(
                            enabled,
                            *current_mode != TransportMode::ForceWss,
                            &mut p2p_state,
                            &mut lan_upgrader,
                            &transport,
                            stats,
                            &lan_notify,
                            live_ewma_rtt_ms(tracker.ewma_rtt_ms()),
                            &queue_ctrl,
                        )
                        .await;
                        if sync_client_transport_kind(
                            transport.as_ref(),
                            &mut last_kind,
                            state_tx,
                            event_tx,
                            stats,
                            aead,
                            &mut fallback_replay_floor,
                            &mut ctrl_fallback_replay_floor,
                            &mut p2p_state,
                        )
                        .await
                        {
                            video_guard.on_transport_switch(Instant::now());
                            last_loss_idr_at = Some(Instant::now());
                            queue_ctrl(
                                FramePayload::RequestIdr(RequestIdr {
                                    reason: IdrReason::Recovery,
                                }),
                                None,
                            );
                        }
                    }
                    Some(SessionCommand::RefreshP2pCandidates) => {
                        handle_p2p_refresh_candidates(
                            *current_mode != TransportMode::ForceWss,
                            &mut p2p_state,
                            &mut lan_upgrader,
                            &transport,
                            stats,
                            &lan_notify,
                            live_ewma_rtt_ms(tracker.ewma_rtt_ms()),
                        );
                    }
                    Some(SessionCommand::SendControl { payload, reply }) => {
                        if let FramePayload::SessionModeConfig(mode_cfg) = &payload {
                            *current_session_mode = Some(*mode_cfg);
                            if mode_cfg.mode == core_proto::SessionMode::Interactive {
                                backoff.set_enabled(true);
                            }
                        }
                        queue_ctrl(payload, Some(reply));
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
                if sync_client_transport_kind(
                    transport.as_ref(),
                    &mut last_kind,
                    state_tx,
                    event_tx,
                    stats,
                    aead,
                    &mut fallback_replay_floor,
                    &mut ctrl_fallback_replay_floor,
                    &mut p2p_state,
                )
                .await
                {
                    video_guard.on_transport_switch(Instant::now());
                    last_loss_idr_at = Some(Instant::now());
                    queue_ctrl(
                        FramePayload::RequestIdr(RequestIdr {
                            reason: IdrReason::Recovery,
                        }),
                        None,
                    );
                }
                let bytes = match extract_wire_record(msg) {
                    Ok(Some(b)) => b,
                    Ok(None) => continue,
                    Err(e) => break Err(e),
                };
                let now = Instant::now();
                let wire_nonce = extract_aead_nonce(&bytes);
                let frame = match aead.decrypt_and_validate(Channel::Control, &bytes) {
                    Ok(f) => {
                        *saw_host_mode_b = true;
                        if let Some((floor, deadline)) = ctrl_fallback_replay_floor {
                            if now <= deadline {
                                if wire_nonce.is_some_and(|n| n <= floor) {
                                    tracing::debug!(
                                        nonce = ?wire_nonce,
                                        floor,
                                        "discarded stale pre-upgrade relay control packet on client after LAN fallback"
                                    );
                                    continue;
                                }
                            } else {
                                ctrl_fallback_replay_floor = None;
                            }
                        }
                        tracker.on_rx_any(now);
                        {
                            let mut s = stats.write().unwrap();
                            s.rx_bytes = s.rx_bytes.saturating_add(bytes.len() as u64);
                            s.rx_control_frames = s.rx_control_frames.saturating_add(1);
                        }
                        f
                    }
                    Err(ClientError::Proto(core_proto::ProtoError::ReplayNonce { nonce, .. }))
                        if ctrl_fallback_replay_floor
                            .is_some_and(|(floor, deadline)| nonce <= floor && now <= deadline) =>
                    {
                        tracing::debug!(
                            nonce,
                            "discarded stale pre-upgrade relay control packet on client after LAN fallback"
                        );
                        continue;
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
                    &queue_ctrl,
                    *current_mode,
                    &mut tracker,
                    now,
                    event_tx,
                    stats,
                    &mut lan_upgrader,
                    &lan_notify,
                    &mut p2p_state,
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
                    &mut ctrl_fallback_replay_floor,
                    &mut p2p_state,
                )
                .await
                {
                    video_guard.on_transport_switch(Instant::now());
                    last_loss_idr_at = Some(Instant::now());
                    queue_ctrl(
                        FramePayload::RequestIdr(RequestIdr {
                            reason: IdrReason::Recovery,
                        }),
                        None,
                    );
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
                    &mut ctrl_fallback_replay_floor,
                    &mut p2p_state,
                )
                .await
                {
                    video_guard.on_transport_switch(Instant::now());
                    last_loss_idr_at = Some(Instant::now());
                    queue_ctrl(
                        FramePayload::RequestIdr(RequestIdr {
                            reason: IdrReason::Recovery,
                        }),
                        None,
                    );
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
                let now = Instant::now();
                let wire_nonce = extract_aead_nonce(&bytes);
                let frame = match aead.decrypt_and_validate(Channel::Media, &bytes) {
                    Ok(f) => {
                        *saw_host_mode_b = true;
                        // With sliding-window media replay guard, explicitly filter authenticated
                        // stale pre-upgrade packets (nonce <= floor) for the full fallback grace window.
                        if let Some((floor, deadline)) = fallback_replay_floor {
                            if now <= deadline {
                                if wire_nonce.is_some_and(|n| n <= floor) {
                                    tracing::debug!(
                                        nonce = ?wire_nonce,
                                        floor,
                                        "discarded stale pre-upgrade relay media packet after LAN fallback"
                                    );
                                    continue;
                                }
                            } else {
                                fallback_replay_floor = None;
                            }
                        }
                        {
                            let mut s = stats.write().unwrap();
                            s.rx_bytes = s.rx_bytes.saturating_add(bytes.len() as u64);
                        }
                        f
                    }
                    Err(ClientError::Proto(core_proto::ProtoError::ReplayNonce { nonce, last })) => {
                        tracing::debug!(
                            nonce,
                            last,
                            "discarded stale/duplicate out-of-window media record on client"
                        );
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
                match &frame.payload {
                    FramePayload::VideoConfig(_) => {
                        video_guard.on_video_config(now);
                        last_loss_idr_at = Some(now);
                        let _ = dispatch_client_media_frame(
                            frame,
                            event_tx,
                            stats,
                            &mut video_discontinuity_pending,
                        )
                        .await;
                    }
                    FramePayload::VideoFrame(_) => match video_guard.on_video_frame(frame, now) {
                        VideoGuardDecision::Emit(frames) => {
                            for f in frames {
                                match dispatch_client_media_frame(
                                    f,
                                    event_tx,
                                    stats,
                                    &mut video_discontinuity_pending,
                                )
                                .await
                                {
                                    MediaDispatchOutcome::Ok => {}
                                    MediaDispatchOutcome::IdrDeliveryFailed => {
                                        let dnow = Instant::now();
                                        video_guard.on_idr_delivery_failed(dnow);
                                        if last_discontinuity_idr_at.is_none_or(|t| {
                                            dnow.saturating_duration_since(t)
                                                >= Duration::from_millis(500)
                                        }) {
                                            last_discontinuity_idr_at = Some(dnow);
                                            queue_ctrl(
                                                FramePayload::RequestIdr(RequestIdr {
                                                    reason: IdrReason::Recovery,
                                                }),
                                                None,
                                            );
                                        }
                                        break;
                                    }
                                    MediaDispatchOutcome::DroppedSeq(dropped_seq) => {
                                        let dnow = Instant::now();
                                        if last_drop_ack_at.is_none_or(|t| {
                                            dnow.saturating_duration_since(t)
                                                >= Duration::from_millis(80)
                                        }) {
                                            last_drop_ack_at = Some(dnow);
                                            queue_ctrl(
                                                FramePayload::MediaAck(core_proto::MediaAck {
                                                    last_decoded_seq: dropped_seq,
                                                    decode_ms: 0,
                                                    recv_queue_depth: 512,
                                                }),
                                                None,
                                            );
                                        }
                                        if last_discontinuity_idr_at.is_none_or(|t| {
                                            dnow.saturating_duration_since(t)
                                                >= Duration::from_millis(1_500)
                                        }) {
                                            last_discontinuity_idr_at = Some(dnow);
                                            queue_ctrl(
                                                FramePayload::RequestIdr(RequestIdr {
                                                    reason: IdrReason::Recovery,
                                                }),
                                                None,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        VideoGuardDecision::Discontinuity { last_seq_id } => {
                            video_discontinuity_pending = true;
                            send_critical_event(
                                event_tx,
                                SessionEvent::VideoDiscontinuity { last_seq_id },
                            )
                            .await;
                            if last_drop_ack_at.is_none_or(|t| {
                                now.saturating_duration_since(t) >= Duration::from_millis(80)
                            }) {
                                last_drop_ack_at = Some(now);
                                queue_ctrl(
                                    FramePayload::MediaAck(core_proto::MediaAck {
                                        last_decoded_seq: last_seq_id,
                                        decode_ms: 0,
                                        recv_queue_depth: 0,
                                    }),
                                    None,
                                );
                            }
                            if last_loss_idr_at.is_none_or(|t| {
                                now.saturating_duration_since(t)
                                    >= effective_idr_cooldown(tracker.ewma_rtt_ms())
                            }) {
                                last_loss_idr_at = Some(now);
                                queue_ctrl(
                                    FramePayload::RequestIdr(RequestIdr {
                                        reason: IdrReason::PacketLoss,
                                    }),
                                    None,
                                );
                            }
                        }
                        VideoGuardDecision::NeedIdr { seq_id } => {
                            if last_drop_ack_at.is_none_or(|t| {
                                now.saturating_duration_since(t) >= Duration::from_millis(80)
                            }) {
                                last_drop_ack_at = Some(now);
                                queue_ctrl(
                                    FramePayload::MediaAck(core_proto::MediaAck {
                                        last_decoded_seq: seq_id,
                                        decode_ms: 0,
                                        recv_queue_depth: 0,
                                    }),
                                    None,
                                );
                            }
                            if last_loss_idr_at.is_none_or(|t| {
                                now.saturating_duration_since(t)
                                    >= effective_idr_cooldown(tracker.ewma_rtt_ms())
                            }) {
                                last_loss_idr_at = Some(now);
                                queue_ctrl(
                                    FramePayload::RequestIdr(RequestIdr {
                                        reason: IdrReason::PacketLoss,
                                    }),
                                    None,
                                );
                            }
                        }
                        VideoGuardDecision::Buffered | VideoGuardDecision::DropSilent => {}
                    },
                    _ => {
                        let _ = dispatch_client_media_frame(
                            frame,
                            event_tx,
                            stats,
                            &mut video_discontinuity_pending,
                        )
                        .await;
                    }
                }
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
                    &mut ctrl_fallback_replay_floor,
                    &mut p2p_state,
                )
                .await
                {
                    video_guard.on_transport_switch(Instant::now());
                    last_loss_idr_at = Some(Instant::now());
                    queue_ctrl(
                        FramePayload::RequestIdr(RequestIdr {
                            reason: IdrReason::Recovery,
                        }),
                        None,
                    );
                }
                let now = Instant::now();
                video_guard.set_rtt_ms(tracker.ewma_rtt_ms());
                if let Some(elapsed_ms) = tracker.is_timed_out(now) {
                    break Err(ClientError::HeartbeatTimeout { elapsed_ms });
                }
                if let Some(ping) = tracker.next_ping_if_due(now) {
                    queue_ctrl(FramePayload::PingPong(ping), None);
                }
            }
        }
    };

    stop_writer_task(&ctrl_stop_tx, ctrl_writer_task).await;
    stop_writer_task(&media_stop_tx, media_writer_task).await;
    relay_keepalive_task.abort();
    lan_upgrader.abort();
    res
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_client_control_frame<F>(
    frame: Frame,
    transport: &Arc<dyn Transport>,
    queue_ctrl: &F,
    current_mode: TransportMode,
    tracker: &mut HeartbeatTracker,
    now: Instant,
    event_tx: &mpsc::Sender<SessionEvent>,
    stats: &Arc<RwLock<SessionStats>>,
    lan_upgrader: &mut LanUpgradeCoordinator,
    lan_notify: &Arc<Notify>,
    p2p_state: &mut P2pRefreshState,
) -> Result<Option<ClientError>, ClientError>
where
    F: Fn(FramePayload, Option<oneshot::Sender<Result<SendMetrics, ClientError>>>),
{
    match frame.payload {
        FramePayload::PingPong(pp) => {
            if !pp.is_pong {
                let pong = tracker.on_rx_ping(pp, now);
                queue_ctrl(FramePayload::PingPong(pong), None);
            } else if let Some(rtt_ms) = tracker.on_rx_pong(pp, now) {
                let snap = {
                    let mut s = stats.write().unwrap();
                    s.last_rtt_ms = rtt_ms;
                    s.ewma_rtt_ms = tracker.ewma_rtt_ms();
                    s.min_rtt_ms = tracker.min_rtt_ms();
                    s.active_transport = Some(transport.kind());
                    s.direct_path = transport.direct_path_kind();
                    s.direct_control_active = transport.direct_control_active();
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
            p2p_state.last_peer_cands = Some(cands.clone());
            if p2p_state.enabled
                && current_mode != TransportMode::ForceWss
                && !is_lan_direct_kind(transport.kind())
            {
                lan_upgrader.submit(
                    cands,
                    live_ewma_rtt_ms(tracker.ewma_rtt_ms()),
                    transport,
                    stats,
                    lan_notify,
                );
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
        FramePayload::HostLockState(ls) => {
            send_critical_event(event_tx, SessionEvent::HostLockState(ls)).await;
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
    Ok(None)
}

enum MediaDispatchOutcome {
    Ok,
    DroppedSeq(u32),
    IdrDeliveryFailed,
}

async fn dispatch_client_media_frame(
    frame: Frame,
    event_tx: &mpsc::Sender<SessionEvent>,
    stats: &Arc<RwLock<SessionStats>>,
    video_discontinuity_pending: &mut bool,
) -> MediaDispatchOutcome {
    match frame.payload {
        FramePayload::VideoConfig(vc) => {
            send_critical_event(event_tx, SessionEvent::VideoConfig(vc)).await;
            MediaDispatchOutcome::Ok
        }
        FramePayload::VideoFrame(vf) => {
            let is_idr = vf.is_idr;
            let seq_id = frame.header.seq_id;
            {
                let mut s = stats.write().unwrap();
                s.rx_video_frames = s.rx_video_frames.saturating_add(1);
                s.last_decoded_video_seq = seq_id;
            }
            if is_idr {
                let ev = SessionEvent::VideoFrame {
                    seq_id,
                    timestamp_us: frame.header.timestamp_us,
                    frame: vf,
                };
                if send_critical_event(event_tx, ev).await {
                    *video_discontinuity_pending = false;
                    MediaDispatchOutcome::Ok
                } else {
                    *video_discontinuity_pending = true;
                    MediaDispatchOutcome::IdrDeliveryFailed
                }
            } else if *video_discontinuity_pending {
                MediaDispatchOutcome::DroppedSeq(seq_id)
            } else {
                let ev = SessionEvent::VideoFrame {
                    seq_id,
                    timestamp_us: frame.header.timestamp_us,
                    frame: vf,
                };
                if event_tx.try_send(ev).is_err() {
                    *video_discontinuity_pending = true;
                    send_critical_event(
                        event_tx,
                        SessionEvent::VideoDiscontinuity { last_seq_id: seq_id },
                    )
                    .await;
                    MediaDispatchOutcome::DroppedSeq(seq_id)
                } else {
                    MediaDispatchOutcome::Ok
                }
            }
        }
        FramePayload::AudioConfig(ac) => {
            send_critical_event(event_tx, SessionEvent::AudioConfig(ac)).await;
            MediaDispatchOutcome::Ok
        }
        FramePayload::AudioFrame(af) => {
            let _ = event_tx.try_send(SessionEvent::AudioFrame {
                seq_id: frame.header.seq_id,
                timestamp_us: frame.header.timestamp_us,
                frame: af,
            });
            MediaDispatchOutcome::Ok
        }
        _ => MediaDispatchOutcome::Ok,
    }
}

const VIDEO_REORDER_WINDOW: i32 = 6;
const VIDEO_REORDER_HOLD: Duration = Duration::from_millis(45);
const VIDEO_LOSS_IDR_COOLDOWN: Duration = Duration::from_millis(350);
const VIDEO_AWAITING_IDR_RETRY_INITIAL: Duration = Duration::from_millis(600);
const VIDEO_AWAITING_IDR_RETRY_MAX: Duration = Duration::from_millis(2_000);
const VIDEO_MAX_AWAITING_IDR_RETRIES: u32 = 5;

#[inline]
fn effective_idr_cooldown(ewma_rtt_ms: f64) -> Duration {
    if ewma_rtt_ms <= 0.0 {
        VIDEO_LOSS_IDR_COOLDOWN
    } else {
        VIDEO_LOSS_IDR_COOLDOWN
            .max(Duration::from_millis((ewma_rtt_ms * 1.5) as u64))
            .min(Duration::from_millis(2500))
    }
}

#[inline]
fn vseq_next(s: u16) -> u16 {
    if s == u16::MAX { 1 } else { s + 1 }
}

/// Signed ring distance from `from` to `to` over `1..=65535` (mod 65535).
#[inline]
fn vseq_distance(from: u16, to: u16) -> i32 {
    let a = (from - 1) as i32;
    let b = (to - 1) as i32;
    let mut d = b - a;
    if d > 32_767 {
        d -= 65_535;
    } else if d < -32_767 {
        d += 65_535;
    }
    d
}

#[derive(Debug)]
enum VideoGuardDecision {
    Emit(Vec<Frame>),
    Buffered,
    DropSilent,
    NeedIdr { seq_id: u32 },
    Discontinuity { last_seq_id: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VideoTimeoutAction {
    Discontinuity { last_seq_id: u32 },
    RetryIdr,
}

/// Per-video-frame continuity & bounded reorder guard keyed by `FrameHeader::reserved`
/// (`1..=65535` non-zero sequence stamped by `MediaSendCipher`).
///
/// Guarantees that lost/missing P-frames NEVER enter `MediaCodec` (preventing persistent
/// macroblock corruption/"花屏") while absorbing brief out-of-order UDP delivery (up to
/// `6` frames / `45ms`) seamlessly and accepting post-`VideoConfig`/recovery IDRs that
/// arrive after newer unreliable P-frames.
struct VideoContinuityGuard {
    awaiting_idr: bool,
    expected_vseq: Option<u16>,
    last_emitted_vseq: Option<u16>,
    reorder_buf: Vec<(u16, Frame, Instant)>,
    gap_since: Option<Instant>,
    video_config_grace_until: Option<Instant>,
    idr_retry_at: Option<Instant>,
    idr_retry_count: u32,
    reorder_hold: Duration,
    idr_retry_initial: Duration,
    idr_retry_max: Duration,
}

impl VideoContinuityGuard {
    fn new() -> Self {
        Self::new_at(Instant::now())
    }

    fn new_at(now: Instant) -> Self {
        Self {
            awaiting_idr: true,
            expected_vseq: None,
            last_emitted_vseq: None,
            reorder_buf: Vec::with_capacity(VIDEO_REORDER_WINDOW as usize + 1),
            gap_since: None,
            video_config_grace_until: None,
            idr_retry_at: Some(now + VIDEO_AWAITING_IDR_RETRY_INITIAL),
            idr_retry_count: 0,
            reorder_hold: VIDEO_REORDER_HOLD,
            idr_retry_initial: VIDEO_AWAITING_IDR_RETRY_INITIAL,
            idr_retry_max: VIDEO_AWAITING_IDR_RETRY_MAX,
        }
    }

    fn set_rtt_ms(&mut self, ewma_rtt_ms: f64) {
        if ewma_rtt_ms > 0.0 {
            self.reorder_hold = Duration::from_millis((ewma_rtt_ms / 4.0) as u64)
                .clamp(VIDEO_REORDER_HOLD, Duration::from_millis(120));
            self.idr_retry_initial = Duration::from_millis((ewma_rtt_ms * 1.8) as u64)
                .clamp(VIDEO_AWAITING_IDR_RETRY_INITIAL, Duration::from_millis(3000));
            self.idr_retry_max = VIDEO_AWAITING_IDR_RETRY_MAX
                .max(self.idr_retry_initial.saturating_mul(2))
                .min(Duration::from_millis(6000));
        }
    }

    fn arm_idr_retry(&mut self, now: Instant) {
        self.idr_retry_count = 0;
        self.idr_retry_at = Some(now + self.idr_retry_initial);
    }

    fn on_video_config(&mut self, now: Instant) {
        self.awaiting_idr = true;
        self.expected_vseq = None;
        self.gap_since = None;
        self.video_config_grace_until = Some(now + self.reorder_hold);
        let hold = self.reorder_hold;
        self.reorder_buf
            .retain(|(_, _, ts)| now.saturating_duration_since(*ts) < hold);
        self.arm_idr_retry(now);
    }

    fn on_transport_switch(&mut self, now: Instant) {
        self.awaiting_idr = true;
        self.expected_vseq = None;
        self.last_emitted_vseq = None;
        self.gap_since = None;
        self.video_config_grace_until = Some(now + self.reorder_hold);
        self.reorder_buf.clear();
        self.arm_idr_retry(now);
    }

    fn on_idr_delivery_failed(&mut self, now: Instant) {
        self.awaiting_idr = true;
        self.expected_vseq = None;
        self.gap_since = None;
        self.reorder_buf.clear();
        self.arm_idr_retry(now);
    }

    fn next_timeout_deadline(&self) -> Option<Instant> {
        if self.awaiting_idr {
            self.idr_retry_at
        } else {
            self.gap_since.map(|t| t + self.reorder_hold)
        }
    }

    fn drain_consecutive(&mut self, out: &mut Vec<Frame>) {
        while let Some(exp) = self.expected_vseq {
            if let Some(pos) = self.reorder_buf.iter().position(|(vs, _, _)| *vs == exp) {
                let (_, next_frame, _) = self.reorder_buf.swap_remove(pos);
                self.last_emitted_vseq = Some(exp);
                self.expected_vseq = Some(vseq_next(exp));
                out.push(next_frame);
            } else {
                break;
            }
        }
    }

    fn refresh_gap_since(&mut self) {
        self.gap_since = self.reorder_buf.iter().map(|(_, _, ts)| *ts).min();
    }

    fn on_video_frame(&mut self, frame: Frame, now: Instant) -> VideoGuardDecision {
        let vseq = frame.header.reserved;
        if vseq == 0 {
            return VideoGuardDecision::Emit(vec![frame]);
        }
        let is_idr = matches!(frame.payload, FramePayload::VideoFrame(ref vf) if vf.is_idr);
        if is_idr {
            if let Some(last) = self.last_emitted_vseq {
                if vseq_distance(last, vseq) <= 0 {
                    return VideoGuardDecision::DropSilent;
                }
            }
            self.awaiting_idr = false;
            self.idr_retry_at = None;
            self.idr_retry_count = 0;
            self.video_config_grace_until = None;
            self.last_emitted_vseq = Some(vseq);
            self.expected_vseq = Some(vseq_next(vseq));
            self.reorder_buf
                .retain(|(k, _, _)| vseq_distance(vseq, *k) > 0);
            let mut out = vec![frame];
            self.drain_consecutive(&mut out);
            self.refresh_gap_since();
            return VideoGuardDecision::Emit(out);
        }

        // Non-IDR (P-frame).
        if self.awaiting_idr {
            let seq_id = frame.header.seq_id;
            let hold = self.reorder_hold;
            self.reorder_buf
                .retain(|(_, _, ts)| now.saturating_duration_since(*ts) < hold);
            if let Some(pos) = self.reorder_buf.iter().position(|(k, _, _)| *k == vseq) {
                self.reorder_buf[pos] = (vseq, frame, now);
            } else {
                if self.reorder_buf.len() >= VIDEO_REORDER_WINDOW as usize {
                    if let Some(oldest_pos) = self
                        .reorder_buf
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, (_, _, ts))| *ts)
                        .map(|(i, _)| i)
                    {
                        self.reorder_buf.swap_remove(oldest_pos);
                    }
                }
                self.reorder_buf.push((vseq, frame, now));
            }
            if self
                .video_config_grace_until
                .is_some_and(|until| now < until)
            {
                return VideoGuardDecision::Buffered;
            }
            return VideoGuardDecision::NeedIdr { seq_id };
        }

        let Some(exp) = self.expected_vseq else {
            return VideoGuardDecision::NeedIdr {
                seq_id: frame.header.seq_id,
            };
        };
        let dist = vseq_distance(exp, vseq);
        if dist == 0 {
            self.last_emitted_vseq = Some(exp);
            self.expected_vseq = Some(vseq_next(exp));
            let mut out = vec![frame];
            self.drain_consecutive(&mut out);
            self.refresh_gap_since();
            VideoGuardDecision::Emit(out)
        } else if dist < 0 {
            VideoGuardDecision::DropSilent
        } else if dist <= VIDEO_REORDER_WINDOW {
            if !self.reorder_buf.iter().any(|(k, _, _)| *k == vseq) {
                self.reorder_buf.push((vseq, frame, now));
            }
            self.gap_since.get_or_insert(now);
            VideoGuardDecision::Buffered
        } else {
            let last_seq_id = frame.header.seq_id;
            self.reorder_buf.clear();
            self.gap_since = None;
            self.awaiting_idr = true;
            self.expected_vseq = Some(vseq_next(vseq));
            self.arm_idr_retry(now);
            VideoGuardDecision::Discontinuity { last_seq_id }
        }
    }

    fn poll_timeout_action(&mut self, now: Instant) -> Option<VideoTimeoutAction> {
        if self.awaiting_idr {
            let due = self.idr_retry_at?;
            if now < due {
                return None;
            }
            self.idr_retry_count = self.idr_retry_count.saturating_add(1);
            if self.idr_retry_count >= VIDEO_MAX_AWAITING_IDR_RETRIES {
                self.idr_retry_at = None;
            } else {
                let shift = (self.idr_retry_count - 1).min(4);
                let next_delay = self
                    .idr_retry_initial
                    .saturating_mul(1u32 << shift)
                    .min(self.idr_retry_max);
                self.idr_retry_at = Some(now + next_delay);
            }
            return Some(VideoTimeoutAction::RetryIdr);
        }
        let started = self.gap_since?;
        if now.saturating_duration_since(started) < self.reorder_hold {
            return None;
        }
        let exp = self.expected_vseq?;
        let mut best_vseq = exp;
        let mut best_dist = -1i32;
        let mut last_seq_id = 0u32;
        for (vs, f, _) in &self.reorder_buf {
            let d = vseq_distance(exp, *vs);
            if d > best_dist {
                best_dist = d;
                best_vseq = *vs;
                last_seq_id = f.header.seq_id;
            }
        }
        self.reorder_buf.clear();
        self.gap_since = None;
        self.awaiting_idr = true;
        self.expected_vseq = Some(vseq_next(best_vseq));
        self.arm_idr_retry(now);
        Some(VideoTimeoutAction::Discontinuity { last_seq_id })
    }
}

#[cfg(test)]
mod video_continuity_tests {
    use super::*;
    use core_proto::VideoFrame;

    fn make_vf(seq_id: u32, vseq: u16, is_idr: bool) -> Frame {
        let mut f = Frame::new(
            seq_id,
            seq_id as u64 * 16_000,
            FramePayload::VideoFrame(VideoFrame {
                is_idr,
                data: vec![0, 0, 0, 1, if is_idr { 0x65 } else { 0x41 }, vseq as u8],
            }),
        )
        .unwrap();
        f.header.reserved = vseq;
        f
    }

    fn emitted_vseqs(dec: VideoGuardDecision) -> Vec<u16> {
        match dec {
            VideoGuardDecision::Emit(frames) => frames.into_iter().map(|f| f.header.reserved).collect(),
            other => panic!("expected Emit, got {other:?}"),
        }
    }

    #[test]
    fn reorders_within_window_and_drops_stale_frames() {
        let t0 = Instant::now();
        let mut g = VideoContinuityGuard::new_at(t0);

        // Pre-IDR P-frame requests IDR instead of entering decoder.
        assert!(matches!(
            g.on_video_frame(make_vf(1, 2, false), t0),
            VideoGuardDecision::NeedIdr { seq_id: 1 }
        ));
        // IDR(1) arrives and drains buffered P(2)!
        assert_eq!(emitted_vseqs(g.on_video_frame(make_vf(2, 1, true), t0)), vec![1, 2]);
        // P(4) arrives before P(3) -> buffered.
        assert!(matches!(
            g.on_video_frame(make_vf(4, 4, false), t0 + Duration::from_millis(5)),
            VideoGuardDecision::Buffered
        ));
        // P(5) arrives -> buffered.
        assert!(matches!(
            g.on_video_frame(make_vf(5, 5, false), t0 + Duration::from_millis(8)),
            VideoGuardDecision::Buffered
        ));
        // P(3) arrives within 45ms -> emits [3, 4, 5] seamlessly!
        assert_eq!(
            emitted_vseqs(g.on_video_frame(make_vf(3, 3, false), t0 + Duration::from_millis(12))),
            vec![3, 4, 5]
        );
        // Stale P(4) and stale IDR(2) dropped silently.
        assert!(matches!(
            g.on_video_frame(make_vf(6, 4, false), t0 + Duration::from_millis(15)),
            VideoGuardDecision::DropSilent
        ));
        assert!(matches!(
            g.on_video_frame(make_vf(7, 2, true), t0 + Duration::from_millis(16)),
            VideoGuardDecision::DropSilent
        ));
        // Legacy untagged frame (reserved=0) passes straight through.
        assert_eq!(
            emitted_vseqs(g.on_video_frame(make_vf(8, 0, false), t0 + Duration::from_millis(17))),
            vec![0]
        );
    }

    #[test]
    fn confirms_loss_on_timeout_or_large_gap_and_handles_wraparound() {
        let t0 = Instant::now();
        let mut g = VideoContinuityGuard::new_at(t0);
        assert_eq!(emitted_vseqs(g.on_video_frame(make_vf(1, 65534, true), t0)), vec![65534]);
        // P(65535) lost, P(1) arrives (wrapped!).
        assert!(matches!(
            g.on_video_frame(make_vf(2, 1, false), t0 + Duration::from_millis(2)),
            VideoGuardDecision::Buffered
        ));
        assert!(g.poll_timeout_action(t0 + Duration::from_millis(20)).is_none());
        // After 45ms hold timeout -> confirms discontinuity with last_seq_id=2.
        assert_eq!(
            g.poll_timeout_action(t0 + Duration::from_millis(50)),
            Some(VideoTimeoutAction::Discontinuity { last_seq_id: 2 })
        );
        // Subsequent P(2) cannot pass until fresh IDR!
        assert!(matches!(
            g.on_video_frame(make_vf(3, 2, false), t0 + Duration::from_millis(55)),
            VideoGuardDecision::NeedIdr { seq_id: 3 }
        ));
        // VideoConfig preserves fresh buffered post-IDR P(4) and grants reorder grace while awaiting IDR(3).
        g.on_video_config(t0 + Duration::from_millis(60));
        assert!(matches!(
            g.on_video_frame(make_vf(5, 4, false), t0 + Duration::from_millis(61)),
            VideoGuardDecision::Buffered
        ));
        assert_eq!(
            emitted_vseqs(g.on_video_frame(make_vf(4, 3, true), t0 + Duration::from_millis(62))),
            vec![3, 4]
        );
        // Jump > 6 frames immediately emits Discontinuity.
        assert!(matches!(
            g.on_video_frame(make_vf(20, 20, false), t0 + Duration::from_millis(70)),
            VideoGuardDecision::Discontinuity { last_seq_id: 20 }
        ));
        // Transport switch resets state completely so a new smaller vseq IDR is accepted.
        g.on_transport_switch(t0 + Duration::from_millis(80));
        assert_eq!(
            emitted_vseqs(g.on_video_frame(make_vf(1, 1, true), t0 + Duration::from_millis(80))),
            vec![1]
        );
    }

    #[test]
    fn accepts_post_video_config_idr_after_overtaking_p_frames_and_retries_static_desktop() {
        let t0 = Instant::now();
        let mut g = VideoContinuityGuard::new_at(t0);
        // Establish baseline emission at vseq=10.
        assert_eq!(emitted_vseqs(g.on_video_frame(make_vf(10, 10, true), t0)), vec![10]);

        // VideoConfig arrives; reliable IDR(11) is delayed while unreliable P(12..20) overtake it
        // and cause a Discontinuity pushing expected_vseq beyond 11.
        g.on_video_config(t0 + Duration::from_millis(10));
        assert!(matches!(
            g.on_video_frame(make_vf(12, 12, false), t0 + Duration::from_millis(15)),
            VideoGuardDecision::Buffered
        ));
        // After grace window expires (56ms >= 10+45ms), while P(12) is still fresh (41ms < 45ms),
        // P(13) requests IDR.
        assert!(matches!(
            g.on_video_frame(make_vf(13, 13, false), t0 + Duration::from_millis(56)),
            VideoGuardDecision::NeedIdr { seq_id: 13 }
        ));
        // Even if a prior Discontinuity bumped expected_vseq to 21, IDR(11) > last_emitted_vseq(10)
        // must still be accepted instead of DropSilent, and drains fresh [12, 13]!
        g.expected_vseq = Some(21);
        assert_eq!(
            emitted_vseqs(g.on_video_frame(make_vf(11, 11, true), t0 + Duration::from_millis(58))),
            vec![11, 12, 13]
        );

        // Static desktop retry: on VideoConfig with 0 subsequent P-frames, bounded RetryIdr fires.
        let t1 = t0 + Duration::from_millis(100);
        g.on_video_config(t1);
        let mut retries = 0u32;
        while let Some(deadline) = g.next_timeout_deadline() {
            assert_eq!(g.poll_timeout_action(deadline), Some(VideoTimeoutAction::RetryIdr));
            retries += 1;
            assert!(retries <= VIDEO_MAX_AWAITING_IDR_RETRIES);
        }
        assert_eq!(retries, VIDEO_MAX_AWAITING_IDR_RETRIES);
        assert!(g.next_timeout_deadline().is_none());
    }

    #[test]
    fn high_rtt_scales_idr_cooldown_retry_and_reorder_hold() {
        let t0 = Instant::now();
        let mut g = VideoContinuityGuard::new_at(t0);
        g.set_rtt_ms(750.0);
        assert!(effective_idr_cooldown(750.0) >= Duration::from_millis(1125));
        assert!(g.idr_retry_initial >= Duration::from_millis(1350));
        assert_eq!(g.reorder_hold, Duration::from_millis(120));
        assert!(g.idr_retry_max >= Duration::from_millis(2700));
        g.on_video_config(t0);
        assert!(g.next_timeout_deadline().unwrap() >= t0 + Duration::from_millis(1350));
    }
}
