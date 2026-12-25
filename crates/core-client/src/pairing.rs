use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rand::Rng;

use core_proto::{
    encode_cleartext, Channel, ClientPairingHandshake, Frame, FramePayload, IdentityKeypair,
    PairRequest, PairResponse, PairingBundle, PairingSession, RelayEndpointConfig, RelayStatus,
    Role, TrustStore, VPS_KEY_AUTO_PAIR_CODE,
};
use core_transport::{Transport, TransportConnectConfig, TransportConnector};

use crate::config::{validate_endpoint_config, ClientCredential, CredentialStore, SessionConfig};
use crate::error::ClientError;
use crate::session::{decode_pre_auth_control, extract_wire_record};

pub fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn current_unix_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Host-side manager for generating single-use, 5-minute TTL, 5-attempt-limited pairing sessions
/// and processing incoming `PairRequest` frames into `TrustStore`.
pub struct HostPairingManager {
    room_id: String,
    host_identity: IdentityKeypair,
    active_session: Option<PairingSession>,
}

impl HostPairingManager {
    pub fn new(room_id: impl Into<String>, host_identity: IdentityKeypair) -> Self {
        Self {
            room_id: room_id.into(),
            host_identity,
            active_session: None,
        }
    }

    pub fn room_id(&self) -> &str {
        &self.room_id
    }

    pub fn host_identity(&self) -> &IdentityKeypair {
        &self.host_identity
    }

    /// Creates a new random 8-char pairing session and returns `(rp-pair://v1/... URI, PairingBundle)`.
    pub fn create_pairing_session(
        &mut self,
        relay_config: RelayEndpointConfig,
        now_ms: u64,
    ) -> Result<(String, PairingBundle), ClientError> {
        let session = PairingSession::new_random(self.room_id.clone(), now_ms)?;
        let bundle = PairingBundle {
            room_id: self.room_id.clone(),
            pairing_code: session.pairing_code.clone(),
            host_id_pub: self.host_identity.public_bytes(),
            relay_config,
        };
        let uri = bundle.to_uri()?;
        self.active_session = Some(session);
        Ok((uri, bundle))
    }

    /// Creates a pairing session with an explicit `[A-Z0-9]{6,8}` pairing code.
    pub fn create_pairing_session_with_code(
        &mut self,
        code: String,
        relay_config: RelayEndpointConfig,
        now_ms: u64,
    ) -> Result<(String, PairingBundle), ClientError> {
        let session = PairingSession::new(self.room_id.clone(), code, now_ms)?;
        let bundle = PairingBundle {
            room_id: self.room_id.clone(),
            pairing_code: session.pairing_code.clone(),
            host_id_pub: self.host_identity.public_bytes(),
            relay_config,
        };
        let uri = bundle.to_uri()?;
        self.active_session = Some(session);
        Ok((uri, bundle))
    }

    /// Validates an incoming `PairRequest` against the active `PairingSession` and updates `trust_store`.
    pub fn handle_pair_request(
        &mut self,
        req: &PairRequest,
        now_ms: u64,
        paired_at_sec: u64,
        trust_store: &mut TrustStore,
    ) -> PairResponse {
        let Some(session) = self.active_session.as_mut() else {
            return PairResponse {
                accepted: false,
                host_id_pub: self.host_identity.public_bytes(),
                e_h_pub: [0u8; 32],
                nonce_h: [0u8; 32],
                proof_h: [0u8; 32],
                sig_h: [0u8; 64],
                reject_reason: Some("no active pairing session on host".into()),
            };
        };
        session.handle_request(&self.host_identity, req, now_ms, paired_at_sec, trust_store)
    }

    pub fn active_session(&self) -> Option<&PairingSession> {
        self.active_session.as_ref()
    }
}

/// Runs the first-time pairing handshake (`PAIR_REQUEST` -> `PAIR_RESPONSE`) over a Control-ready
/// [`Transport`] and persists the resulting [`ClientCredential`] into `store`.
pub async fn pair_over_transport(
    transport: &dyn Transport,
    identity: &IdentityKeypair,
    bundle: &PairingBundle,
    device_name: &str,
    store: &dyn CredentialStore,
    timeout: Duration,
) -> Result<ClientCredential, ClientError> {
    if transport.initial_control_status() == RelayStatus::RegisteredWaiting {
        wait_for_peer_paired(transport, timeout).await?;
    }

    let (hs, req) = if bundle.pairing_code == VPS_KEY_AUTO_PAIR_CODE {
        ClientPairingHandshake::start_vps_enroll(
            identity,
            bundle.room_id.clone(),
            device_name.to_owned(),
            &bundle.relay_config.relay_token,
            Some(bundle.host_id_pub),
        )
    } else {
        ClientPairingHandshake::start(
            identity,
            bundle.room_id.clone(),
            device_name.to_owned(),
            &bundle.pairing_code,
            Some(bundle.host_id_pub),
        )
    }
    .map_err(|e| ClientError::PairingFailed(e.to_string()))?;

    let frame = Frame::new(1, 0, FramePayload::PairRequest(req))?;
    let wire = encode_cleartext(&frame)?;
    tokio::time::timeout(timeout, transport.send(Channel::Control, &wire))
        .await
        .map_err(|_| ClientError::HandshakeTimeout)??;

    let resp_frame = tokio::time::timeout(timeout, async {
        loop {
            let msg = transport.recv(Channel::Control).await?;
            if let Some(bytes) = extract_wire_record(msg)? {
                return decode_pre_auth_control(&bytes);
            }
        }
    })
    .await
    .map_err(|_| ClientError::HandshakeTimeout)??;

    let FramePayload::PairResponse(resp) = resp_frame.payload else {
        return Err(ClientError::PairingFailed(format!(
            "expected PAIR_RESPONSE, got {:?}",
            resp_frame.header.frame_type
        )));
    };

    let host_id_pub = resp.host_id_pub;
    let trust_secret = hs
        .finish(&resp)
        .map_err(|e| ClientError::PairingFailed(e.to_string()))?;

    let cred = ClientCredential {
        room_id: bundle.room_id.clone(),
        host_id_pub,
        trust_secret,
        relay_config: bundle.relay_config.clone(),
        paired_at_sec: current_unix_sec(),
    };
    store.save_identity(identity)?;
    store.save_credential(&cred)?;
    Ok(cred)
}

const MAX_PAIR_ATTEMPTS: usize = 3;
const PAIR_RETRY_BACKOFF: Duration = Duration::from_millis(250);
const MIN_PAIR_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);

fn is_transient_pairing_error(err: &ClientError) -> bool {
    matches!(
        err,
        ClientError::PeerDisconnected(_)
            | ClientError::HandshakeTimeout
            | ClientError::Transport(_)
            | ClientError::Closed
    )
}

/// Connects via `connector` using a [`PairingBundle`] and completes first-time pairing
/// (or VPS-Key auto-enrollment), persisting the [`ClientCredential`].
pub async fn pair_with_bundle(
    bundle: &PairingBundle,
    identity: &IdentityKeypair,
    device_name: &str,
    connector: Arc<dyn TransportConnector>,
    store: &dyn CredentialStore,
    config: &SessionConfig,
) -> Result<ClientCredential, ClientError> {
    validate_endpoint_config(&bundle.relay_config, config.allow_empty_token_for_test)?;

    let pair_timeout = config.handshake_timeout.max(MIN_PAIR_HANDSHAKE_TIMEOUT);
    let mut last_err: Option<ClientError> = None;

    for attempt in 0..MAX_PAIR_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(PAIR_RETRY_BACKOFF).await;
        }
        let conn_id: u64 = rand::thread_rng().gen_range(1..=u64::MAX);
        let mut tcfg = TransportConnectConfig::new(
            Role::Client,
            bundle.room_id.clone(),
            conn_id,
            bundle.relay_config.clone(),
        );
        tcfg.mode = if bundle.relay_config.is_noise_udp() {
            if config.transport_mode == core_transport::TransportMode::NoiseUdp {
                core_transport::TransportMode::NoiseUdp
            } else {
                core_transport::TransportMode::Auto
            }
        } else {
            config.transport_mode
        };

        let transport = match connector.connect_control(tcfg).await {
            Ok(t) => t,
            Err(e) => {
                let err = ClientError::from(e);
                if is_transient_pairing_error(&err) && attempt + 1 < MAX_PAIR_ATTEMPTS {
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
        };

        let res = pair_over_transport(
            transport.as_ref(),
            identity,
            bundle,
            device_name,
            store,
            pair_timeout,
        )
        .await;
        let _ = transport.close().await;

        match res {
            Ok(cred) => return Ok(cred),
            Err(err) => {
                if is_transient_pairing_error(&err) && attempt + 1 < MAX_PAIR_ATTEMPTS {
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
        }
    }

    Err(last_err.unwrap_or(ClientError::HandshakeTimeout))
}

/// Connects via `connector` using a decoded `rp-pair://v1/...` [`PairingBundle`] URI
/// and completes first-time pairing, persisting the [`ClientCredential`].
pub async fn pair_from_bundle_uri(
    bundle_uri: &str,
    identity: &IdentityKeypair,
    device_name: &str,
    connector: Arc<dyn TransportConnector>,
    store: &dyn CredentialStore,
    config: &SessionConfig,
) -> Result<ClientCredential, ClientError> {
    let bundle = PairingBundle::from_uri(bundle_uri)?;
    pair_with_bundle(&bundle, identity, device_name, connector, store, config).await
}

pub(crate) async fn wait_for_peer_paired(
    transport: &dyn Transport,
    timeout: Duration,
) -> Result<(), ClientError> {
    tokio::time::timeout(timeout, async {
        loop {
            match transport.recv(Channel::Control).await? {
                core_transport::TransportMessage::RelayNotice(reply) => match reply.status {
                    RelayStatus::PeerPaired => {
                        if let Some(cid) = reply.peer_conn_id() {
                            transport.set_media_conn_id(cid);
                        }
                        return Ok(());
                    }
                    RelayStatus::RegisteredWaiting => continue,
                    RelayStatus::AuthRejected => {
                        return Err(ClientError::RelayAuthRejected(reply.reason));
                    }
                    RelayStatus::PeerDisconnected => {
                        return Err(ClientError::PeerDisconnected(reply.reason));
                    }
                    RelayStatus::ReplacedByNewSession => {
                        return Err(ClientError::ReplacedByNewSession);
                    }
                    RelayStatus::MediaBound => continue,
                },
                core_transport::TransportMessage::WireRecord(_) => {
                    return Err(ClientError::Transport(
                        "received wire record before PeerPaired".into(),
                    ));
                }
            }
        }
    })
    .await
    .map_err(|_| ClientError::HandshakeTimeout)?
}
