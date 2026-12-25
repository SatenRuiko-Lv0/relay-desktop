mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::time::Instant;

use core_client::{
    pair_from_bundle_uri, validate_endpoint_config, AeadSession, ClientCredential, ClientError,
    ClientSession, CredentialStore, FileCredentialStore, FileTrustStoreRepo, HeartbeatTracker,
    HostPairingManager, HostSessionManager, InMemoryCredentialStore, InMemoryTrustStoreRepo,
    InputEvent, RelayHostAcceptor, SessionConfig, SessionEvent, SessionState, TrustStoreRepository,
};
use core_proto::{
    decode_cleartext_for, encode_cleartext, encrypt_record, AudioCodec, AudioConfig, AudioFrame,
    AuthRejectCode, Channel, ClientAuthHandshake, ClientCapabilities, ClientPairingHandshake,
    ClipboardSync, CursorImage, CursorState, Direction, DisplayConfig, EnvelopeKind, Frame,
    FramePayload, HostAuthHandshake, IdrReason, IdentityKeypair, KeyEvent, LanProbe, MediaAck,
    MouseButton, MouseButtonEvent, MouseMoveAbs, MouseMoveRel, MouseWheel, NonceCounter,
    PairRequest, PingPong, QualityConfig, RelayEndpointConfig, TouchEvent, TouchPhase, TouchPoint,
    TrustStore, TrustedDevice, VideoCodec, VideoConfig, VideoFrame,
};
use core_transport::{TransportKind, TransportMode};

use common::{MockSwitchboard, StandbyRelayMock};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(name: &str) -> Self {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp")
            .join(format!("{name}-{}-{}", std::process::id(), rand::random::<u32>()));
        std::fs::create_dir_all(&base).unwrap();
        Self { path: base }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn make_endpoint_with_cert(token: &str) -> (RelayEndpointConfig, [u8; 32]) {
    let kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let params = CertificateParams::new(vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "10.0.2.2".to_string(),
    ])
    .unwrap();
    let cert = params.self_signed(&kp).unwrap();
    let sha: [u8; 32] = Sha256::digest(cert.der().as_ref()).into();
    let cfg = RelayEndpointConfig {
        wss_url: "wss://127.0.0.1:8443/v1/connect".into(),
        quic_addr: Some("127.0.0.1:8443".into()),
        relay_token: token.into(),
        tls_sha256: Some(sha),
        allow_insecure_local: false,
        noise_pub: None,
    };
    (cfg, sha)
}

fn fast_session_config() -> SessionConfig {
    let mut cfg = SessionConfig {
        heartbeat_interval: Duration::from_millis(250),
        heartbeat_timeout: Duration::from_millis(2_000),
        handshake_timeout: Duration::from_secs(2),
        peer_wait_timeout: Duration::from_secs(2),
        ..Default::default()
    };
    cfg.reconnect.initial_delay = Duration::from_millis(80);
    cfg.reconnect.max_delay = Duration::from_millis(250);
    cfg.reconnect.jitter_ratio = 0.0;
    cfg
}

async fn wait_for_event<F>(
    rx: &mut mpsc::Receiver<SessionEvent>,
    timeout: Duration,
    mut pred: F,
) -> SessionEvent
where
    F: FnMut(&SessionEvent) -> bool,
{
    tokio::time::timeout(timeout, async {
        while let Some(ev) = rx.recv().await {
            if pred(&ev) {
                return ev;
            }
        }
        panic!("event channel closed before matching event arrived");
    })
    .await
    .expect("timed out waiting for SessionEvent")
}

fn seed_paired_trust(
    host_id: &IdentityKeypair,
    client_id: &IdentityKeypair,
    room_id: &str,
    endpoint: RelayEndpointConfig,
) -> (TrustStore, ClientCredential) {
    let mut store = TrustStore::new();
    let mut mgr = HostPairingManager::new(room_id, host_id.clone());
    let (_uri, bundle) = mgr
        .create_pairing_session_with_code("PAIR1234".into(), endpoint.clone(), 1_000)
        .unwrap();
    let (hs, req) = ClientPairingHandshake::start(
        client_id,
        room_id.into(),
        "Pixel9Pro".into(),
        &bundle.pairing_code,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let resp = mgr.handle_pair_request(&req, 1_100, 100, &mut store);
    assert!(resp.accepted);
    let trust_secret = hs.finish(&resp).unwrap();
    let cred = ClientCredential {
        room_id: room_id.into(),
        host_id_pub: host_id.public_bytes(),
        trust_secret,
        relay_config: endpoint,
        paired_at_sec: 100,
    };
    (store, cred)
}

#[tokio::test]
async fn e2ee_2rtt_handshake_and_distinct_session_keys_on_reconnect() {
    let (endpoint, _) = make_endpoint_with_cert("relay-tok-1");
    validate_endpoint_config(&endpoint, false).unwrap();

    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-e2ee", endpoint);

    let sb = MockSwitchboard::new();
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));
    let mut host_cfg = fast_session_config();
    host_cfg.capabilities = ClientCapabilities {
        supported_codecs: vec![VideoCodec::H264, VideoCodec::Hevc],
        screen_width: 2560,
        screen_height: 1440,
        refresh_hz: 120,
        dpi: 420,
    };
    let (host_handle, mut host_events, _host_task) = HostSessionManager::start(
        "room-e2ee",
        host_id.clone(),
        trust_repo,
        sb.host_acceptor(),
        host_cfg.clone(),
    )
    .unwrap();

    let mut client_cfg = fast_session_config();
    client_cfg.capabilities = ClientCapabilities {
        supported_codecs: vec![VideoCodec::H264, VideoCodec::Av1],
        screen_width: 2856,
        screen_height: 1280,
        refresh_hz: 120,
        dpi: 480,
    };
    let (client_handle, mut client_events, _client_task) = ClientSession::connect(
        cred.clone(),
        client_id.clone(),
        sb.client_connector("relay-tok-1"),
        client_cfg.clone(),
    )
    .unwrap();

    // Verify Host observes PeerAuthenticated with ClientCapabilities and Initial IDR request.
    match wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await
    {
        SessionEvent::PeerAuthenticated {
            device_id,
            capabilities,
            ..
        } => {
            assert_eq!(device_id, client_id.device_id());
            assert_eq!(capabilities, client_cfg.capabilities);
        }
        _ => unreachable!(),
    }

    match wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::IdrRequested { .. })
    })
    .await
    {
        SessionEvent::IdrRequested { reason } => assert_eq!(reason, IdrReason::Initial),
        _ => unreachable!(),
    }

    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    // Send identical input payload in session 1 and record encrypted Mode B wire bytes.
    sb.clear_observed();
    client_handle
        .send_mouse_move_rel(MouseMoveRel { dx: 42, dy: -17 })
        .await
        .unwrap();
    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Input(InputEvent::MouseMoveRel(_)))
    })
    .await;

    let session1_ctrl_ciphertexts: Vec<Vec<u8>> = sb
        .observed_records()
        .into_iter()
        .filter(|r| {
            r.from_role == core_proto::Role::Client
                && r.channel == Channel::Control
                && r.bytes.first() == Some(&(EnvelopeKind::Aead as u8))
        })
        .map(|r| r.bytes)
        .collect();
    assert!(!session1_ctrl_ciphertexts.is_empty());

    // Sever link briefly -> client reconnects with brand-new ephemeral X25519 keys + Recovery IDR.
    sb.clear_observed();
    sb.set_link_severed(true);
    tokio::time::sleep(Duration::from_millis(150)).await;
    sb.set_link_severed(false);

    match wait_for_event(&mut host_events, Duration::from_secs(3), |e| {
        matches!(
            e,
            SessionEvent::IdrRequested {
                reason: IdrReason::Recovery
            }
        )
    })
    .await
    {
        SessionEvent::IdrRequested { reason } => assert_eq!(reason, IdrReason::Recovery),
        _ => unreachable!(),
    }

    wait_for_event(&mut client_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    sb.clear_observed();
    client_handle
        .send_mouse_move_rel(MouseMoveRel { dx: 42, dy: -17 })
        .await
        .unwrap();
    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Input(InputEvent::MouseMoveRel(_)))
    })
    .await;

    let session2_ctrl_ciphertexts: Vec<Vec<u8>> = sb
        .observed_records()
        .into_iter()
        .filter(|r| {
            r.from_role == core_proto::Role::Client
                && r.channel == Channel::Control
                && r.bytes.first() == Some(&(EnvelopeKind::Aead as u8))
        })
        .map(|r| r.bytes)
        .collect();
    assert!(!session2_ctrl_ciphertexts.is_empty());
    assert_ne!(
        session1_ctrl_ciphertexts.last().unwrap(),
        session2_ctrl_ciphertexts.last().unwrap(),
        "reconnected session MUST derive distinct dynamic SessionKeys producing distinct ciphertext"
    );

    // Also verify two direct handshake runs produce mathematically distinct SessionKeys.
    let ts_store = TrustStore::new();
    let mut ts_store = ts_store;
    ts_store.upsert(TrustedDevice {
        device_id: client_id.device_id(),
        client_id_pub: client_id.public_bytes(),
        trust_secret: cred.trust_secret,
        device_name: "dev".into(),
        paired_at: 1,
        revoked: false,
    });
    let mut derived_keys = Vec::new();
    for _ in 0..2 {
        let (chs, hello) = ClientAuthHandshake::start(
            &client_id,
            "room-e2ee".into(),
            client_cfg.capabilities.clone(),
            Some(host_id.public_bytes()),
        )
        .unwrap();
        let (hhs, chal) =
            HostAuthHandshake::process_hello(&host_id, "room-e2ee", &ts_store, &hello).unwrap();
        let (confirm, ckeys) = chs.process_challenge(&chal, &cred.trust_secret).unwrap();
        let hkeys = hhs.process_confirm(&confirm).unwrap();
        assert_eq!(ckeys, hkeys);
        derived_keys.push(ckeys);
    }
    assert_ne!(derived_keys[0], derived_keys[1]);

    client_handle.disconnect().await.unwrap();
    host_handle.shutdown().await;
    sb.close_acceptor();
}


#[tokio::test]
async fn first_time_pairing_and_credential_persistence() {
    let (endpoint, _) = make_endpoint_with_cert("pair-relay-tok");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();

    let tmp = TempDirGuard::new("m2-persist");
    let trust_path = tmp.path.join("trust.bin");
    let cred_path = tmp.path.join("creds.bin");

    let trust_repo = Arc::new(FileTrustStoreRepo::new(&trust_path));
    let cred_store = Arc::new(FileCredentialStore::new(&cred_path));
    cred_store.save_identity(&client_id).unwrap();
    assert_eq!(
        cred_store.load_identity().unwrap().unwrap().public_bytes(),
        client_id.public_bytes()
    );

    let sb = MockSwitchboard::new();
    let (host_handle, mut host_events, _host_task) = HostSessionManager::start(
        "room-pair",
        host_id.clone(),
        Arc::clone(&trust_repo) as Arc<dyn TrustStoreRepository>,
        sb.host_acceptor(),
        fast_session_config(),
    )
    .unwrap();

    // 1. Pair via rp-pair://v1/... URI.
    let (pair_uri, _bundle) = host_handle.create_pairing_session(endpoint.clone()).unwrap();
    assert!(pair_uri.starts_with("rp-pair://v1/"));

    let cred = pair_from_bundle_uri(
        &pair_uri,
        &client_id,
        "Android-Pixel9",
        sb.client_connector("pair-relay-tok"),
        cred_store.as_ref(),
        &fast_session_config(),
    )
    .await
    .unwrap();
    assert_eq!(cred.room_id, "room-pair");
    assert_eq!(cred.host_id_pub, host_id.public_bytes());

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::DevicePaired(_))
    })
    .await;

    // Verify atomic file persistence across fresh store instances.
    let reloaded_cred_store = FileCredentialStore::new(&cred_path);
    assert_eq!(
        reloaded_cred_store.load_credential("room-pair").unwrap(),
        Some(cred.clone())
    );
    assert_eq!(reloaded_cred_store.list_credentials().unwrap().len(), 1);

    let reloaded_trust = FileTrustStoreRepo::new(&trust_path)
        .load_trust_store()
        .unwrap();
    let dev = reloaded_trust.get(&client_id.device_id()).unwrap();
    assert_eq!(dev.trust_secret, cred.trust_secret);
    assert!(!dev.revoked);

    // Also verify InMemoryCredentialStore CRUD.
    let mem_creds = InMemoryCredentialStore::new();
    let loaded_id = mem_creds.load_or_create_identity().unwrap();
    assert_eq!(
        mem_creds.load_or_create_identity().unwrap().public_bytes(),
        loaded_id.public_bytes()
    );
    mem_creds.save_credential(&cred).unwrap();
    assert!(mem_creds.remove_credential("room-pair").unwrap());
    assert!(mem_creds.load_credential("room-pair").unwrap().is_none());

    // 2. Single-use enforcement: reusing the already-consumed bundle URI fails.
    let err_reuse = pair_from_bundle_uri(
        &pair_uri,
        &IdentityKeypair::generate(),
        "ReuseAttacker",
        sb.client_connector("pair-relay-tok"),
        &mem_creds,
        &fast_session_config(),
    )
    .await;
    assert!(err_reuse.is_err());

    // 3. Wrong code rejection, 5-attempt lockout, and 5-minute TTL expiry.
    let mut mgr = HostPairingManager::new("room-unit", host_id.clone());
    let (_u, b2) = mgr
        .create_pairing_session_with_code("ABC12345".into(), endpoint.clone(), 10_000)
        .unwrap();
    let mut unit_store = TrustStore::new();
    for attempt in 0..5 {
        let (_hs, bad_req) = ClientPairingHandshake::start(
            &client_id,
            "room-unit".into(),
            "Attacker".into(),
            "WRNG9999",
            Some(host_id.public_bytes()),
        )
        .unwrap();
        let resp = mgr.handle_pair_request(&bad_req, 10_100 + attempt, 10, &mut unit_store);
        assert!(!resp.accepted);
    }
    // Even the RIGHT code is rejected once locked after 5 failed attempts!
    let (_hs, right_req) = ClientPairingHandshake::start(
        &client_id,
        "room-unit".into(),
        "Legit".into(),
        &b2.pairing_code,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let locked_resp = mgr.handle_pair_request(&right_req, 10_200, 10, &mut unit_store);
    assert!(!locked_resp.accepted);

    // TTL expiry after 300_000ms.
    let (_u3, b3) = mgr
        .create_pairing_session_with_code("TTL99999".into(), endpoint, 100_000)
        .unwrap();
    let (_hs, exp_req) = ClientPairingHandshake::start(
        &client_id,
        "room-unit".into(),
        "Late".into(),
        &b3.pairing_code,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let exp_resp = mgr.handle_pair_request(&exp_req, 400_001, 400, &mut unit_store);
    assert!(!exp_resp.accepted);
    assert!(unit_store.list().is_empty());

    host_handle.shutdown().await;
    sb.close_acceptor();
}

#[tokio::test]
async fn unpaired_wrong_sig_and_revoked_client_rejection_and_active_kick() {
    let (endpoint, _) = make_endpoint_with_cert("tok");
    let host_id = IdentityKeypair::generate();
    let trusted_id = IdentityKeypair::generate();
    let stranger_id = IdentityKeypair::generate();

    let (store, cred) = seed_paired_trust(&host_id, &trusted_id, "room-rev", endpoint.clone());
    let valid_cred = cred.clone();
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));
    let sb = MockSwitchboard::new();

    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-rev",
        host_id.clone(),
        trust_repo,
        sb.host_acceptor(),
        fast_session_config(),
    )
    .unwrap();

    // 1. Unpaired stranger rejected with UnknownDevice and does NOT retry.
    let stranger_cred = ClientCredential {
        room_id: "room-rev".into(),
        host_id_pub: host_id.public_bytes(),
        trust_secret: [0x11; 32],
        relay_config: endpoint.clone(),
        paired_at_sec: 1,
    };
    let (_sh, mut s_events, s_task) = ClientSession::connect(
        stranger_cred,
        stranger_id.clone(),
        sb.client_connector("tok"),
        fast_session_config(),
    )
    .unwrap();
    match wait_for_event(&mut s_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::AuthRejected { .. })
    })
    .await
    {
        SessionEvent::AuthRejected { code, .. } => assert_eq!(code, AuthRejectCode::UnknownDevice),
        _ => unreachable!(),
    }
    tokio::time::timeout(Duration::from_secs(2), s_task)
        .await
        .unwrap()
        .unwrap();

    // 2. Wrong identity key claiming trusted device's trust_secret -> rejected (UnknownDevice/InvalidSig) & halts.
    let wrong_id_cred = ClientCredential {
        room_id: "room-rev".into(),
        host_id_pub: host_id.public_bytes(),
        trust_secret: [0x22; 32],
        relay_config: endpoint.clone(),
        paired_at_sec: 1,
    };
    let (_wh, mut w_events, w_task) = ClientSession::connect(
        wrong_id_cred,
        IdentityKeypair::generate(),
        sb.client_connector("tok"),
        fast_session_config(),
    )
    .unwrap();
    wait_for_event(&mut w_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::AuthRejected { .. })
    })
    .await;
    tokio::time::timeout(Duration::from_secs(2), w_task)
        .await
        .unwrap()
        .unwrap();

    // Also test HostAuthHandshake::process_hello directly with corrupted Ed25519 signature.
    let (_chs, mut bad_sig_hello) = ClientAuthHandshake::start(
        &trusted_id,
        "room-rev".into(),
        SessionConfig::default().capabilities,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    bad_sig_hello.sig_c[0] ^= 0xFF;
    let store_snap = {
        let mut s = TrustStore::new();
        s.upsert(TrustedDevice {
            device_id: trusted_id.device_id(),
            client_id_pub: trusted_id.public_bytes(),
            trust_secret: valid_cred.trust_secret,
            device_name: "Trusted".into(),
            paired_at: 1,
            revoked: false,
        });
        s
    };
    let rej = HostAuthHandshake::process_hello(&host_id, "room-rev", &store_snap, &bad_sig_hello)
        .err()
        .unwrap();
    assert_eq!(rej.code, AuthRejectCode::InvalidSignature);

    // 3. Connect legitimate trusted client, then call revoke_device() -> immediate active kick!
    let (_ch, mut c_events, c_task) = ClientSession::connect(
        valid_cred.clone(),
        trusted_id.clone(),
        sb.client_connector("tok"),
        fast_session_config(),
    )
    .unwrap();

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut c_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    let revoked = host_handle
        .revoke_device(&trusted_id.device_id())
        .await
        .unwrap();
    assert!(revoked);

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::DeviceRevoked { .. })
    })
    .await;
    match wait_for_event(&mut c_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::AuthRejected { .. })
    })
    .await
    {
        SessionEvent::AuthRejected { code, .. } => assert_eq!(code, AuthRejectCode::DeviceRevoked),
        _ => unreachable!(),
    }
    // Client MUST halt reconnect on DeviceRevoked.
    tokio::time::timeout(Duration::from_secs(2), c_task)
        .await
        .unwrap()
        .unwrap();

    // 4. Subsequent reconnect attempt by revoked device is immediately rejected with DeviceRevoked.
    let (_ch2, mut c_events2, c_task2) = ClientSession::connect(
        valid_cred,
        trusted_id,
        sb.client_connector("tok"),
        fast_session_config(),
    )
    .unwrap();
    match wait_for_event(&mut c_events2, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::AuthRejected { .. })
    })
    .await
    {
        SessionEvent::AuthRejected { code, .. } => assert_eq!(code, AuthRejectCode::DeviceRevoked),
        _ => unreachable!(),
    }
    tokio::time::timeout(Duration::from_secs(2), c_task2)
        .await
        .unwrap()
        .unwrap();

    host_handle.shutdown().await;
    sb.close_acceptor();
}

#[tokio::test]
async fn exclusive_session_replacement_only_after_auth_confirm() {
    let (endpoint, _) = make_endpoint_with_cert("tok");
    let host_id = IdentityKeypair::generate();
    let client_a_id = IdentityKeypair::generate();
    let client_b_id = IdentityKeypair::generate();

    // Pair both Client A and Client B in TrustStore.
    let mut store = TrustStore::new();
    let mut mgr = HostPairingManager::new("room-excl", host_id.clone());

    let (_u1, b1) = mgr
        .create_pairing_session_with_code("AAAA1111".into(), endpoint.clone(), 1_000)
        .unwrap();
    let (hs_a, req_a) = ClientPairingHandshake::start(
        &client_a_id,
        "room-excl".into(),
        "ClientA".into(),
        &b1.pairing_code,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let resp_a = mgr.handle_pair_request(&req_a, 1_100, 100, &mut store);
    let secret_a = hs_a.finish(&resp_a).unwrap();
    let cred_a = ClientCredential {
        room_id: "room-excl".into(),
        host_id_pub: host_id.public_bytes(),
        trust_secret: secret_a,
        relay_config: endpoint.clone(),
        paired_at_sec: 100,
    };

    let (_u2, b2) = mgr
        .create_pairing_session_with_code("BBBB2222".into(), endpoint.clone(), 2_000)
        .unwrap();
    let (hs_b, req_b) = ClientPairingHandshake::start(
        &client_b_id,
        "room-excl".into(),
        "ClientB".into(),
        &b2.pairing_code,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let resp_b = mgr.handle_pair_request(&req_b, 2_100, 100, &mut store);
    let secret_b = hs_b.finish(&resp_b).unwrap();
    let cred_b = ClientCredential {
        room_id: "room-excl".into(),
        host_id_pub: host_id.public_bytes(),
        trust_secret: secret_b,
        relay_config: endpoint,
        paired_at_sec: 100,
    };

    let sb = MockSwitchboard::new();
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));
    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-excl",
        host_id.clone(),
        trust_repo,
        sb.host_acceptor(),
        fast_session_config(),
    )
    .unwrap();

    // Connect Client A and verify active streaming works.
    let (handle_a, mut events_a, _ta) = ClientSession::connect(
        cred_a,
        client_a_id.clone(),
        sb.client_connector("tok"),
        fast_session_config(),
    )
    .unwrap();
    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut events_a, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    // 1. Unauthenticated attacker sends AuthHello -> rejected, Client A undisturbed!
    let (_att_h, mut att_ev, att_task) = ClientSession::connect(
        ClientCredential {
            room_id: "room-excl".into(),
            host_id_pub: host_id.public_bytes(),
            trust_secret: [0x99; 32],
            relay_config: cred_b.relay_config.clone(),
            paired_at_sec: 1,
        },
        IdentityKeypair::generate(),
        sb.client_connector("tok"),
        fast_session_config(),
    )
    .unwrap();
    wait_for_event(&mut att_ev, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::AuthRejected { .. })
    })
    .await;
    let _ = att_task.await;

    // 2. Client B starts AuthHello -> gets AuthChallenge, sends BAD AuthConfirm MAC -> rejected!
    // Client A MUST remain connected and undisturbed.
    use core_transport::TransportConnector;
    let raw_conn = sb
        .client_connector("tok")
        .connect_control(core_transport::TransportConnectConfig::new(
            core_proto::Role::Client,
            "room-excl",
            7777,
            cred_b.relay_config.clone(),
        ))
        .await
        .unwrap();
    let (_chs_b, hello_b) = ClientAuthHandshake::start(
        &client_b_id,
        "room-excl".into(),
        SessionConfig::default().capabilities,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let wire_hello = encode_cleartext(&Frame::new(1, 0, FramePayload::AuthHello(hello_b)).unwrap()).unwrap();
    raw_conn.send(Channel::Control, &wire_hello).await.unwrap();
    let chal_msg = raw_conn.recv(Channel::Control).await.unwrap();
    let core_transport::TransportMessage::WireRecord(chal_bytes) = chal_msg else {
        panic!("expected challenge");
    };
    let chal_frame = core_client::decode_pre_auth_control(&chal_bytes).unwrap();
    assert!(matches!(chal_frame.payload, FramePayload::AuthChallenge(_)));
    let bad_confirm = encode_cleartext(
        &Frame::new(
            2,
            0,
            FramePayload::AuthConfirm(core_proto::AuthConfirm { mac_c: [0xAB; 32] }),
        )
        .unwrap(),
    )
    .unwrap();
    raw_conn.send(Channel::Control, &bad_confirm).await.unwrap();
    let rej_msg = raw_conn.recv(Channel::Control).await.unwrap();
    let core_transport::TransportMessage::WireRecord(rej_bytes) = rej_msg else {
        panic!("expected reject");
    };
    let rej_frame = core_client::decode_pre_auth_control(&rej_bytes).unwrap();
    assert!(matches!(
        rej_frame.payload,
        FramePayload::AuthReject(ref r) if r.code == AuthRejectCode::InvalidMac
    ));
    let _ = raw_conn.close().await;

    // Confirm Client A can still exchange encrypted Control + Media frames without interruption.
    assert!(matches!(handle_a.state(), SessionState::Connected { .. }));
    handle_a
        .send_mouse_move_rel(MouseMoveRel { dx: 5, dy: 5 })
        .await
        .unwrap();
    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Input(InputEvent::MouseMoveRel(_)))
    })
    .await;

    // 3. Now Client B completes full valid AuthConfirm -> Host emits SessionReplaced and replaces Client A!
    let mut b_cfg = fast_session_config();
    b_cfg.reconnect.enabled = false;
    let (handle_b, mut events_b, _tb) = ClientSession::connect(
        cred_b,
        client_b_id.clone(),
        sb.client_connector("tok"),
        b_cfg,
    )
    .unwrap();

    match wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::SessionReplaced { .. })
    })
    .await
    {
        SessionEvent::SessionReplaced {
            old_device_id,
            new_device_id,
        } => {
            assert_eq!(old_device_id, client_a_id.device_id());
            assert_eq!(new_device_id, client_b_id.device_id());
        }
        _ => unreachable!(),
    }

    wait_for_event(&mut events_b, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    handle_a.disconnect().await.unwrap();
    handle_b.disconnect().await.unwrap();
    host_handle.shutdown().await;
    sb.close_acceptor();
}

#[tokio::test]
async fn channel_mismatch_rejection_guard() {
    let (endpoint, _) = make_endpoint_with_cert("tok");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-chan", endpoint);

    // 1. Unit-level AeadSession guard checks:
    let (chs, hello) = ClientAuthHandshake::start(
        &client_id,
        "room-chan".into(),
        SessionConfig::default().capabilities,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let (hhs, chal) =
        HostAuthHandshake::process_hello(&host_id, "room-chan", &store, &hello).unwrap();
    let (confirm, keys) = chs.process_challenge(&chal, &cred.trust_secret).unwrap();
    let _ = hhs.process_confirm(&confirm).unwrap();

    let mut host_aead = AeadSession::new(keys.clone(), Direction::HostToClient);
    let mut client_aead = AeadSession::new(keys.clone(), Direction::ClientToHost);

    // VideoFrame encrypted with Control key/AAD on Channel::Control -> rejected by ChannelMismatch!
    let ctrl_tx_cipher = core_proto::DirectionalCipher::new_with_suite(
        keys.key_for(Channel::Control, Direction::HostToClient),
        keys.cipher_suite,
    )
    .unwrap();
    let mut nc = NonceCounter::new();
    let bad_vf_frame = Frame::new(
        1,
        0,
        FramePayload::VideoFrame(VideoFrame {
            is_idr: true,
            data: vec![0x00, 0x00, 0x00, 0x01, 0x65],
        }),
    )
    .unwrap();
    let forged_ctrl = core_proto::encrypt_record_with_cipher(
        &ctrl_tx_cipher,
        Channel::Control,
        Direction::HostToClient,
        &mut nc,
        &bad_vf_frame,
    )
    .unwrap();
    assert!(matches!(
        client_aead.decrypt_and_validate(Channel::Control, &forged_ctrl),
        Err(ClientError::ChannelMismatch {
            actual: Channel::Control,
            ..
        })
    ));

    // MouseMoveRel encrypted with Media key/AAD on Channel::Media -> rejected by ChannelMismatch!
    let media_tx_cipher = core_proto::DirectionalCipher::new_with_suite(
        keys.key_for(Channel::Media, Direction::ClientToHost),
        keys.cipher_suite,
    )
    .unwrap();
    let mut nm = NonceCounter::new();
    let bad_mouse_frame = Frame::new(
        1,
        0,
        FramePayload::MouseMoveRel(MouseMoveRel { dx: 1, dy: 2 }),
    )
    .unwrap();
    let forged_media = core_proto::encrypt_record_with_cipher(
        &media_tx_cipher,
        Channel::Media,
        Direction::ClientToHost,
        &mut nm,
        &bad_mouse_frame,
    )
    .unwrap();
    assert!(matches!(
        host_aead.decrypt_and_validate(Channel::Media, &forged_media),
        Err(ClientError::ChannelMismatch {
            actual: Channel::Media,
            ..
        })
    ));

    // LanProbe on Channel::Control Mode A or Mode B -> expected_channel() == None -> rejected!
    let lan_probe_frame = Frame::new(
        1,
        0,
        FramePayload::LanProbe(LanProbe {
            probe_nonce: 1,
            probe_token: [0x11; 16],
        }),
    )
    .unwrap();
    let mode_a_probe = encode_cleartext(&lan_probe_frame).unwrap();
    assert!(decode_cleartext_for(&mode_a_probe, Channel::Control, false, false).is_err());

    let c2h_ctrl_cipher = core_proto::DirectionalCipher::new_with_suite(
        keys.key_for(Channel::Control, Direction::ClientToHost),
        keys.cipher_suite,
    )
    .unwrap();
    let mut nl = NonceCounter::new();
    let mode_b_probe = core_proto::encrypt_record_with_cipher(
        &c2h_ctrl_cipher,
        Channel::Control,
        Direction::ClientToHost,
        &mut nl,
        &lan_probe_frame,
    )
    .unwrap();
    assert!(matches!(
        host_aead.decrypt_and_validate(Channel::Control, &mode_b_probe),
        Err(ClientError::ChannelMismatch { expected: None, .. })
    ));

    // Outbound build_and_encrypt also guards channel mismatch.
    assert!(matches!(
        host_aead.build_and_encrypt(
            Channel::Control,
            FramePayload::VideoFrame(VideoFrame {
                is_idr: true,
                data: vec![1, 2, 3],
            })
        ),
        Err(ClientError::ChannelMismatch { .. })
    ));
}

#[tokio::test]
async fn mode_a_smuggling_rejection_post_auth() {
    let (endpoint, _) = make_endpoint_with_cert("tok");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-modea", endpoint);

    let sb = MockSwitchboard::new();
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));
    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-modea",
        host_id.clone(),
        trust_repo,
        sb.host_acceptor(),
        fast_session_config(),
    )
    .unwrap();

    let mut ccfg = fast_session_config();
    ccfg.reconnect.enabled = false;
    let (client_handle, mut client_events, _ct) = ClientSession::connect(
        cred,
        client_id.clone(),
        sb.client_connector("tok"),
        ccfg,
    )
    .unwrap();

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    // Smuggle Mode A AuthHello onto authenticated Client Control channel!
    let (_hs, smuggled_hello) = ClientAuthHandshake::start(
        &client_id,
        "room-modea".into(),
        SessionConfig::default().capabilities,
        None,
    )
    .unwrap();
    let smuggled_wire =
        encode_cleartext(&Frame::new(99, 0, FramePayload::AuthHello(smuggled_hello)).unwrap())
            .unwrap();
    let conn_id = sb.active_conn_ids()[0];
    sb.inject_raw_to(conn_id, core_proto::Role::Client, Channel::Control, smuggled_wire);

    match wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::ProtocolViolation { .. })
    })
    .await
    {
        SessionEvent::ProtocolViolation { channel, error } => {
            assert_eq!(channel, Channel::Control);
            assert!(error.contains("cleartext Mode A"));
        }
        _ => unreachable!(),
    }

    // Also test AeadSession directly rejects Mode A on Media and Control post-auth.
    let mut aead = AeadSession::new(
        core_proto::SessionKeys {
            k_h2c_ctrl: [1; 32],
            k_c2h_ctrl: [2; 32],
            k_h2c_media: [3; 32],
            k_c2h_media: [4; 32],
            cipher_suite: core_proto::CipherSuite::ChaCha20Poly1305,
        },
        Direction::ClientToHost,
    );
    let pair_wire = encode_cleartext(
        &Frame::new(
            1,
            0,
            FramePayload::PairRequest(PairRequest {
                client_device_id: "0123456789abcdef".into(),
                client_id_pub: [1; 32],
                device_name: "dev".into(),
                e_c_pub: [2; 32],
                nonce_c: [3; 32],
                proof_c: [4; 32],
                sig_c: [5; 64],
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        aead.decrypt_and_validate(Channel::Control, &pair_wire),
        Err(ClientError::CleartextRejectedPostAuth(_))
    ));
    assert!(matches!(
        aead.decrypt_and_validate(Channel::Media, &pair_wire),
        Err(ClientError::CleartextRejectedPostAuth(_))
    ));

    // Pre-auth Control rejects Mode B and non-auth Mode A.
    let mut nc = NonceCounter::new();
    let mode_b = encrypt_record(
        &[9u8; 32],
        Channel::Control,
        Direction::ClientToHost,
        &mut nc,
        &Frame::new(1, 0, FramePayload::RequestIdr(core_proto::RequestIdr { reason: IdrReason::Initial })).unwrap(),
    )
    .unwrap();
    assert!(core_client::decode_pre_auth_control(&mode_b).is_err());

    let _ = client_handle.disconnect().await;
    host_handle.shutdown().await;
    sb.close_acceptor();
}

#[tokio::test]
async fn heartbeat_ewma_rtt_media_ack_and_request_idr() {
    // 1. Unit test HeartbeatTracker EWMA + forged/future Pong immunity + timeout.
    let start = Instant::now();
    let mut hb = HeartbeatTracker::new(Duration::from_secs(2), Duration::from_secs(5), start);
    assert!(hb.next_ping_if_due(start + Duration::from_secs(1)).is_none());
    let p1 = hb
        .next_ping_if_due(start + Duration::from_secs(2))
        .expect("2s ping due");
    assert!(!p1.is_pong);
    // Forged future timestamp ignored:
    assert!(hb
        .on_rx_pong(
            PingPong {
                is_pong: true,
                timestamp_us: p1.timestamp_us + 999_999,
            },
            start + Duration::from_millis(2_040)
        )
        .is_none());
    // Valid echo after 40ms:
    let rtt1 = hb
        .on_rx_pong(
            PingPong {
                is_pong: true,
                timestamp_us: p1.timestamp_us,
            },
            start + Duration::from_millis(2_040),
        )
        .unwrap();
    assert_eq!(rtt1, 40);
    assert!((hb.ewma_rtt_ms() - 40.0).abs() < 0.01);

    let p2 = hb
        .next_ping_if_due(start + Duration::from_secs(4))
        .expect("second 2s ping due");
    let rtt2 = hb
        .on_rx_pong(
            PingPong {
                is_pong: true,
                timestamp_us: p2.timestamp_us,
            },
            start + Duration::from_millis(4_080),
        )
        .unwrap();
    assert_eq!(rtt2, 80);
    // EWMA = 0.875 * 40 + 0.125 * 80 = 45.0
    assert!((hb.ewma_rtt_ms() - 45.0).abs() < 0.01);
    assert!(hb.is_timed_out(start + Duration::from_millis(9_100)).is_some());

    // 2. End-to-end live session heartbeat, MediaAck, RequestIdr, and heartbeat timeout.
    let (endpoint, _) = make_endpoint_with_cert("tok");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-hb", endpoint);
    let sb = MockSwitchboard::new();
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));

    let mut cfg = fast_session_config();
    cfg.heartbeat_interval = Duration::from_millis(80);
    cfg.heartbeat_timeout = Duration::from_millis(1_500);

    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-hb",
        host_id,
        trust_repo,
        sb.host_acceptor(),
        cfg.clone(),
    )
    .unwrap();
    let (client_handle, mut client_events, _ct) =
        ClientSession::connect(cred, client_id, sb.client_connector("tok"), cfg).unwrap();

    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::StatsUpdated(_))
    })
    .await;

    client_handle
        .send_media_ack(MediaAck {
            last_decoded_seq: 42,
            decode_ms: 4,
            recv_queue_depth: 1,
        })
        .await
        .unwrap();
    match wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::MediaAck(_))
    })
    .await
    {
        SessionEvent::MediaAck(ack) => {
            assert_eq!(ack.last_decoded_seq, 42);
            assert_eq!(ack.decode_ms, 4);
        }
        _ => unreachable!(),
    }
    assert_eq!(host_handle.stats().last_decoded_video_seq, 42);

    client_handle
        .request_idr(IdrReason::PacketLoss)
        .await
        .unwrap();
    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(
            e,
            SessionEvent::IdrRequested {
                reason: IdrReason::PacketLoss
            }
        )
    })
    .await;

    client_handle.disconnect().await.unwrap();
    host_handle.shutdown().await;
    sb.close_acceptor();
}


#[tokio::test]
async fn auto_reconnect_3s_disconnect_recovery_with_fresh_keys_and_idr() {
    let (endpoint, _) = make_endpoint_with_cert("tok-rc");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-3s", endpoint);

    let sb = MockSwitchboard::new();
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));
    let mut cfg = fast_session_config();
    cfg.reconnect.initial_delay = Duration::from_millis(200);
    cfg.reconnect.max_delay = Duration::from_millis(600);

    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-3s",
        host_id,
        trust_repo,
        sb.host_acceptor(),
        cfg.clone(),
    )
    .unwrap();
    let (client_handle, mut client_events, _ct) =
        ClientSession::connect(cred, client_id, sb.client_connector("tok-rc"), cfg).unwrap();

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    // Sever link for 3 seconds (simulating the 3s link-cut scenario).
    sb.set_link_severed(true);
    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(
            e,
            SessionEvent::StateChanged(SessionState::Reconnecting { .. })
        )
    })
    .await;

    tokio::time::sleep(Duration::from_secs(3)).await;
    sb.set_link_severed(false);

    // Client recovers automatically with reconnect_count >= 1, RequestIdr(Recovery), and VideoFrame delivery.
    wait_for_event(&mut client_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;
    assert!(client_handle.stats().reconnect_count >= 1);

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(
            e,
            SessionEvent::IdrRequested {
                reason: IdrReason::Recovery
            }
        )
    })
    .await;

    host_handle
        .session()
        .send_video_frame(VideoFrame {
            is_idr: true,
            data: vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88],
        })
        .await
        .unwrap();

    match wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::VideoFrame { .. })
    })
    .await
    {
        SessionEvent::VideoFrame { frame, .. } => {
            assert!(frame.is_idr);
            assert_eq!(frame.data, vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88]);
        }
        _ => unreachable!(),
    }

    client_handle.disconnect().await.unwrap();
    host_handle.shutdown().await;
    sb.close_acceptor();
}


#[tokio::test]
async fn downstream_ergonomics_and_media_send_stall_propagation() {
    let (endpoint, _) = make_endpoint_with_cert("tok-erg");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-erg", endpoint);

    let sb = MockSwitchboard::new();
    sb.set_injected_media_stall_ms(35);
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));

    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-erg",
        host_id,
        trust_repo,
        sb.host_acceptor(),
        fast_session_config(),
    )
    .unwrap();
    let (client_handle, mut client_events, _ct) = ClientSession::connect(
        cred,
        client_id,
        sb.client_connector("tok-erg"),
        fast_session_config(),
    )
    .unwrap();

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    // Exercise Client -> Host control APIs.
    client_handle
        .send_mouse_move_abs(MouseMoveAbs { x: 1000, y: 2000 })
        .await
        .unwrap();
    client_handle
        .send_mouse_button(MouseButtonEvent {
            button: MouseButton::Left,
            pressed: true,
        })
        .await
        .unwrap();
    client_handle
        .send_mouse_wheel(MouseWheel { dx: 0, dy: -120 })
        .await
        .unwrap();
    client_handle
        .send_touch_event(TouchEvent {
            points: vec![TouchPoint {
                id: 1,
                phase: TouchPhase::Down,
                x: 500,
                y: 500,
            }],
        })
        .await
        .unwrap();
    client_handle
        .send_key_event(KeyEvent {
            scancode: 0x1E,
            vk: 0x41,
            pressed: true,
            modifiers: 0,
        })
        .await
        .unwrap();
    client_handle
        .send_unicode_text("你好世界".into())
        .await
        .unwrap();
    client_handle
        .send_clipboard(ClipboardSync {
            seq_hash: 1,
            text: "clip-c2h".into(),
        })
        .await
        .unwrap();
    client_handle
        .send_display_config(DisplayConfig {
            target_width: 1920,
            target_height: 1080,
            fps: 60,
            privacy_screen: true,
            virtual_display: true,
        })
        .await
        .unwrap();
    client_handle
        .send_quality_config(QualityConfig {
            max_bitrate_kbps: 12_000,
            min_bitrate_kbps: 1_500,
            prefer_codec: VideoCodec::H264,
        })
        .await
        .unwrap();

    // Verify UnicodeText + DisplayConfig arrived at Host.
    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(
            e,
            SessionEvent::Input(InputEvent::UnicodeText(u)) if u.text == "你好世界"
        )
    })
    .await;
    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(
            e,
            SessionEvent::DisplayConfig(d) if d.privacy_screen && d.virtual_display
        )
    })
    .await;

    // Exercise Host -> Client media, cursor, audio & verify SendMetrics { send_stall_ms: 35 }!
    host_handle
        .session()
        .send_video_config(VideoConfig {
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            fps: 60,
            extradata: vec![0, 0, 0, 1, 0x67],
            is_dual_atlas: false,
        })
        .await
        .unwrap();
    let metrics = host_handle
        .session()
        .send_video_frame(VideoFrame {
            is_idr: true,
            data: vec![0, 0, 0, 1, 0x65],
        })
        .await
        .unwrap();
    assert_eq!(metrics.send_stall_ms, 35);
    assert_eq!(host_handle.stats().last_media_send_stall_ms, 35);

    host_handle
        .session()
        .send_audio_config(AudioConfig {
            codec: AudioCodec::Opus,
            sample_rate: 48_000,
            channels: 2,
        })
        .await
        .unwrap();
    host_handle
        .session()
        .send_audio_frame(AudioFrame {
            data: vec![1, 2, 3, 4],
        })
        .await
        .unwrap();
    host_handle
        .session()
        .send_cursor_state(CursorState {
            visible: true,
            x: 123,
            y: 456,
            cursor_hash: 0xDEAD_BEEF,
        })
        .await
        .unwrap();
    host_handle
        .session()
        .send_cursor_image(CursorImage {
            cursor_hash: 0xDEAD_BEEF,
            width: 1,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: vec![255, 255, 255, 255],
        })
        .await
        .unwrap();

    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::CursorImage(_))
    })
    .await;

    // Exercise switch_transport_mode (triggers clean reconnect).
    let before_calls = sb.connect_calls();
    client_handle
        .switch_transport_mode(TransportMode::ForceWss)
        .await
        .unwrap();
    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;
    assert!(sb.connect_calls() > before_calls);

    client_handle.disconnect().await.unwrap();
    host_handle.shutdown().await;
    sb.close_acceptor();
}

#[tokio::test]
async fn relay_host_acceptor_zero_self_kick_and_3s_reconnect() {
    let (endpoint, _) = make_endpoint_with_cert("standby-tok");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-standby", endpoint.clone());

    // 1. Host starts first -> holds single conn_id=0 standby with ZERO self-kicks during idle wait.
    let relay = StandbyRelayMock::new("standby-tok", false);
    let acceptor = Arc::new(RelayHostAcceptor::new(
        "room-standby",
        endpoint.clone(),
        relay.connector(),
        TransportMode::Auto,
    ));
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));

    let mut cfg = fast_session_config();
    cfg.reconnect.initial_delay = Duration::from_millis(200);
    cfg.reconnect.max_delay = Duration::from_millis(500);

    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-standby",
        host_id.clone(),
        trust_repo,
        acceptor,
        cfg.clone(),
    )
    .unwrap();

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(relay.host_connect_calls(), 1);
    assert_eq!(relay.standby_kicks(), 0);

    // 2. Client connects -> PeerPaired -> E2EE auth + Media + frames flow.
    let (client_handle, mut client_events, _ct) = ClientSession::connect(
        cred.clone(),
        client_id.clone(),
        relay.connector(),
        cfg.clone(),
    )
    .unwrap();

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;
    assert_eq!(relay.standby_kicks(), 0);
    assert!(relay.client_connect_calls() >= 1);

    // 3. Simulated 3s link cut -> Host closes session #1, registers standby #2 (0 kicks),
    // Client reconnects automatically with Recovery IDR and video delivery.
    relay.set_link_severed(true);
    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(
            e,
            SessionEvent::StateChanged(SessionState::Reconnecting { .. })
        )
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    relay.set_link_severed(false);

    wait_for_event(&mut client_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;
    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(
            e,
            SessionEvent::IdrRequested {
                reason: IdrReason::Recovery
            }
        )
    })
    .await;
    assert_eq!(relay.standby_kicks(), 0);

    host_handle
        .session()
        .send_video_frame(VideoFrame {
            is_idr: true,
            data: vec![0, 0, 0, 1, 0x65, 0x11],
        })
        .await
        .unwrap();
    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::VideoFrame { .. })
    })
    .await;

    client_handle.disconnect().await.unwrap();
    host_handle.shutdown().await;

    // 4. Client starts BEFORE Host -> Client waits RegisteredWaiting, Host connects -> immediate PeerPaired!
    let relay2 = StandbyRelayMock::new("standby-tok", false);
    let (store2, cred2) = seed_paired_trust(&host_id, &client_id, "room-cfirst", endpoint.clone());
    let (ch2, mut ce2, _ct2) =
        ClientSession::connect(cred2, client_id, relay2.connector(), cfg.clone()).unwrap();

    wait_for_event(&mut ce2, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::StateChanged(SessionState::WaitingForPeer))
    })
    .await;

    let acceptor2 = Arc::new(RelayHostAcceptor::new(
        "room-cfirst",
        endpoint,
        relay2.connector(),
        TransportMode::Auto,
    ));
    let (hh2, mut he2, _ht2) = HostSessionManager::start(
        "room-cfirst",
        host_id,
        Arc::new(InMemoryTrustStoreRepo::with_store(store2)),
        acceptor2,
        cfg,
    )
    .unwrap();

    wait_for_event(&mut he2, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut ce2, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;
    assert_eq!(relay2.standby_kicks(), 0);

    ch2.disconnect().await.unwrap();
    hh2.shutdown().await;
}

#[tokio::test]
async fn host_and_client_lan_upgrade_e2e_over_standby_relay() {
    let endpoint = RelayEndpointConfig {
        wss_url: "wss://127.0.0.1:8443/v1/connect".into(),
        quic_addr: None,
        relay_token: "lan-tok".into(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-lan-e2e", endpoint.clone());

    let relay = StandbyRelayMock::new("lan-tok", true);
    let acceptor = Arc::new(
        RelayHostAcceptor::new(
            "room-lan-e2e",
            endpoint,
            relay.connector(),
            TransportMode::Auto,
        )
        .with_lan_config(Some("127.0.0.1:0".parse().unwrap()), true, None, None),
    );
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));

    let mut cfg = fast_session_config();
    cfg.enable_lan_probe = true;

    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-lan-e2e",
        host_id,
        trust_repo,
        acceptor,
        cfg.clone(),
    )
    .unwrap();
    let (client_handle, mut client_events, _ct) =
        ClientSession::connect(cred, client_id, relay.connector(), cfg).unwrap();

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    // Wait for Host & Client to complete LAN probe + QuicDirectMedia upgrade.
    for _ in 0..80 {
        if host_handle.stats().active_transport == Some(TransportKind::QuicLanDirect)
            && client_handle.stats().active_transport == Some(TransportKind::QuicLanDirect)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        host_handle.stats().active_transport,
        Some(TransportKind::QuicLanDirect)
    );
    assert_eq!(
        client_handle.stats().active_transport,
        Some(TransportKind::QuicLanDirect)
    );

    // Send VideoFrame from Host and verify it arrives via QuicDirectMedia (0 Media packets via relay mock!).
    relay.clear_observed();
    host_handle
        .session()
        .send_video_frame(VideoFrame {
            is_idr: true,
            data: vec![0x00, 0x00, 0x00, 0x01, 0x65, 0xAA],
        })
        .await
        .unwrap();

    match wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::VideoFrame { .. })
    })
    .await
    {
        SessionEvent::VideoFrame { frame, .. } => {
            assert_eq!(frame.data, vec![0x00, 0x00, 0x00, 0x01, 0x65, 0xAA]);
        }
        _ => unreachable!(),
    }
    let relay_media_count = relay
        .observed_records()
        .into_iter()
        .filter(|r| r.channel == Channel::Media)
        .count();
    assert_eq!(
        relay_media_count, 0,
        "VideoFrame MUST travel over QuicDirectMedia, bypassing relay Media"
    );

    client_handle.disconnect().await.unwrap();
    host_handle.shutdown().await;
}

#[tokio::test]
async fn mid_handshake_revocation_mode_b_immediate_halt() {
    use core_transport::{Transport, TransportConnectConfig, TransportConnector, TransportError, TransportMessage};

    struct DelayedConfirmTransport {
        inner: Box<dyn Transport>,
        confirm_sent_tx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        proceed_rx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    #[async_trait::async_trait]
    impl Transport for DelayedConfirmTransport {
        fn kind(&self) -> TransportKind { self.inner.kind() }
        fn conn_id(&self) -> u64 { self.inner.conn_id() }
        fn initial_control_status(&self) -> core_proto::RelayStatus { self.inner.initial_control_status() }
        fn is_media_open(&self) -> bool { self.inner.is_media_open() }
        async fn send(&self, channel: Channel, record: &[u8]) -> Result<core_transport::SendMetrics, TransportError> {
            // Delay AuthConfirm (sequence=2 Mode A) slightly after signaling test to call revoke_device!
            let is_confirm = channel == Channel::Control
                && record.first() == Some(&(EnvelopeKind::CleartextHandshake as u8))
                && record.get(1) == Some(&(core_proto::FrameType::AuthConfirm as u8));
            if is_confirm {
                if let Some(tx) = self.confirm_sent_tx.lock().await.take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.proceed_rx.lock().await.take() {
                    let _ = rx.await;
                }
            }
            self.inner.send(channel, record).await
        }
        async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
            self.inner.recv(channel).await
        }
        async fn open_media(&self) -> Result<(), TransportError> { self.inner.open_media().await }
        async fn close_media(&self) -> Result<(), TransportError> { self.inner.close_media().await }
        fn stall_metrics(&self, channel: Channel) -> core_transport::StallMetrics { self.inner.stall_metrics(channel) }
        fn take_media_peak_stall_ms(&self) -> u64 { self.inner.take_media_peak_stall_ms() }
        async fn close(&self) -> Result<(), TransportError> { self.inner.close().await }
    }

    struct DelayedConfirmConnector {
        inner: Arc<dyn TransportConnector>,
        confirm_tx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        proceed_rx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    #[async_trait::async_trait]
    impl TransportConnector for DelayedConfirmConnector {
        async fn connect_control(
            &self,
            config: TransportConnectConfig,
        ) -> Result<Box<dyn Transport>, TransportError> {
            let inner = self.inner.connect_control(config).await?;
            Ok(Box::new(DelayedConfirmTransport {
                inner,
                confirm_sent_tx: tokio::sync::Mutex::new(self.confirm_tx.lock().await.take()),
                proceed_rx: tokio::sync::Mutex::new(self.proceed_rx.lock().await.take()),
            }))
        }
    }

    let (endpoint, _) = make_endpoint_with_cert("rev-mid-tok");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-midrev", endpoint);

    let sb = MockSwitchboard::new();
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));
    let (host_handle, _he, _ht) = HostSessionManager::start(
        "room-midrev",
        host_id,
        trust_repo,
        sb.host_acceptor(),
        fast_session_config(),
    )
    .unwrap();

    let (confirm_tx, confirm_rx) = tokio::sync::oneshot::channel();
    let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel();
    let delayed_conn = Arc::new(DelayedConfirmConnector {
        inner: sb.client_connector("rev-mid-tok"),
        confirm_tx: tokio::sync::Mutex::new(Some(confirm_tx)),
        proceed_rx: tokio::sync::Mutex::new(Some(proceed_rx)),
    });

    let (client_handle, mut client_events, client_task) =
        ClientSession::connect(cred, client_id.clone(), delayed_conn, fast_session_config())
            .unwrap();

    // Wait until Client has processed AuthChallenge (derived SessionKeys) and is about to send AuthConfirm.
    confirm_rx.await.unwrap();
    // Revoke device on Host BEFORE AuthConfirm arrives!
    assert!(host_handle.revoke_device(&client_id.device_id()).await.unwrap());
    // Release AuthConfirm -> Host derives SessionKeys, detects revocation atomically under trust_store->active_client,
    // sends Mode B AuthReject(DeviceRevoked), and never promotes Client to active!
    let _ = proceed_tx.send(());

    let mut saw_reconnecting = false;
    let mut saw_auth_rejected = false;
    while let Some(ev) = tokio::time::timeout(Duration::from_secs(2), client_events.recv())
        .await
        .unwrap()
    {
        match ev {
            SessionEvent::StateChanged(SessionState::Reconnecting { .. }) => {
                saw_reconnecting = true;
            }
            SessionEvent::AuthRejected { code, .. } => {
                assert_eq!(code, AuthRejectCode::DeviceRevoked);
                saw_auth_rejected = true;
            }
            SessionEvent::StateChanged(SessionState::AuthRejected { code, .. }) => {
                assert_eq!(code, AuthRejectCode::DeviceRevoked);
                break;
            }
            _ => {}
        }
    }
    assert!(saw_auth_rejected);
    assert!(
        !saw_reconnecting,
        "mid-handshake Mode B AuthReject MUST halt immediately without spurious Reconnecting cycle"
    );
    assert_eq!(client_handle.stats().reconnect_count, 0);
    tokio::time::timeout(Duration::from_secs(2), client_task)
        .await
        .unwrap()
        .unwrap();

    host_handle.shutdown().await;
    sb.close_acceptor();
}

#[tokio::test]
async fn relay_host_acceptor_live_standby_exclusive_replacement() {
    use core_transport::TransportConnector;

    let (endpoint, _) = make_endpoint_with_cert("live-standby-tok");
    let host_id = IdentityKeypair::generate();
    let client_a_id = IdentityKeypair::generate();
    let client_b_id = IdentityKeypair::generate();
    let client_c_id = IdentityKeypair::generate();

    // Pair Client A, Client B, and Client C in TrustStore.
    let mut store = TrustStore::new();
    let mut mgr = HostPairingManager::new("room-t409", host_id.clone());

    let mut pair_client = |id: &IdentityKeypair, name: &str, code: &str, now_ms: u64| {
        let (_u, b) = mgr
            .create_pairing_session_with_code(code.into(), endpoint.clone(), now_ms)
            .unwrap();
        let (hs, req) = ClientPairingHandshake::start(
            id,
            "room-t409".into(),
            name.into(),
            &b.pairing_code,
            Some(host_id.public_bytes()),
        )
        .unwrap();
        let resp = mgr.handle_pair_request(&req, now_ms + 50, 100, &mut store);
        assert!(resp.accepted);
        let trust_secret = hs.finish(&resp).unwrap();
        ClientCredential {
            room_id: "room-t409".into(),
            host_id_pub: host_id.public_bytes(),
            trust_secret,
            relay_config: endpoint.clone(),
            paired_at_sec: 100,
        }
    };

    let cred_a = pair_client(&client_a_id, "ClientA", "AAAA1111", 1_000);
    let cred_b = pair_client(&client_b_id, "ClientB", "BBBB2222", 2_000);
    let cred_c = pair_client(&client_c_id, "ClientC", "CCCC3333", 3_000);

    let relay = StandbyRelayMock::new("live-standby-tok", false);
    let acceptor = Arc::new(RelayHostAcceptor::new(
        "room-t409",
        endpoint.clone(),
        relay.connector(),
        TransportMode::Auto,
    ));
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));

    let mut cfg = fast_session_config();
    cfg.reconnect.enabled = false;

    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-t409",
        host_id.clone(),
        trust_repo,
        acceptor,
        cfg.clone(),
    )
    .unwrap();

    // 1. Client A connects -> active streaming -> RelayHostAcceptor MUST immediately register
    // a fresh host_standby while Client A is streaming, with 0 standby self-kicks!
    let (handle_a, mut events_a, task_a) = ClientSession::connect(
        cred_a,
        client_a_id.clone(),
        relay.connector(),
        cfg.clone(),
    )
    .unwrap();

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut events_a, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    for _ in 0..40 {
        if relay.has_host_standby() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        relay.has_host_standby(),
        "RelayHostAcceptor must register a fresh standby while Client A is actively streaming"
    );
    assert_eq!(relay.standby_kicks(), 0);

    // 2. Unauthenticated stranger connects on the live standby -> rejected without disrupting Client A!
    let (_stranger_h, mut stranger_ev, stranger_task) = ClientSession::connect(
        ClientCredential {
            room_id: "room-t409".into(),
            host_id_pub: host_id.public_bytes(),
            trust_secret: [0x99; 32],
            relay_config: endpoint.clone(),
            paired_at_sec: 1,
        },
        IdentityKeypair::generate(),
        relay.connector(),
        cfg.clone(),
    )
    .unwrap();
    wait_for_event(&mut stranger_ev, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::AuthRejected { .. })
    })
    .await;
    tokio::time::timeout(Duration::from_secs(2), stranger_task)
        .await
        .unwrap()
        .unwrap();

    // 3. Paired Client B starts AuthHello -> AuthChallenge, sends BAD AuthConfirm MAC -> rejected!
    // Client A MUST remain connected and undisturbed.
    let raw_conn = relay
        .connector()
        .connect_control(core_transport::TransportConnectConfig::new(
            core_proto::Role::Client,
            "room-t409",
            8888,
            endpoint.clone(),
        ))
        .await
        .unwrap();
    let (_chs_b, hello_b) = ClientAuthHandshake::start(
        &client_b_id,
        "room-t409".into(),
        SessionConfig::default().capabilities,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let wire_hello =
        encode_cleartext(&Frame::new(1, 0, FramePayload::AuthHello(hello_b)).unwrap()).unwrap();
    raw_conn.send(Channel::Control, &wire_hello).await.unwrap();
    let chal_bytes = loop {
        match raw_conn.recv(Channel::Control).await.unwrap() {
            core_transport::TransportMessage::WireRecord(b) => break b,
            core_transport::TransportMessage::RelayNotice(_) => continue,
        }
    };
    let chal_frame = core_client::decode_pre_auth_control(&chal_bytes).unwrap();
    assert!(matches!(chal_frame.payload, FramePayload::AuthChallenge(_)));

    let bad_confirm = encode_cleartext(
        &Frame::new(
            2,
            0,
            FramePayload::AuthConfirm(core_proto::AuthConfirm { mac_c: [0xAB; 32] }),
        )
        .unwrap(),
    )
    .unwrap();
    raw_conn.send(Channel::Control, &bad_confirm).await.unwrap();
    let rej_bytes = loop {
        match raw_conn.recv(Channel::Control).await.unwrap() {
            core_transport::TransportMessage::WireRecord(b) => break b,
            core_transport::TransportMessage::RelayNotice(_) => continue,
        }
    };
    let rej_frame = core_client::decode_pre_auth_control(&rej_bytes).unwrap();
    assert!(matches!(
        rej_frame.payload,
        FramePayload::AuthReject(ref r) if r.code == AuthRejectCode::InvalidMac
    ));
    let _ = raw_conn.close().await;

    // Client A still sends Control & receives Media uninterrupted.
    assert!(matches!(handle_a.state(), SessionState::Connected { .. }));
    handle_a
        .send_mouse_move_rel(MouseMoveRel { dx: 11, dy: -7 })
        .await
        .unwrap();
    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Input(InputEvent::MouseMoveRel(_)))
    })
    .await;
    host_handle
        .session()
        .send_video_frame(VideoFrame {
            is_idr: true,
            data: vec![0, 0, 0, 1, 0x65, 0x01],
        })
        .await
        .unwrap();
    wait_for_event(&mut events_a, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::VideoFrame { .. })
    })
    .await;
    assert_eq!(relay.standby_kicks(), 0);

    // 4. Authenticated Client B completes full AuthConfirm -> Host emits SessionReplaced,
    // Client A transitions to SessionState::Replaced, and Client B streams Media!
    let (handle_b, mut events_b, task_b) = ClientSession::connect(
        cred_b,
        client_b_id.clone(),
        relay.connector(),
        cfg.clone(),
    )
    .unwrap();

    match wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::SessionReplaced { .. })
    })
    .await
    {
        SessionEvent::SessionReplaced {
            old_device_id,
            new_device_id,
        } => {
            assert_eq!(old_device_id, client_a_id.device_id());
            assert_eq!(new_device_id, client_b_id.device_id());
        }
        _ => unreachable!(),
    }
    wait_for_event(&mut events_b, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;
    wait_for_event(&mut events_a, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::StateChanged(SessionState::Replaced))
    })
    .await;
    tokio::time::timeout(Duration::from_secs(2), task_a)
        .await
        .unwrap()
        .unwrap();

    host_handle
        .session()
        .send_video_frame(VideoFrame {
            is_idr: true,
            data: vec![0, 0, 0, 1, 0x65, 0x02],
        })
        .await
        .unwrap();
    match wait_for_event(&mut events_b, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::VideoFrame { .. })
    })
    .await
    {
        SessionEvent::VideoFrame { frame, .. } => {
            assert_eq!(frame.data, vec![0, 0, 0, 1, 0x65, 0x02]);
        }
        _ => unreachable!(),
    }

    // 5. While Client B is active, a third standby is registered and Client C pairs cleanly!
    for _ in 0..40 {
        if relay.has_host_standby() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(relay.has_host_standby());

    let (handle_c, mut events_c, _task_c) = ClientSession::connect(
        cred_c,
        client_c_id.clone(),
        relay.connector(),
        cfg,
    )
    .unwrap();
    match wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::SessionReplaced { .. })
    })
    .await
    {
        SessionEvent::SessionReplaced {
            old_device_id,
            new_device_id,
        } => {
            assert_eq!(old_device_id, client_b_id.device_id());
            assert_eq!(new_device_id, client_c_id.device_id());
        }
        _ => unreachable!(),
    }
    wait_for_event(&mut events_c, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;
    tokio::time::timeout(Duration::from_secs(2), task_b)
        .await
        .unwrap()
        .unwrap();

    // Also verify Client C disconnect does NOT overwrite newer host_standby (T4-09).
    for _ in 0..40 {
        if relay.has_host_standby() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(relay.has_host_standby());
    handle_c.disconnect().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        relay.has_host_standby(),
        "disconnecting paired client must not overwrite newer host_standby"
    );
    assert_eq!(relay.standby_kicks(), 0);

    let _ = handle_a.disconnect().await;
    let _ = handle_b.disconnect().await;
    host_handle.shutdown().await;
}

#[tokio::test]
async fn insecure_non_local_rejected_is_fatal_without_retries() {
    use core_transport::{Transport, TransportConnectConfig, TransportConnector, TransportError};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // 1. Unit check: TransportError::InsecureNonLocalRejected maps to fatal ClientError::InvalidConfig.
    let mapped = ClientError::from(TransportError::InsecureNonLocalRejected(
        "192.168.1.93".into(),
    ));
    assert!(matches!(mapped, ClientError::InvalidConfig(_)));
    assert!(mapped.is_fatal_auth_or_kick());

    // 2. Connector returning InsecureNonLocalRejected must halt BOTH ClientSession and HostSessionManager
    // on the very first attempt with zero retries!
    struct NonLocalRejectConnector {
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl TransportConnector for NonLocalRejectConnector {
        async fn connect_control(
            &self,
            _config: TransportConnectConfig,
        ) -> Result<Box<dyn Transport>, TransportError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Err(TransportError::InsecureNonLocalRejected(
                "192.168.1.93".into(),
            ))
        }
    }

    let endpoint = RelayEndpointConfig {
        wss_url: "wss://localhost:8443/v1/connect".into(),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-fatal-nl", endpoint.clone());

    let client_conn = Arc::new(NonLocalRejectConnector {
        calls: AtomicUsize::new(0),
    });
    let (_ch, mut client_events, client_task) = ClientSession::connect(
        cred,
        client_id,
        client_conn.clone(),
        fast_session_config(),
    )
    .unwrap();

    let mut saw_reconnecting = false;
    let mut saw_failed = false;
    while let Some(ev) = tokio::time::timeout(Duration::from_secs(2), client_events.recv())
        .await
        .unwrap()
    {
        match ev {
            SessionEvent::StateChanged(SessionState::Reconnecting { .. }) => {
                saw_reconnecting = true;
            }
            SessionEvent::StateChanged(SessionState::Failed { reason }) => {
                assert!(reason.contains("192.168.1.93"));
                saw_failed = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_failed);
    assert!(!saw_reconnecting);
    tokio::time::timeout(Duration::from_secs(2), client_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(client_conn.calls.load(Ordering::Relaxed), 1);

    let host_conn = Arc::new(NonLocalRejectConnector {
        calls: AtomicUsize::new(0),
    });
    let acceptor = Arc::new(RelayHostAcceptor::new(
        "room-fatal-nl",
        endpoint,
        host_conn.clone(),
        TransportMode::Auto,
    ));
    let (_hh, _he, host_task) = HostSessionManager::start(
        "room-fatal-nl",
        host_id,
        Arc::new(InMemoryTrustStoreRepo::with_store(store)),
        acceptor,
        fast_session_config(),
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), host_task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(host_conn.calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn bad_mac_client_session_receives_auth_reject_and_halts_without_reconnecting() {
    use core_client::host_session::HostTransportAcceptor;
    use core_proto::AuthReject;
    use core_transport::TransportMessage;

    let (endpoint, _) = make_endpoint_with_cert("tok");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-badmac", endpoint);

    let sb = MockSwitchboard::new();
    let acceptor = sb.host_acceptor();
    let trust_secret = cred.trust_secret;
    let host_task = tokio::spawn(async move {
        let transport = acceptor.accept_control().await.unwrap();
        let TransportMessage::WireRecord(hello_bytes) =
            transport.recv(Channel::Control).await.unwrap()
        else {
            panic!("expected AuthHello");
        };
        let hello_frame = core_client::decode_pre_auth_control(&hello_bytes).unwrap();
        let FramePayload::AuthHello(hello) = hello_frame.payload else {
            panic!("expected AuthHello payload");
        };
        let (_hs, chal) =
            HostAuthHandshake::process_hello(&host_id, "room-badmac", &store, &hello).unwrap();
        let chal_wire =
            encode_cleartext(&Frame::new(1, 0, FramePayload::AuthChallenge(chal)).unwrap())
                .unwrap();
        transport.send(Channel::Control, &chal_wire).await.unwrap();

        let TransportMessage::WireRecord(confirm_bytes) =
            transport.recv(Channel::Control).await.unwrap()
        else {
            panic!("expected AuthConfirm");
        };
        let confirm_frame = core_client::decode_pre_auth_control(&confirm_bytes).unwrap();
        assert!(matches!(confirm_frame.payload, FramePayload::AuthConfirm(_)));

        // Simulate Host rejecting AuthConfirm with Mode A AuthReject(InvalidMac) and closing immediately.
        let _ = trust_secret;
        let rej = AuthReject {
            code: AuthRejectCode::InvalidMac,
            reason: "invalid confirm mac".into(),
        };
        let rej_wire =
            encode_cleartext(&Frame::new(2, 0, FramePayload::AuthReject(rej)).unwrap()).unwrap();
        transport.send(Channel::Control, &rej_wire).await.unwrap();
        let _ = transport.close().await;
    });

    let (_ch, mut client_events, client_task) = ClientSession::connect(
        cred,
        client_id,
        sb.client_connector("tok"),
        fast_session_config(),
    )
    .unwrap();

    let mut saw_reconnecting = false;
    let mut saw_rejected = false;
    while let Some(ev) = tokio::time::timeout(Duration::from_secs(2), client_events.recv())
        .await
        .unwrap()
    {
        match ev {
            SessionEvent::StateChanged(SessionState::Reconnecting { .. }) => {
                saw_reconnecting = true;
            }
            SessionEvent::AuthRejected { code, .. } => {
                assert_eq!(code, AuthRejectCode::InvalidMac);
                saw_rejected = true;
            }
            SessionEvent::StateChanged(SessionState::AuthRejected { code, .. }) => {
                assert_eq!(code, AuthRejectCode::InvalidMac);
                break;
            }
            _ => {}
        }
    }
    assert!(saw_rejected);
    assert!(!saw_reconnecting);
    tokio::time::timeout(Duration::from_secs(2), client_task)
        .await
        .unwrap()
        .unwrap();
    host_task.await.unwrap();
    sb.close_acceptor();
}

#[tokio::test]
async fn post_media_mode_b_rejects_smuggled_mode_a_auth_reject() {
    use core_proto::AuthReject;

    let (endpoint, _) = make_endpoint_with_cert("tok");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-media-smug", endpoint);

    let sb = MockSwitchboard::new();
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));

    // Disable LAN probe + use ForceWss + long heartbeat so Host sends ZERO Mode B Control frames
    // while actively streaming Mode B VideoConfig / VideoFrame on Channel::Media.
    let mut cfg = fast_session_config();
    cfg.transport_mode = TransportMode::ForceWss;
    cfg.enable_lan_probe = false;
    cfg.heartbeat_interval = Duration::from_secs(60);
    cfg.heartbeat_timeout = Duration::from_secs(120);
    cfg.reconnect.enabled = false;

    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-media-smug",
        host_id,
        trust_repo,
        sb.host_acceptor(),
        cfg.clone(),
    )
    .unwrap();

    let (client_handle, mut client_events, client_task) = ClientSession::connect(
        cred,
        client_id,
        sb.client_connector("tok"),
        cfg,
    )
    .unwrap();

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(
            e,
            SessionEvent::IdrRequested {
                reason: IdrReason::Initial
            }
        )
    })
    .await;
    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    // Host streams Mode B VideoConfig + VideoFrame on Channel::Media with zero Mode B Control frames.
    host_handle
        .session()
        .send_video_config(VideoConfig {
            codec: VideoCodec::H264,
            width: 1280,
            height: 720,
            fps: 60,
            extradata: vec![0, 0, 0, 1, 0x67],
            is_dual_atlas: false,
        })
        .await
        .unwrap();
    host_handle
        .session()
        .send_video_frame(VideoFrame {
            is_idr: true,
            data: vec![0, 0, 0, 1, 0x65, 0x01, 0x02, 0x03],
        })
        .await
        .unwrap();

    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::VideoConfig(_))
    })
    .await;
    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::VideoFrame { .. })
    })
    .await;

    let host_mode_b_ctrl_count = sb
        .observed_records()
        .into_iter()
        .filter(|r| {
            r.from_role == core_proto::Role::Host
                && r.channel == Channel::Control
                && r.bytes.first() == Some(&(EnvelopeKind::Aead as u8))
        })
        .count();
    assert_eq!(
        host_mode_b_ctrl_count, 0,
        "precondition: Host must have sent zero Mode B Control frames before injection"
    );

    // Inject Mode A cleartext AuthReject on Channel::Control after Mode B Media decryption.
    let smuggled = encode_cleartext(
        &Frame::new(
            77,
            0,
            FramePayload::AuthReject(AuthReject {
                code: AuthRejectCode::DeviceRevoked,
                reason: "smuggled-after-media-mode-b".into(),
            }),
        )
        .unwrap(),
    )
    .unwrap();
    let conn_id = sb.active_conn_ids()[0];
    sb.inject_raw_to(conn_id, core_proto::Role::Client, Channel::Control, smuggled);

    let mut saw_violation = false;
    let mut saw_auth_rejected = false;
    let mut saw_failed = false;
    while let Some(ev) = tokio::time::timeout(Duration::from_secs(2), client_events.recv())
        .await
        .unwrap()
    {
        match ev {
            SessionEvent::ProtocolViolation { channel, error } => {
                assert_eq!(channel, Channel::Control);
                assert!(error.contains("cleartext Mode A"), "unexpected error: {error}");
                saw_violation = true;
            }
            SessionEvent::AuthRejected { .. }
            | SessionEvent::StateChanged(SessionState::AuthRejected { .. }) => {
                saw_auth_rejected = true;
            }
            SessionEvent::StateChanged(SessionState::Failed { reason }) => {
                assert!(
                    reason.contains("cleartext Mode A"),
                    "unexpected fail reason: {reason}"
                );
                saw_failed = true;
                break;
            }
            _ => {}
        }
    }

    assert!(saw_violation, "expected ProtocolViolation for post-Media Mode A AuthReject");
    assert!(saw_failed, "expected SessionState::Failed for post-Media Mode A AuthReject");
    assert!(!saw_auth_rejected, "smuggled Mode A AuthReject must NOT be accepted");

    tokio::time::timeout(Duration::from_secs(2), client_task)
        .await
        .unwrap()
        .unwrap();
    drop(client_handle);
    host_handle.shutdown().await;
    sb.close_acceptor();
}

#[tokio::test]
async fn drain_control_auth_reject_rejects_trailing_mode_a_auth_reject_after_mode_b_control() {
    use core_client::host_session::HostTransportAcceptor;
    use core_proto::AuthReject;
    use core_transport::{
        Transport, TransportConnectConfig, TransportConnector, TransportError, TransportMessage,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    struct DrainTestTransport {
        inner: Box<dyn Transport>,
        armed: AtomicBool,
        media_errored: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl Transport for DrainTestTransport {
        fn kind(&self) -> TransportKind {
            self.inner.kind()
        }
        fn conn_id(&self) -> u64 {
            self.inner.conn_id()
        }
        fn initial_control_status(&self) -> core_proto::RelayStatus {
            self.inner.initial_control_status()
        }
        fn is_media_open(&self) -> bool {
            self.inner.is_media_open()
        }
        async fn send(
            &self,
            channel: Channel,
            record: &[u8],
        ) -> Result<core_transport::SendMetrics, TransportError> {
            let res = self.inner.send(channel, record).await;
            // First Mode B Control frame sent by Client after open_media() is RequestIdr.
            if channel == Channel::Control && record.first() == Some(&(EnvelopeKind::Aead as u8)) {
                self.armed.store(true, Ordering::Release);
            }
            res
        }
        async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
            match channel {
                Channel::Media => {
                    if self.armed.load(Ordering::Acquire) {
                        self.media_errored.notify_one();
                        return Err(TransportError::PeerDisconnected {
                            reason: "simulated media drop before control read".into(),
                        });
                    }
                    self.inner.recv(channel).await
                }
                Channel::Control => {
                    if self.armed.load(Ordering::Acquire) {
                        // Hold Control recv until Media has exited run_active_client_loop so both
                        // the Mode B Control frame and trailing Mode A AuthReject are read inside
                        // drain_control_auth_reject().
                        self.media_errored.notified().await;
                        self.media_errored.notify_one();
                    }
                    self.inner.recv(channel).await
                }
            }
        }
        async fn open_media(&self) -> Result<(), TransportError> {
            self.inner.open_media().await
        }
        async fn close_media(&self) -> Result<(), TransportError> {
            self.inner.close_media().await
        }
        fn stall_metrics(&self, channel: Channel) -> core_transport::StallMetrics {
            self.inner.stall_metrics(channel)
        }
        fn take_media_peak_stall_ms(&self) -> u64 {
            self.inner.take_media_peak_stall_ms()
        }
        async fn close(&self) -> Result<(), TransportError> {
            self.inner.close().await
        }
    }

    struct DrainTestConnector {
        inner: Arc<dyn TransportConnector>,
    }

    #[async_trait::async_trait]
    impl TransportConnector for DrainTestConnector {
        async fn connect_control(
            &self,
            config: TransportConnectConfig,
        ) -> Result<Box<dyn Transport>, TransportError> {
            let inner = self.inner.connect_control(config).await?;
            Ok(Box::new(DrainTestTransport {
                inner,
                armed: AtomicBool::new(false),
                media_errored: Arc::new(Notify::new()),
            }))
        }
    }

    let (endpoint, _) = make_endpoint_with_cert("tok");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-drain-smug", endpoint);

    let sb = MockSwitchboard::new();
    let acceptor = sb.host_acceptor();

    let host_task = tokio::spawn(async move {
        let transport = acceptor.accept_control().await.unwrap();
        let TransportMessage::WireRecord(hello_bytes) =
            transport.recv(Channel::Control).await.unwrap()
        else {
            panic!("expected AuthHello");
        };
        let hello_frame = core_client::decode_pre_auth_control(&hello_bytes).unwrap();
        let FramePayload::AuthHello(hello) = hello_frame.payload else {
            panic!("expected AuthHello payload");
        };
        let (hs, chal) =
            HostAuthHandshake::process_hello(&host_id, "room-drain-smug", &store, &hello).unwrap();
        let chal_wire =
            encode_cleartext(&Frame::new(1, 0, FramePayload::AuthChallenge(chal)).unwrap())
                .unwrap();
        transport.send(Channel::Control, &chal_wire).await.unwrap();

        let TransportMessage::WireRecord(confirm_bytes) =
            transport.recv(Channel::Control).await.unwrap()
        else {
            panic!("expected AuthConfirm");
        };
        let confirm_frame = core_client::decode_pre_auth_control(&confirm_bytes).unwrap();
        let FramePayload::AuthConfirm(confirm) = confirm_frame.payload else {
            panic!("expected AuthConfirm payload");
        };
        let keys = hs.process_confirm(&confirm).unwrap();
        let mut host_aead = AeadSession::new(keys, Direction::HostToClient);
        transport.open_media().await.unwrap();

        // Wait for Client's Mode B RequestIdr so Client is guaranteed in run_active_client_loop.
        let TransportMessage::WireRecord(idr_bytes) =
            transport.recv(Channel::Control).await.unwrap()
        else {
            panic!("expected RequestIdr");
        };
        let idr_frame = host_aead
            .decrypt_and_validate(Channel::Control, &idr_bytes)
            .unwrap();
        assert!(matches!(idr_frame.payload, FramePayload::RequestIdr(_)));

        // Send a valid Mode B Control frame followed immediately by a trailing Mode A AuthReject
        // in the same 100ms drain window.
        let mode_b_pong = host_aead
            .build_and_encrypt(
                Channel::Control,
                FramePayload::PingPong(PingPong {
                    is_pong: true,
                    timestamp_us: 0,
                }),
            )
            .unwrap();
        transport.send(Channel::Control, &mode_b_pong).await.unwrap();

        let trailing_mode_a_reject = encode_cleartext(
            &Frame::new(
                99,
                0,
                FramePayload::AuthReject(AuthReject {
                    code: AuthRejectCode::DeviceRevoked,
                    reason: "trailing-mode-a-after-mode-b".into(),
                }),
            )
            .unwrap(),
        )
        .unwrap();
        transport
            .send(Channel::Control, &trailing_mode_a_reject)
            .await
            .unwrap();

        let _ = transport.close().await;
    });

    let mut cfg = fast_session_config();
    cfg.transport_mode = TransportMode::ForceWss;
    cfg.enable_lan_probe = false;
    cfg.heartbeat_interval = Duration::from_secs(60);
    cfg.heartbeat_timeout = Duration::from_secs(120);
    cfg.reconnect.enabled = false;

    let wrapped_conn = Arc::new(DrainTestConnector {
        inner: sb.client_connector("tok"),
    });
    let (_ch, mut client_events, client_task) =
        ClientSession::connect(cred, client_id, wrapped_conn, cfg).unwrap();

    let mut saw_violation = false;
    let mut saw_auth_rejected = false;
    let mut saw_failed = false;
    while let Some(ev) = tokio::time::timeout(Duration::from_secs(2), client_events.recv())
        .await
        .unwrap()
    {
        match ev {
            SessionEvent::ProtocolViolation { channel, error } => {
                assert_eq!(channel, Channel::Control);
                assert!(error.contains("cleartext Mode A"), "unexpected error: {error}");
                saw_violation = true;
            }
            SessionEvent::AuthRejected { .. }
            | SessionEvent::StateChanged(SessionState::AuthRejected { .. }) => {
                saw_auth_rejected = true;
            }
            SessionEvent::StateChanged(SessionState::Failed { reason }) => {
                assert!(
                    reason.contains("cleartext Mode A"),
                    "unexpected fail reason: {reason}"
                );
                saw_failed = true;
                break;
            }
            _ => {}
        }
    }

    assert!(saw_violation, "expected ProtocolViolation for trailing Mode A AuthReject in drain");
    assert!(saw_failed, "expected SessionState::Failed for trailing Mode A AuthReject in drain");
    assert!(!saw_auth_rejected, "trailing Mode A AuthReject after Mode B Control must NOT be accepted");

    tokio::time::timeout(Duration::from_secs(2), client_task)
        .await
        .unwrap()
        .unwrap();
    host_task.await.unwrap();
    sb.close_acceptor();
}

#[tokio::test]
async fn session_replaced_fences_inflight_pframes_before_peer_authenticated() {
    let (endpoint, _) = make_endpoint_with_cert("tok");
    let host_id = IdentityKeypair::generate();
    let client_a_id = IdentityKeypair::generate();
    let client_b_id = IdentityKeypair::generate();

    let (mut store, cred_a) = seed_paired_trust(&host_id, &client_a_id, "room-fence", endpoint.clone());
    let mut mgr = HostPairingManager::new("room-fence", host_id.clone());
    let (_u, b2) = mgr
        .create_pairing_session_with_code("FENCE123".into(), endpoint.clone(), 2_000)
        .unwrap();
    let (chs_b, req_b) = ClientPairingHandshake::start(
        &client_b_id,
        "room-fence".into(),
        "ClientB".into(),
        &b2.pairing_code,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let resp_b = mgr.handle_pair_request(&req_b, 2_100, 200, &mut store);
    let secret_b = chs_b.finish(&resp_b).unwrap();
    let cred_b = ClientCredential {
        room_id: "room-fence".into(),
        host_id_pub: host_id.public_bytes(),
        trust_secret: secret_b,
        relay_config: endpoint,
        paired_at_sec: 200,
    };

    let sb = MockSwitchboard::new();
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));
    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-fence",
        host_id.clone(),
        trust_repo,
        sb.host_acceptor(),
        fast_session_config(),
    )
    .unwrap();

    let vcfg = VideoConfig {
        codec: core_proto::VideoCodec::H264,
        width: 320,
        height: 180,
        fps: 120,
        extradata: vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0, 0, 0, 1, 0x68, 0xce],
        is_dual_atlas: false,
    };

    let mut cfg = fast_session_config();
    cfg.reconnect.enabled = false;

    // Connect Client A and send initial VideoConfig + IDR
    let (mut cur_h, mut cur_ev, mut cur_task) = ClientSession::connect(
        cred_a.clone(),
        client_a_id.clone(),
        sb.client_connector("tok"),
        cfg.clone(),
    )
    .unwrap();
    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    host_handle.session().send_video_config(vcfg.clone()).await.unwrap();
    host_handle
        .session()
        .send_video_frame(VideoFrame {
            is_idr: true,
            data: vec![0, 0, 0, 1, 0x65, 0x01],
        })
        .await
        .unwrap();
    wait_for_event(&mut cur_ev, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::VideoFrame { .. })
    })
    .await;
    drop(cur_ev);

    // Background flood task continuously pushes P-frames until PeerAuthenticated pauses it,
    // intentionally racing SessionReplaced -> active_client swap -> router_task.
    let stop_flood = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pause_flood = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flood_handle = host_handle.session().clone();
    let flood_task = tokio::spawn({
        let stop = Arc::clone(&stop_flood);
        let pause = Arc::clone(&pause_flood);
        async move {
            while !stop.load(std::sync::atomic::Ordering::Acquire) {
                if !pause.load(std::sync::atomic::Ordering::Acquire) {
                    let _ = flood_handle
                        .send_video_frame(VideoFrame {
                            is_idr: false,
                            data: vec![0, 0, 0, 1, 0x41, 0x99],
                        })
                        .await;
                }
                tokio::time::sleep(Duration::from_micros(200)).await;
            }
        }
    });

    for round in 1..=15u32 {
        let (cred, id) = if round % 2 == 1 {
            (cred_b.clone(), client_b_id.clone())
        } else {
            (cred_a.clone(), client_a_id.clone())
        };
        let (next_h, mut next_ev, next_task) =
            ClientSession::connect(cred, id, sb.client_connector("tok"), cfg.clone()).unwrap();

        wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
            matches!(e, SessionEvent::PeerAuthenticated { .. })
        })
        .await;

        // Pause stale P-frame flood only AFTER PeerAuthenticated is delivered (simulating async lag),
        // then send VideoConfig + IDR for the replacing session.
        pause_flood.store(true, std::sync::atomic::Ordering::Release);
        host_handle.session().send_video_config(vcfg.clone()).await.unwrap();
        host_handle
            .session()
            .send_video_frame(VideoFrame {
                is_idr: true,
                data: vec![0, 0, 0, 1, 0x65, round as u8],
            })
            .await
            .unwrap();
        pause_flood.store(false, std::sync::atomic::Ordering::Release);

        let mut got_vcfg = false;
        let mut got_idr = false;
        tokio::time::timeout(Duration::from_secs(2), async {
            while !got_idr {
                if let Some(ev) = next_ev.recv().await {
                    match ev {
                        SessionEvent::VideoConfig(_) => {
                            got_vcfg = true;
                        }
                        SessionEvent::VideoFrame { frame, seq_id, .. } => {
                            assert!(
                                got_vcfg,
                                "round {round}: received VideoFrame(seq={seq_id}, is_idr={}) BEFORE VideoConfig",
                                frame.is_idr
                            );
                            assert!(
                                frame.is_idr,
                                "round {round}: received stale P-frame(seq={seq_id}) before IDR"
                            );
                            got_idr = true;
                        }
                        _ => {}
                    }
                }
            }
        })
        .await
        .unwrap();

        let _ = cur_h.disconnect().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), cur_task).await;
        cur_h = next_h;
        cur_task = next_task;
    }

    stop_flood.store(true, std::sync::atomic::Ordering::Release);
    let _ = flood_task.await;
    let _ = cur_h.disconnect().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), cur_task).await;
    host_handle.shutdown().await;
    sb.close_acceptor();
}

#[tokio::test]
async fn unknown_mode_b_control_frame_type_ignored_without_closing_session() {
    use core_proto::FRAME_HEADER_LEN;

    let (endpoint, _) = make_endpoint_with_cert("tok-unk");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-unk", endpoint);

    let sb = MockSwitchboard::new();
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));
    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-unk",
        host_id.clone(),
        trust_repo,
        sb.host_acceptor(),
        fast_session_config(),
    )
    .unwrap();

    // Perform raw 2-RTT handshake so we own the Mode B C2H Control key directly.
    use core_transport::TransportConnector;
    let raw_conn = sb
        .client_connector("tok-unk")
        .connect_control(core_transport::TransportConnectConfig::new(
            core_proto::Role::Client,
            "room-unk",
            4242,
            cred.relay_config.clone(),
        ))
        .await
        .unwrap();

    let (chs, hello) = ClientAuthHandshake::start(
        &client_id,
        "room-unk".into(),
        SessionConfig::default().capabilities,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let wire_hello =
        encode_cleartext(&Frame::new(1, 0, FramePayload::AuthHello(hello)).unwrap()).unwrap();
    raw_conn.send(Channel::Control, &wire_hello).await.unwrap();
    let core_transport::TransportMessage::WireRecord(chal_bytes) =
        raw_conn.recv(Channel::Control).await.unwrap()
    else {
        panic!("expected AuthChallenge");
    };
    let FramePayload::AuthChallenge(chal) =
        core_client::decode_pre_auth_control(&chal_bytes).unwrap().payload
    else {
        panic!("expected AuthChallenge payload");
    };
    let (confirm, keys) = chs.process_challenge(&chal, &cred.trust_secret).unwrap();
    let wire_confirm =
        encode_cleartext(&Frame::new(2, 0, FramePayload::AuthConfirm(confirm)).unwrap()).unwrap();
    raw_conn.send(Channel::Control, &wire_confirm).await.unwrap();

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;

    // 1. Send an AEAD-encrypted unknown FrameType 0x7E with nonce 0.
    let mut plaintext = [0u8; FRAME_HEADER_LEN + 4];
    plaintext[0] = 0x7E;
    plaintext[4..8].copy_from_slice(&1u32.to_be_bytes());
    plaintext[16..20].copy_from_slice(&4u32.to_be_bytes());
    plaintext[FRAME_HEADER_LEN..].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    let enc_unknown = core_proto::encrypt_record_with_nonce_and_suite(
        keys.key_for(Channel::Control, Direction::ClientToHost),
        keys.cipher_suite,
        Channel::Control,
        Direction::ClientToHost,
        0,
        &plaintext,
    )
    .unwrap();
    raw_conn.send(Channel::Control, &enc_unknown).await.unwrap();

    // 2. Session MUST stay open and process subsequent valid Mode B Control frames!
    let mut client_aead = AeadSession::new(keys, Direction::ClientToHost);
    // Advance client tx nonce past 0 so nonce=1 > 0.
    let _ = client_aead.build_and_encrypt(
        Channel::Control,
        FramePayload::PingPong(PingPong {
            is_pong: false,
            timestamp_us: 1,
        }),
    );
    let ping = client_aead
        .build_and_encrypt(
            Channel::Control,
            FramePayload::PingPong(PingPong {
                is_pong: false,
                timestamp_us: 999,
            }),
        )
        .unwrap();
    raw_conn.send(Channel::Control, &ping).await.unwrap();

    // Wait for matching Pong(999) from Host on the same connection.
    let got_pong = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(core_transport::TransportMessage::WireRecord(rec)) =
                raw_conn.recv(Channel::Control).await
            {
                if let Ok(frame) = client_aead.decrypt_and_validate(Channel::Control, &rec) {
                    if let FramePayload::PingPong(pp) = frame.payload {
                        if pp.is_pong && pp.timestamp_us == 999 {
                            return true;
                        }
                    }
                }
            }
        }
    })
    .await
    .unwrap();
    assert!(got_pong);

    let _ = raw_conn.close().await;
    host_handle.shutdown().await;
    sb.close_acceptor();
}

#[tokio::test]
async fn replaying_authenticated_unknown_mode_b_frame_rejected_immediately() {
    use core_proto::FRAME_HEADER_LEN;

    let (endpoint, _) = make_endpoint_with_cert("tok-unk-replay");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-unk-replay", endpoint);

    let sb = MockSwitchboard::new();
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));
    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-unk-replay",
        host_id.clone(),
        trust_repo,
        sb.host_acceptor(),
        fast_session_config(),
    )
    .unwrap();

    use core_transport::TransportConnector;
    let raw_conn = sb
        .client_connector("tok-unk-replay")
        .connect_control(core_transport::TransportConnectConfig::new(
            core_proto::Role::Client,
            "room-unk-replay",
            4243,
            cred.relay_config.clone(),
        ))
        .await
        .unwrap();

    let (chs, hello) = ClientAuthHandshake::start(
        &client_id,
        "room-unk-replay".into(),
        SessionConfig::default().capabilities,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let wire_hello =
        encode_cleartext(&Frame::new(1, 0, FramePayload::AuthHello(hello)).unwrap()).unwrap();
    raw_conn.send(Channel::Control, &wire_hello).await.unwrap();
    let core_transport::TransportMessage::WireRecord(chal_bytes) =
        raw_conn.recv(Channel::Control).await.unwrap()
    else {
        panic!("expected AuthChallenge");
    };
    let FramePayload::AuthChallenge(chal) =
        core_client::decode_pre_auth_control(&chal_bytes).unwrap().payload
    else {
        panic!("expected AuthChallenge payload");
    };
    let (confirm, keys) = chs.process_challenge(&chal, &cred.trust_secret).unwrap();
    let wire_confirm =
        encode_cleartext(&Frame::new(2, 0, FramePayload::AuthConfirm(confirm)).unwrap()).unwrap();
    raw_conn.send(Channel::Control, &wire_confirm).await.unwrap();

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;

    // 1. Send an AEAD-valid unknown FrameType 0x7E with nonce 0 -> ignored without closing session.
    let mut plaintext = [0u8; FRAME_HEADER_LEN + 4];
    plaintext[0] = 0x7E;
    plaintext[4..8].copy_from_slice(&1u32.to_be_bytes());
    plaintext[16..20].copy_from_slice(&4u32.to_be_bytes());
    plaintext[FRAME_HEADER_LEN..].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    let enc_unknown = core_proto::encrypt_record_with_nonce_and_suite(
        keys.key_for(Channel::Control, Direction::ClientToHost),
        keys.cipher_suite,
        Channel::Control,
        Direction::ClientToHost,
        0,
        &plaintext,
    )
    .unwrap();
    raw_conn.send(Channel::Control, &enc_unknown).await.unwrap();

    // 2. Immediately replay the exact same 0x7E wire bytes (same nonce=0, before any valid frame)
    //    -> MUST be rejected immediately as ReplayNonce -> ProtocolViolation + session termination.
    raw_conn.send(Channel::Control, &enc_unknown).await.unwrap();

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(
            e,
            SessionEvent::ProtocolViolation {
                channel: Channel::Control,
                ..
            }
        )
    })
    .await;

    let close_res = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match raw_conn.recv(Channel::Control).await {
                Err(_) => return true,
                Ok(core_transport::TransportMessage::RelayNotice(_)) => return true,
                Ok(core_transport::TransportMessage::WireRecord(_)) => continue,
            }
        }
    })
    .await
    .unwrap();
    assert!(close_res);

    let _ = raw_conn.close().await;
    host_handle.shutdown().await;
    sb.close_acceptor();
}

#[tokio::test]
async fn pair_from_bundle_uri_retries_transient_errors_and_fails_immediately_on_fatal() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;
    use core_transport::{Transport, TransportConnectConfig, TransportConnector, TransportError};

    struct FlakyPairConnector {
        inner: Arc<dyn TransportConnector>,
        calls: AtomicUsize,
        seen_conn_ids: StdMutex<Vec<u64>>,
        fail_until: usize,
    }

    #[async_trait::async_trait]
    impl TransportConnector for FlakyPairConnector {
        async fn connect_control(
            &self,
            config: TransportConnectConfig,
        ) -> Result<Box<dyn Transport>, TransportError> {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            self.seen_conn_ids.lock().unwrap().push(config.conn_id);
            if idx < self.fail_until {
                if idx == 0 {
                    return Err(TransportError::PeerDisconnected {
                        reason: "transient pre-pair drop".into(),
                    });
                }
                return Err(TransportError::WebSocket("transient ws reset".into()));
            }
            self.inner.connect_control(config).await
        }
    }

    let (endpoint, _) = make_endpoint_with_cert("pair-retry-tok");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::new());
    let cred_store = InMemoryCredentialStore::new();

    let sb = MockSwitchboard::new();
    let (host_handle, _host_events, _host_task) = HostSessionManager::start(
        "room-pair-retry",
        host_id.clone(),
        trust_repo,
        sb.host_acceptor(),
        fast_session_config(),
    )
    .unwrap();

    // 1. Transient errors on attempts 1 and 2 recover cleanly on attempt 3 with fresh conn_ids.
    let (pair_uri, bundle) = host_handle.create_pairing_session(endpoint.clone()).unwrap();
    let flaky = Arc::new(FlakyPairConnector {
        inner: sb.client_connector("pair-retry-tok"),
        calls: AtomicUsize::new(0),
        seen_conn_ids: StdMutex::new(Vec::new()),
        fail_until: 2,
    });
    let cred = pair_from_bundle_uri(
        &pair_uri,
        &client_id,
        "RetryPixel",
        flaky.clone(),
        &cred_store,
        &fast_session_config(),
    )
    .await
    .expect("transient pairing errors should succeed within 3 attempts");
    assert_eq!(cred.room_id, "room-pair-retry");
    assert_eq!(flaky.calls.load(Ordering::SeqCst), 3);
    let cids = flaky.seen_conn_ids.lock().unwrap().clone();
    assert_eq!(cids.len(), 3);
    assert!(cids.iter().all(|&cid| cid != 0));
    assert_ne!(cids[0], cids[1]);
    assert_ne!(cids[1], cids[2]);
    assert_ne!(cids[0], cids[2]);

    // 1b. TransportError::Closed (ClientError::Closed) retries up to 3 attempts:
    //     - 2 Closed failures recover on attempt 3 with fresh conn_ids;
    //     - 3 Closed failures exhaust at exactly 3 attempts and return ClientError::Closed.
    struct ClosedPairConnector {
        inner: Arc<dyn TransportConnector>,
        calls: AtomicUsize,
        seen_conn_ids: StdMutex<Vec<u64>>,
        fail_until: usize,
    }

    #[async_trait::async_trait]
    impl TransportConnector for ClosedPairConnector {
        async fn connect_control(
            &self,
            config: TransportConnectConfig,
        ) -> Result<Box<dyn Transport>, TransportError> {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            self.seen_conn_ids.lock().unwrap().push(config.conn_id);
            if idx < self.fail_until {
                return Err(TransportError::Closed);
            }
            self.inner.connect_control(config).await
        }
    }

    let (closed_uri, closed_bundle) = host_handle.create_pairing_session(endpoint.clone()).unwrap();
    let closed_recover = Arc::new(ClosedPairConnector {
        inner: sb.client_connector("pair-retry-tok"),
        calls: AtomicUsize::new(0),
        seen_conn_ids: StdMutex::new(Vec::new()),
        fail_until: 2,
    });
    let cred_closed = pair_from_bundle_uri(
        &closed_uri,
        &client_id,
        "ClosedRecoverPixel",
        closed_recover.clone(),
        &cred_store,
        &fast_session_config(),
    )
    .await
    .expect("TransportError::Closed should retry and recover on attempt 3");
    assert_eq!(cred_closed.room_id, "room-pair-retry");
    assert_eq!(closed_recover.calls.load(Ordering::SeqCst), 3);
    let closed_cids = closed_recover.seen_conn_ids.lock().unwrap().clone();
    assert_eq!(closed_cids.len(), 3);
    assert!(closed_cids.iter().all(|&cid| cid != 0));
    assert_ne!(closed_cids[0], closed_cids[1]);
    assert_ne!(closed_cids[1], closed_cids[2]);

    let (_closed_uri_2, _) = host_handle.create_pairing_session(endpoint.clone()).unwrap();
    let closed_exhaust_uri = core_proto::PairingBundle {
        room_id: "room-pair-retry".into(),
        pairing_code: closed_bundle.pairing_code,
        host_id_pub: host_id.public_bytes(),
        relay_config: endpoint.clone(),
    }
    .to_uri()
    .unwrap();
    let closed_exhaust = Arc::new(ClosedPairConnector {
        inner: sb.client_connector("pair-retry-tok"),
        calls: AtomicUsize::new(0),
        seen_conn_ids: StdMutex::new(Vec::new()),
        fail_until: 5,
    });
    let err_closed = pair_from_bundle_uri(
        &closed_exhaust_uri,
        &client_id,
        "ClosedExhaustPixel",
        closed_exhaust.clone(),
        &cred_store,
        &fast_session_config(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err_closed, ClientError::Closed));
    assert_eq!(closed_exhaust.calls.load(Ordering::SeqCst), 3);

    // 2. Fatal errors fail immediately on attempt 1 (no 250ms retry backoff).
    // 2a. InvalidConfig (empty relay_token) -> 0 transport attempts.
    let mut bad_ep = endpoint.clone();
    bad_ep.relay_token = String::new();
    let empty_tok_uri = core_proto::PairingBundle {
        room_id: "room-pair-retry".into(),
        pairing_code: bundle.pairing_code.clone(),
        host_id_pub: host_id.public_bytes(),
        relay_config: bad_ep,
    }
    .to_uri()
    .unwrap();
    let conn_zero = Arc::new(FlakyPairConnector {
        inner: sb.client_connector("pair-retry-tok"),
        calls: AtomicUsize::new(0),
        seen_conn_ids: StdMutex::new(Vec::new()),
        fail_until: 0,
    });
    let err_cfg = pair_from_bundle_uri(
        &empty_tok_uri,
        &client_id,
        "FatalCfg",
        conn_zero.clone(),
        &cred_store,
        &fast_session_config(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err_cfg, ClientError::InvalidConfig(_)));
    assert_eq!(conn_zero.calls.load(Ordering::SeqCst), 0);

    // 2b. RelayAuthRejected -> 1 attempt, immediate failure.
    let mut wrong_tok_ep = endpoint.clone();
    wrong_tok_ep.relay_token = "wrong-token".into();
    let wrong_tok_uri = core_proto::PairingBundle {
        room_id: "room-pair-retry".into(),
        pairing_code: bundle.pairing_code,
        host_id_pub: host_id.public_bytes(),
        relay_config: wrong_tok_ep,
    }
    .to_uri()
    .unwrap();
    let conn_auth = Arc::new(FlakyPairConnector {
        inner: sb.client_connector("pair-retry-tok"),
        calls: AtomicUsize::new(0),
        seen_conn_ids: StdMutex::new(Vec::new()),
        fail_until: 0,
    });
    let err_auth = pair_from_bundle_uri(
        &wrong_tok_uri,
        &client_id,
        "FatalAuth",
        conn_auth.clone(),
        &cred_store,
        &fast_session_config(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err_auth, ClientError::RelayAuthRejected(_)));
    assert_eq!(conn_auth.calls.load(Ordering::SeqCst), 1);

    // 2c. PairingFailed (wrong pairing code) -> 1 attempt, immediate failure.
    let (_fresh_uri, fresh_bundle) = host_handle.create_pairing_session(endpoint).unwrap();
    let wrong_code_uri = core_proto::PairingBundle {
        room_id: fresh_bundle.room_id,
        pairing_code: "WRONG999".into(),
        host_id_pub: host_id.public_bytes(),
        relay_config: fresh_bundle.relay_config,
    }
    .to_uri()
    .unwrap();
    let conn_code = Arc::new(FlakyPairConnector {
        inner: sb.client_connector("pair-retry-tok"),
        calls: AtomicUsize::new(0),
        seen_conn_ids: StdMutex::new(Vec::new()),
        fail_until: 0,
    });
    let err_code = pair_from_bundle_uri(
        &wrong_code_uri,
        &client_id,
        "FatalCode",
        conn_code.clone(),
        &cred_store,
        &fast_session_config(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err_code, ClientError::PairingFailed(_)));
    assert_eq!(conn_code.calls.load(Ordering::SeqCst), 1);

    host_handle.shutdown().await;
    sb.close_acceptor();
}

#[tokio::test]
async fn real_host_session_manager_and_relay_server_quic_first_before_host2_standby_race() {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use core_client::pair_over_transport;
    use core_proto::{
        RelayRegisterPacket, Role, MAX_RELAY_REGISTER_LEN, RELAY_REGISTER_HEADER_LEN,
    };
    use core_transport::{
        AutoTransport, DefaultTransportConnector, NetworkRouteCache, Transport,
        TransportConnectConfig, TransportConnector, TransportError, TransportKind, TransportMode,
    };
    use relay_server::hub::RelayHub;
    use relay_server::wss::run_wss_listener;
    use sha2::{Digest, Sha256};

    // Build self-signed TLS cert + server configs for real RelayHub WSS & QUIC listeners.
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into(), "localhost".into()]).unwrap();
    let cert_der = rustls::pki_types::CertificateDer::from(cert.der().to_vec());
    let key_der = rustls::pki_types::PrivateKeyDer::from(
        rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der()),
    );
    let tls_sha256: [u8; 32] = Sha256::digest(cert_der.as_ref()).into();

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut wss_tls = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der.clone()], key_der.clone_key())
        .unwrap();
    wss_tls.alpn_protocols = vec![b"http/1.1".to_vec()];

    let mut quic_tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap();
    quic_tls.alpn_protocols = vec![b"rp-quic-v1".to_vec()];
    let quic_srv_cfg = quinn::ServerConfig::with_crypto(Arc::new(
        quinn::crypto::rustls::QuicServerConfig::try_from(quic_tls).unwrap(),
    ));
    let quic_ep = quinn::Endpoint::server(
        quic_srv_cfg,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
    )
    .unwrap();
    let quic_addr = quic_ep.local_addr().unwrap();

    let tcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wss_addr = tcp_listener.local_addr().unwrap();

    let hub = RelayHub::new("race-tok".to_string());
    let (relay_shutdown_tx, relay_shutdown_rx) = tokio::sync::watch::channel(false);

    let wss_task = tokio::spawn(run_wss_listener(
        tcp_listener,
        Arc::new(wss_tls),
        Arc::clone(&hub),
        "/v1/connect".to_string(),
        relay_shutdown_rx.clone(),
    ));

    // QUIC relay task backed by the exact same `RelayHub`, delaying the initial "RR" reply on
    // Client `conn_id == 5555` past `quic_hard_cutoff_ms` (120ms) so `C_q` pairs `h1` FIRST,
    // hedged WSS (`C_w != 5555`) lands in `room.pending_clients`, and `AutoTransport` drops `C_q`.
    let q_hub = Arc::clone(&hub);
    let mut q_shutdown_rx = relay_shutdown_rx;
    let q_ep_task = quic_ep.clone();
    let quic_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = q_shutdown_rx.changed() => {
                    if *q_shutdown_rx.borrow() {
                        q_ep_task.close(0u32.into(), b"shutdown");
                        break;
                    }
                }
                inc = q_ep_task.accept() => {
                    let Some(inc) = inc else { break; };
                    let hub = Arc::clone(&q_hub);
                    tokio::spawn(async move {
                        let Ok(conn) = inc.await else { return; };
                        let (q_id, _dgram_peer_rx) = hub.register_quic_connection(conn.clone());
                        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                            let hub = Arc::clone(&hub);
                            tokio::spawn(async move {
                                let mut hdr = [0u8; RELAY_REGISTER_HEADER_LEN];
                                if recv.read_exact(&mut hdr).await.is_err() {
                                    return;
                                }
                                let payload_len = u16::from_be_bytes([hdr[5], hdr[6]]) as usize;
                                if payload_len > MAX_RELAY_REGISTER_LEN {
                                    return;
                                }
                                let mut full = Vec::with_capacity(RELAY_REGISTER_HEADER_LEN + payload_len);
                                full.extend_from_slice(&hdr);
                                if payload_len > 0 {
                                    let mut body = vec![0u8; payload_len];
                                    if recv.read_exact(&mut body).await.is_err() {
                                        return;
                                    }
                                    full.extend_from_slice(&body);
                                }
                                let Ok(pkt) = RelayRegisterPacket::decode(&full) else {
                                    return;
                                };
                                let reg = hub.register_with_transport(&pkt, Some(q_id));
                                // Delay RR reply for the racing QUIC probe (`conn_id == 5555`) so
                                // AutoTransport hedges to WSS (`40ms`) and drops `quic_fut` (`120ms`)
                                // AFTER `C_q` already paired `h1` on `RelayHub`!
                                if pkt.role == Role::Client && pkt.payload.conn_id == 5555 {
                                    let mut buf = [0u8; 64];
                                    tokio::select! {
                                        _ = tokio::time::sleep(Duration::from_millis(350)) => {}
                                        _ = recv.read(&mut buf) => {}
                                    }
                                    hub.unregister(reg.peer_id);
                                    let _ = send.finish();
                                    return;
                                }
                                if let Ok(init) = reg.initial_reply.encode() {
                                    let _ = send.write_all(&init).await;
                                }
                                if !reg.accepted {
                                    hub.unregister(reg.peer_id);
                                    let _ = send.finish();
                                    return;
                                }
                                let peer_id = reg.peer_id;
                                let mut rx = reg.rx;
                                let target_slot = reg.target_slot;
                                let channel = pkt.channel;
                                let writer = tokio::spawn(async move {
                                    use relay_server::hub::RelayOutbound;
                                    while let Some(out) = rx.recv().await {
                                        match out {
                                            RelayOutbound::InitialReply(rr) => {
                                                if let Ok(b) = rr.encode() {
                                                    if send.write_all(&b).await.is_err() { break; }
                                                }
                                            }
                                            RelayOutbound::NoticeReply(rr) => {
                                                if channel == core_proto::Channel::Control {
                                                    if let Ok(b) = rr.encode() {
                                                        if let Ok(f) = core_proto::encode_quic_record(&b) {
                                                            if send.write_all(&f).await.is_err() { break; }
                                                        }
                                                    }
                                                }
                                            }
                                            RelayOutbound::Data(bytes) => {
                                                if let Ok(f) = core_proto::encode_quic_record(&bytes) {
                                                    if send.write_all(&f).await.is_err() { break; }
                                                }
                                            }
                                            RelayOutbound::Close(maybe_rr) => {
                                                if channel == core_proto::Channel::Control {
                                                    if let Some(rr) = maybe_rr {
                                                        if let Ok(b) = rr.encode() {
                                                            if let Ok(f) = core_proto::encode_quic_record(&b) {
                                                                let _ = send.write_all(&f).await;
                                                            }
                                                        }
                                                    }
                                                }
                                                let _ = send.finish();
                                                break;
                                            }
                                        }
                                    }
                                });
                                loop {
                                    let mut lbuf = [0u8; 4];
                                    if recv.read_exact(&mut lbuf).await.is_err() {
                                        break;
                                    }
                                    let rlen = u32::from_be_bytes(lbuf) as usize;
                                    if rlen > core_proto::MAX_WIRE_RECORD_LEN {
                                        break;
                                    }
                                    let mut body = vec![0u8; rlen];
                                    if recv.read_exact(&mut body).await.is_err() {
                                        break;
                                    }
                                    let bytes = bytes::Bytes::from(body);
                                    if let Some(peer_tx) = hub.take_forward_target(&target_slot, &bytes) {
                                        let _ = peer_tx.send(relay_server::hub::RelayOutbound::Data(bytes)).await;
                                    }
                                }
                                hub.unregister(peer_id);
                                writer.abort();
                            });
                        }
                        hub.unregister_quic_connection(q_id);
                    });
                }
            }
        }
    });

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: Some(quic_addr.to_string()),
        relay_token: "race-tok".into(),
        tls_sha256: Some(tls_sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };

    // Signal once `h1` (`conn_id == 0`) has registered on `RelayHub` via `WssTransport`.
    struct HostStandbySignalConnector {
        inner: DefaultTransportConnector,
        calls: AtomicUsize,
        h1_ready_tx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait::async_trait]
    impl TransportConnector for HostStandbySignalConnector {
        async fn connect_control(
            &self,
            config: TransportConnectConfig,
        ) -> Result<Box<dyn Transport>, TransportError> {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            let tr = self.inner.connect_control(config).await?;
            if idx == 0 {
                if let Some(tx) = self.h1_ready_tx.lock().await.take() {
                    let _ = tx.send(());
                }
            }
            Ok(tr)
        }
    }

    // Wrap `RelayHostAcceptor` so the 2nd `accept_control()` (`h2` standby) lags by 180ms,
    // forcing hedged WSS (`C_w != 5555`) into `room.pending_clients` before `h2` arrives!
    struct LaggingSecondStandbyAcceptor {
        inner: RelayHostAcceptor,
        accept_calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl core_client::HostTransportAcceptor for LaggingSecondStandbyAcceptor {
        async fn accept_control(&self) -> Result<Box<dyn Transport>, ClientError> {
            let idx = self.accept_calls.fetch_add(1, Ordering::SeqCst);
            if idx == 1 {
                tokio::time::sleep(Duration::from_millis(180)).await;
            }
            self.inner.accept_control().await
        }
    }

    let (h1_ready_tx, h1_ready_rx) = tokio::sync::oneshot::channel();
    let host_connector = Arc::new(HostStandbySignalConnector {
        inner: DefaultTransportConnector::new(Arc::new(NetworkRouteCache::default())),
        calls: AtomicUsize::new(0),
        h1_ready_tx: tokio::sync::Mutex::new(Some(h1_ready_tx)),
    });
    let host_acceptor = Arc::new(LaggingSecondStandbyAcceptor {
        inner: RelayHostAcceptor::new(
            "room-h2-race",
            endpoint.clone(),
            host_connector,
            TransportMode::ForceWss,
        ),
        accept_calls: AtomicUsize::new(0),
    });

    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::new());
    let cred_store = InMemoryCredentialStore::new();

    let (host_handle, mut host_events, _host_task) = HostSessionManager::start(
        "room-h2-race",
        host_id.clone(),
        trust_repo,
        host_acceptor,
        fast_session_config(),
    )
    .unwrap();

    // Ensure `h1` standby is registered on `RelayHub` before launching Client `AutoTransport`.
    tokio::time::timeout(Duration::from_secs(3), h1_ready_rx)
        .await
        .expect("h1 standby should register on RelayHub")
        .unwrap();

    let (_pair_uri, bundle) = host_handle.create_pairing_session(endpoint.clone()).unwrap();

    // Single-shot `AutoTransport` (`conn_id = 5555`, `hedge = 40ms`, `hard_cutoff = 120ms`, `budget = 200ms`)
    // followed by single-shot `pair_over_transport` (NO outer retry loop!).
    let route_cache = NetworkRouteCache::new(Duration::from_secs(600));
    let mut c_cfg = TransportConnectConfig::new(Role::Client, "room-h2-race", 5555, endpoint.clone());
    c_cfg.mode = TransportMode::Auto;
    c_cfg.quic_hedge_delay_ms = 40;
    c_cfg.quic_hard_cutoff_ms = 120;
    c_cfg.quic_fallback_budget_ms = 200;

    let tr = AutoTransport::connect(c_cfg, &route_cache)
        .await
        .expect("AutoTransport should fall back to WSS cleanly");
    assert_eq!(tr.kind(), TransportKind::Wss);
    assert_ne!(tr.conn_id(), 5555);
    assert_ne!(tr.conn_id(), 0);

    let cred = pair_over_transport(
        tr.as_ref(),
        &client_id,
        &bundle,
        "SingleShotRacePhone",
        &cred_store,
        Duration::from_secs(5),
    )
    .await
    .expect("single-shot pair_over_transport MUST succeed under lagging h2 standby promotion race");
    assert_eq!(cred.room_id, "room-h2-race");
    assert_eq!(cred.host_id_pub, host_id.public_bytes());
    let _ = tr.close().await;

    wait_for_event(&mut host_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::DevicePaired(_))
    })
    .await;

    // Wait past the 180ms h2 delay and verify subsequent E2EE ClientSession + Media also connects cleanly.
    tokio::time::sleep(Duration::from_millis(220)).await;
    let (client_handle, mut client_events, _client_task) = ClientSession::connect(
        cred,
        client_id,
        Arc::new(DefaultTransportConnector::new(Arc::new(
            NetworkRouteCache::default(),
        ))),
        fast_session_config(),
    )
    .unwrap();
    wait_for_event(&mut client_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    client_handle.disconnect().await.unwrap();
    host_handle.shutdown().await;
    let _ = relay_shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), wss_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), quic_task).await;
}

#[tokio::test]
async fn probe_6_real_media_eof_vs_control_notice() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use core_client::pair_over_transport;
    use core_proto::{LanCandidates, RelayStatus, Role};
    use core_transport::{
        DefaultTransportConnector, NetworkRouteCache, SendMetrics, StallMetrics, Transport,
        TransportConnectConfig, TransportConnector, TransportError, TransportKind,
        TransportMessage, TransportMode,
    };
    use relay_server::hub::RelayHub;
    use relay_server::wss::run_wss_listener;
    use sha2::{Digest, Sha256};

    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into(), "localhost".into()]).unwrap();
    let cert_der = rustls::pki_types::CertificateDer::from(cert.der().to_vec());
    let key_der = rustls::pki_types::PrivateKeyDer::from(
        rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der()),
    );
    let tls_sha256: [u8; 32] = Sha256::digest(cert_der.as_ref()).into();

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut wss_tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap();
    wss_tls.alpn_protocols = vec![b"http/1.1".to_vec()];

    let tcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wss_addr = tcp_listener.local_addr().unwrap();

    let hub = RelayHub::new("probe6-tok".to_string());
    let (relay_shutdown_tx, relay_shutdown_rx) = tokio::sync::watch::channel(false);
    let wss_task = tokio::spawn(run_wss_listener(
        tcp_listener,
        Arc::new(wss_tls),
        Arc::clone(&hub),
        "/v1/connect".to_string(),
        relay_shutdown_rx,
    ));

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: None,
        relay_token: "probe6-tok".into(),
        tls_sha256: Some(tls_sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };

    struct ControlRecvJitterTransport {
        inner: Box<dyn Transport>,
        jitter: Duration,
    }

    #[async_trait::async_trait]
    impl Transport for ControlRecvJitterTransport {
        fn kind(&self) -> TransportKind {
            self.inner.kind()
        }
        fn conn_id(&self) -> u64 {
            self.inner.conn_id()
        }
        fn initial_control_status(&self) -> RelayStatus {
            self.inner.initial_control_status()
        }
        fn is_media_open(&self) -> bool {
            self.inner.is_media_open()
        }
        async fn send(
            &self,
            channel: Channel,
            record: &[u8],
        ) -> Result<SendMetrics, TransportError> {
            self.inner.send(channel, record).await
        }
        async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
            if channel == Channel::Control && self.inner.is_media_open() {
                tokio::time::sleep(self.jitter).await;
            }
            self.inner.recv(channel).await
        }
        async fn open_media(&self) -> Result<(), TransportError> {
            self.inner.open_media().await
        }
        async fn close_media(&self) -> Result<(), TransportError> {
            self.inner.close_media().await
        }
        fn stall_metrics(&self, channel: Channel) -> StallMetrics {
            self.inner.stall_metrics(channel)
        }
        fn take_media_peak_stall_ms(&self) -> u64 {
            self.inner.take_media_peak_stall_ms()
        }
        async fn try_lan_upgrade(
            &self,
            candidates: LanCandidates,
        ) -> Result<Option<TransportKind>, TransportError> {
            self.inner.try_lan_upgrade(candidates).await
        }
        fn local_lan_candidates(&self) -> Option<LanCandidates> {
            self.inner.local_lan_candidates()
        }
        async fn close(&self) -> Result<(), TransportError> {
            self.inner.close().await
        }
    }

    struct HostStandbySignalConnector {
        inner: DefaultTransportConnector,
        calls: AtomicUsize,
        h1_ready_tx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait::async_trait]
    impl TransportConnector for HostStandbySignalConnector {
        async fn connect_control(
            &self,
            config: TransportConnectConfig,
        ) -> Result<Box<dyn Transport>, TransportError> {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            let tr = self.inner.connect_control(config).await?;
            if idx == 0 {
                if let Some(tx) = self.h1_ready_tx.lock().await.take() {
                    let _ = tx.send(());
                }
            }
            Ok(tr)
        }
    }

    struct Probe6Acceptor {
        inner: RelayHostAcceptor,
        accept_calls: AtomicUsize,
        h2_delay: Duration,
        ctrl_jitter: Duration,
    }

    #[async_trait::async_trait]
    impl core_client::HostTransportAcceptor for Probe6Acceptor {
        async fn accept_control(&self) -> Result<Box<dyn Transport>, ClientError> {
            let idx = self.accept_calls.fetch_add(1, Ordering::SeqCst);
            if idx == 1 {
                // Delay h2 standby > 2s so it cannot mask a dropped promotion on h1.
                tokio::time::sleep(self.h2_delay).await;
            }
            let tr = self.inner.accept_control().await?;
            if idx == 0 {
                Ok(Box::new(ControlRecvJitterTransport {
                    inner: tr,
                    jitter: self.ctrl_jitter,
                }))
            } else {
                Ok(tr)
            }
        }
    }

    let host_id = IdentityKeypair::generate();
    let client1_id = IdentityKeypair::generate();
    let client2_id = IdentityKeypair::generate();
    let (store, cred1) = seed_paired_trust(&host_id, &client1_id, "room-probe6", endpoint.clone());

    let (h1_ready_tx, h1_ready_rx) = tokio::sync::oneshot::channel();
    let host_connector = Arc::new(HostStandbySignalConnector {
        inner: DefaultTransportConnector::new(Arc::new(NetworkRouteCache::default())),
        calls: AtomicUsize::new(0),
        h1_ready_tx: tokio::sync::Mutex::new(Some(h1_ready_tx)),
    });
    let host_acceptor = Arc::new(Probe6Acceptor {
        inner: RelayHostAcceptor::new(
            "room-probe6",
            endpoint.clone(),
            host_connector,
            TransportMode::ForceWss,
        ),
        accept_calls: AtomicUsize::new(0),
        h2_delay: Duration::from_millis(2_500),
        ctrl_jitter: Duration::from_millis(15),
    });

    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));
    let cred_store = InMemoryCredentialStore::new();
    let (host_handle, mut host_events, _host_task) = HostSessionManager::start(
        "room-probe6",
        host_id.clone(),
        trust_repo,
        host_acceptor,
        fast_session_config(),
    )
    .unwrap();

    tokio::time::timeout(Duration::from_secs(3), h1_ready_rx)
        .await
        .expect("h1 standby should register on RelayHub")
        .unwrap();

    // 1. Client1 authenticates and opens Channel::Media on h1.
    let mut c1_cfg = fast_session_config();
    c1_cfg.transport_mode = TransportMode::ForceWss;
    c1_cfg.reconnect.enabled = false;
    let client_connector = Arc::new(DefaultTransportConnector::new(Arc::new(
        NetworkRouteCache::default(),
    )));
    let (client1_handle, mut client1_events, _c1_task) = ClientSession::connect(
        cred1,
        client1_id,
        Arc::clone(&client_connector) as Arc<dyn TransportConnector>,
        c1_cfg,
    )
    .unwrap();

    wait_for_event(&mut client1_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;
    wait_for_event(&mut host_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;

    // 2. Client2 connects while Client1 is active and h2 is delayed 2.5s -> lands in pending_clients.
    let (_pair_uri, bundle2) = host_handle.create_pairing_session(endpoint.clone()).unwrap();
    let mut c2_cfg = TransportConnectConfig::new(Role::Client, "room-probe6", 9002, endpoint);
    c2_cfg.mode = TransportMode::ForceWss;
    let tr2 = client_connector
        .connect_control(c2_cfg)
        .await
        .expect("Client2 should register as RegisteredWaiting");
    assert_eq!(tr2.initial_control_status(), RelayStatus::RegisteredWaiting);

    // 3. Re-arm Host's Control recv branch right into its 15ms jitter window, then disconnect Client1
    //    so RelayHub closes h1_media before h1_ctrl reads PeerDisconnected + PeerPaired.
    client1_handle
        .send_media_ack(MediaAck {
            last_decoded_seq: 1,
            decode_ms: 2,
            recv_queue_depth: 0,
        })
        .await
        .unwrap();
    wait_for_event(&mut host_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::MediaAck(_))
    })
    .await;

    client1_handle.disconnect().await.unwrap();

    // 4. Client2 must pair cleanly on promoted h1 without PeerDisconnected("host disconnected") bounce.
    let cred2 = pair_over_transport(
        tr2.as_ref(),
        &client2_id,
        &bundle2,
        "Probe6Client2",
        &cred_store,
        Duration::from_secs(2),
    )
    .await
    .expect("Client2 must be promoted cleanly without PeerDisconnected bounce when Media EOF precedes Control notice");
    assert_eq!(cred2.room_id, "room-probe6");
    assert_eq!(cred2.host_id_pub, host_id.public_bytes());

    let _ = tr2.close().await;
    wait_for_event(&mut host_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::DevicePaired(_))
    })
    .await;

    // 5. Verify Client2 can subsequently open a full E2EE + Media session cleanly once h2 registers.
    let mut c2_sess_cfg = fast_session_config();
    c2_sess_cfg.transport_mode = TransportMode::ForceWss;
    c2_sess_cfg.reconnect.enabled = false;
    c2_sess_cfg.peer_wait_timeout = Duration::from_secs(5);
    c2_sess_cfg.handshake_timeout = Duration::from_secs(5);
    let (client2_handle, mut client2_events, _c2_task) = ClientSession::connect(
        cred2,
        client2_id,
        client_connector,
        c2_sess_cfg,
    )
    .unwrap();
    wait_for_event(&mut client2_events, Duration::from_secs(5), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    client2_handle.disconnect().await.unwrap();
    host_handle.shutdown().await;
    let _ = relay_shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), wss_task).await;
}

#[tokio::test]
async fn host_session_media_stall_does_not_freeze_control_heartbeat_or_revoke() {
    use core_proto::{LanCandidates, RelayStatus};
    use core_transport::{
        SendMetrics, StallMetrics, Transport, TransportError, TransportMessage,
    };
    use tokio::sync::Notify;

    struct MediaStallTransport {
        inner: Box<dyn Transport>,
        stall_media_send: Arc<std::sync::atomic::AtomicBool>,
        drop_ctrl_rx: Arc<std::sync::atomic::AtomicBool>,
        unblock_notify: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl Transport for MediaStallTransport {
        fn kind(&self) -> TransportKind {
            self.inner.kind()
        }
        fn conn_id(&self) -> u64 {
            self.inner.conn_id()
        }
        fn initial_control_status(&self) -> RelayStatus {
            self.inner.initial_control_status()
        }
        fn is_media_open(&self) -> bool {
            self.inner.is_media_open()
        }
        async fn send(
            &self,
            channel: Channel,
            record: &[u8],
        ) -> Result<SendMetrics, TransportError> {
            if channel == Channel::Media
                && self.stall_media_send.load(std::sync::atomic::Ordering::Acquire)
            {
                self.unblock_notify.notified().await;
                return Err(TransportError::MediaNotOpen);
            }
            self.inner.send(channel, record).await
        }
        async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
            loop {
                let msg = self.inner.recv(channel).await?;
                if channel == Channel::Control
                    && self.drop_ctrl_rx.load(std::sync::atomic::Ordering::Acquire)
                {
                    // Simulate blackholed Control rx so HeartbeatTimeout triggers cleanly.
                    if matches!(msg, TransportMessage::WireRecord(_)) {
                        continue;
                    }
                }
                return Ok(msg);
            }
        }
        async fn open_media(&self) -> Result<(), TransportError> {
            self.inner.open_media().await
        }
        async fn close_media(&self) -> Result<(), TransportError> {
            self.unblock_notify.notify_waiters();
            self.inner.close_media().await
        }
        fn stall_metrics(&self, channel: Channel) -> StallMetrics {
            self.inner.stall_metrics(channel)
        }
        fn take_media_peak_stall_ms(&self) -> u64 {
            self.inner.take_media_peak_stall_ms()
        }
        async fn try_lan_upgrade(
            &self,
            candidates: LanCandidates,
        ) -> Result<Option<TransportKind>, TransportError> {
            self.inner.try_lan_upgrade(candidates).await
        }
        fn local_lan_candidates(&self) -> Option<LanCandidates> {
            self.inner.local_lan_candidates()
        }
        async fn close(&self) -> Result<(), TransportError> {
            self.unblock_notify.notify_waiters();
            self.inner.close().await
        }
    }

    struct StallHostAcceptor {
        inner: Arc<dyn core_client::HostTransportAcceptor>,
        stall_media_send: Arc<std::sync::atomic::AtomicBool>,
        drop_ctrl_rx: Arc<std::sync::atomic::AtomicBool>,
        unblock_notify: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl core_client::HostTransportAcceptor for StallHostAcceptor {
        async fn accept_control(&self) -> Result<Box<dyn Transport>, ClientError> {
            let inner = self.inner.accept_control().await?;
            Ok(Box::new(MediaStallTransport {
                inner,
                stall_media_send: Arc::clone(&self.stall_media_send),
                drop_ctrl_rx: Arc::clone(&self.drop_ctrl_rx),
                unblock_notify: Arc::clone(&self.unblock_notify),
            }))
        }
    }

    // --- Part A: Control frames & active revoke_device complete < 1s while Media is stalled ---
    let (endpoint, _) = make_endpoint_with_cert("tok-stall-a");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-stall-a", endpoint);

    let sb = MockSwitchboard::new();
    let stall_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let drop_ctrl_rx = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let unblock_notify = Arc::new(Notify::new());
    let acceptor = Arc::new(StallHostAcceptor {
        inner: sb.host_acceptor(),
        stall_media_send: Arc::clone(&stall_flag),
        drop_ctrl_rx: Arc::clone(&drop_ctrl_rx),
        unblock_notify: Arc::clone(&unblock_notify),
    });

    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-stall-a",
        host_id.clone(),
        Arc::new(InMemoryTrustStoreRepo::with_store(store)),
        acceptor,
        fast_session_config(),
    )
    .unwrap();

    let (client_handle, mut client_events, client_task) = ClientSession::connect(
        cred.clone(),
        client_id.clone(),
        sb.client_connector("tok-stall-a"),
        fast_session_config(),
    )
    .unwrap();

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    // Stall Media sending and launch an IDR send that blocks inside media_writer_task.
    stall_flag.store(true, std::sync::atomic::Ordering::Release);
    let media_sess = host_handle.session().clone();
    let stalled_send = tokio::spawn(async move {
        media_sess
            .send_video_frame(VideoFrame {
                is_idr: true,
                data: vec![0xAA; 1024],
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Control traffic in BOTH directions must remain unblocked (< 1s)!
    tokio::time::timeout(
        Duration::from_secs(1),
        host_handle.session().send_cursor_state(CursorState {
            visible: true,
            x: 123,
            y: 456,
            cursor_hash: 99,
        }),
    )
    .await
    .expect("Control send_cursor_state must NOT freeze under Media stall")
    .unwrap();
    wait_for_event(&mut client_events, Duration::from_secs(1), |e| {
        matches!(e, SessionEvent::CursorState(cs) if cs.cursor_hash == 99)
    })
    .await;

    tokio::time::timeout(
        Duration::from_secs(1),
        client_handle.send_mouse_move_rel(MouseMoveRel { dx: 7, dy: -3 }),
    )
    .await
    .expect("Client Control input must NOT freeze under Host Media stall")
    .unwrap();
    wait_for_event(&mut host_events, Duration::from_secs(1), |e| {
        matches!(e, SessionEvent::Input(InputEvent::MouseMoveRel(_)))
    })
    .await;

    // Active revoke_device MUST deliver AuthReject(DeviceRevoked) < 1s while Media is stalled!
    let revoked = tokio::time::timeout(
        Duration::from_secs(1),
        host_handle.revoke_device(&client_id.device_id()),
    )
    .await
    .expect("revoke_device must complete < 1s")
    .unwrap();
    assert!(revoked);

    match wait_for_event(&mut client_events, Duration::from_secs(1), |e| {
        matches!(e, SessionEvent::AuthRejected { .. })
    })
    .await
    {
        SessionEvent::AuthRejected { code, .. } => assert_eq!(code, AuthRejectCode::DeviceRevoked),
        _ => unreachable!(),
    }
    tokio::time::timeout(Duration::from_secs(2), client_task)
        .await
        .unwrap()
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(1), stalled_send).await;

    host_handle.shutdown().await;
    sb.close_acceptor();

    // --- Part B: HeartbeatTimeout still fires promptly while Media send is stalled ---
    let (ep_b, _) = make_endpoint_with_cert("tok-stall-b");
    let host_b_id = IdentityKeypair::generate();
    let cli_b_id = IdentityKeypair::generate();
    let (store_b, cred_b) = seed_paired_trust(&host_b_id, &cli_b_id, "room-stall-b", ep_b);

    let sb_b = MockSwitchboard::new();
    let stall_b = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let drop_ctrl_b = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let unblock_b = Arc::new(Notify::new());
    let acceptor_b = Arc::new(StallHostAcceptor {
        inner: sb_b.host_acceptor(),
        stall_media_send: Arc::clone(&stall_b),
        drop_ctrl_rx: Arc::clone(&drop_ctrl_b),
        unblock_notify: Arc::clone(&unblock_b),
    });

    let mut hb_cfg = fast_session_config();
    hb_cfg.heartbeat_interval = Duration::from_millis(80);
    hb_cfg.heartbeat_timeout = Duration::from_millis(320);

    let (host_b, mut host_b_events, _ht_b) = HostSessionManager::start(
        "room-stall-b",
        host_b_id,
        Arc::new(InMemoryTrustStoreRepo::with_store(store_b)),
        acceptor_b,
        hb_cfg.clone(),
    )
    .unwrap();

    let (cli_b, mut cli_b_events, _ct_b) = ClientSession::connect(
        cred_b,
        cli_b_id,
        sb_b.client_connector("tok-stall-b"),
        hb_cfg,
    )
    .unwrap();

    wait_for_event(&mut host_b_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut cli_b_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    stall_b.store(true, std::sync::atomic::Ordering::Release);
    drop_ctrl_b.store(true, std::sync::atomic::Ordering::Release);
    let media_b_sess = host_b.session().clone();
    let stalled_b_send = tokio::spawn(async move {
        media_b_sess
            .send_video_frame(VideoFrame {
                is_idr: true,
                data: vec![0xBB; 1024],
            })
            .await
    });

    // Host must detect HeartbeatTimeout and transition to Disconnected within 1s!
    wait_for_event(&mut host_b_events, Duration::from_secs(1), |e| {
        matches!(e, SessionEvent::StateChanged(SessionState::Disconnected))
    })
    .await;
    let _ = tokio::time::timeout(Duration::from_secs(1), stalled_b_send).await;

    cli_b.disconnect().await.unwrap();
    host_b.shutdown().await;
    sb_b.close_acceptor();
}

#[tokio::test]
async fn client_session_media_stall_and_lan_upgrade_blackhole_do_not_freeze_control() {
    use core_proto::LanCandidates;
    use core_transport::{
        SendMetrics, StallMetrics, Transport, TransportConnectConfig, TransportConnector,
        TransportError, TransportMessage,
    };
    use tokio::sync::Notify;

    struct ClientStallTransport {
        inner: Box<dyn Transport>,
        stall_media: Arc<std::sync::atomic::AtomicBool>,
        unblock_notify: Arc<Notify>,
        lan_delay: Duration,
    }

    #[async_trait::async_trait]
    impl Transport for ClientStallTransport {
        fn kind(&self) -> TransportKind {
            self.inner.kind()
        }
        fn conn_id(&self) -> u64 {
            self.inner.conn_id()
        }
        fn initial_control_status(&self) -> core_proto::RelayStatus {
            self.inner.initial_control_status()
        }
        fn is_media_open(&self) -> bool {
            self.inner.is_media_open()
        }
        async fn send(
            &self,
            channel: Channel,
            record: &[u8],
        ) -> Result<SendMetrics, TransportError> {
            if channel == Channel::Media
                && self.stall_media.load(std::sync::atomic::Ordering::Acquire)
            {
                self.unblock_notify.notified().await;
                return Err(TransportError::MediaNotOpen);
            }
            self.inner.send(channel, record).await
        }
        async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
            self.inner.recv(channel).await
        }
        async fn open_media(&self) -> Result<(), TransportError> {
            self.inner.open_media().await
        }
        async fn close_media(&self) -> Result<(), TransportError> {
            self.unblock_notify.notify_waiters();
            self.inner.close_media().await
        }
        fn stall_metrics(&self, channel: Channel) -> StallMetrics {
            self.inner.stall_metrics(channel)
        }
        fn take_media_peak_stall_ms(&self) -> u64 {
            self.inner.take_media_peak_stall_ms()
        }
        async fn try_lan_upgrade(
            &self,
            _candidates: LanCandidates,
        ) -> Result<Option<TransportKind>, TransportError> {
            // Simulate a slow/blackholed try_lan_upgrade taking 5 seconds.
            tokio::time::sleep(self.lan_delay).await;
            Ok(None)
        }
        fn local_lan_candidates(&self) -> Option<LanCandidates> {
            Some(LanCandidates {
                addrs: vec!["127.0.0.1:44444".into()],
                probe_token: [0x22; 16],
            })
        }
        async fn close(&self) -> Result<(), TransportError> {
            self.unblock_notify.notify_waiters();
            self.inner.close().await
        }
    }

    struct ClientStallConnector {
        inner: Arc<dyn TransportConnector>,
        stall_media: Arc<std::sync::atomic::AtomicBool>,
        unblock_notify: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl TransportConnector for ClientStallConnector {
        async fn connect_control(
            &self,
            config: TransportConnectConfig,
        ) -> Result<Box<dyn Transport>, TransportError> {
            let tr = self.inner.connect_control(config).await?;
            Ok(Box::new(ClientStallTransport {
                inner: tr,
                stall_media: Arc::clone(&self.stall_media),
                unblock_notify: Arc::clone(&self.unblock_notify),
                lan_delay: Duration::from_secs(5),
            }))
        }
    }

    let (endpoint, _) = make_endpoint_with_cert("tok-cli-stall");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-cli-stall", endpoint);

    let sb = MockSwitchboard::new();
    let mut cfg = fast_session_config();
    cfg.enable_lan_probe = true;

    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-cli-stall",
        host_id,
        Arc::new(InMemoryTrustStoreRepo::with_store(store)),
        sb.host_acceptor(),
        cfg.clone(),
    )
    .unwrap();

    let stall_media = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let unblock_notify = Arc::new(Notify::new());
    let connector = Arc::new(ClientStallConnector {
        inner: sb.client_connector("tok-cli-stall"),
        stall_media: Arc::clone(&stall_media),
        unblock_notify: Arc::clone(&unblock_notify),
    });

    let (client_handle, mut client_events, client_task) =
        ClientSession::connect(cred, client_id, connector, cfg).unwrap();

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    // Stall Client Channel::Media send while 5s try_lan_upgrade is in flight!
    stall_media.store(true, std::sync::atomic::Ordering::Release);
    let cli_media_sess = client_handle.clone();
    let stalled_cli_media = tokio::spawn(async move {
        cli_media_sess
            .send_audio_frame(AudioFrame { data: vec![1, 2, 3] })
            .await
    });
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Control frames MUST still succeed immediately (< 500ms) despite stalled Media & 5s try_lan_upgrade!
    tokio::time::timeout(
        Duration::from_millis(500),
        client_handle.send_mouse_move_rel(MouseMoveRel { dx: 11, dy: 22 }),
    )
    .await
    .expect("Client Control send must not block behind Media stall or try_lan_upgrade")
    .unwrap();
    wait_for_event(&mut host_events, Duration::from_millis(500), |e| {
        matches!(e, SessionEvent::Input(InputEvent::MouseMoveRel(_)))
    })
    .await;

    tokio::time::timeout(
        Duration::from_millis(500),
        host_handle.session().send_cursor_state(CursorState {
            visible: true,
            x: 10,
            y: 20,
            cursor_hash: 77,
        }),
    )
    .await
    .expect("Host->Client Control recv must not block behind 5s try_lan_upgrade")
    .unwrap();
    wait_for_event(&mut client_events, Duration::from_millis(500), |e| {
        matches!(e, SessionEvent::CursorState(cs) if cs.cursor_hash == 77)
    })
    .await;

    // Disconnect must abort the 5s try_lan_upgrade + stalled Media writer and finish < 500ms!
    client_handle.disconnect().await.unwrap();
    tokio::time::timeout(Duration::from_millis(500), client_task)
        .await
        .expect("ClientSession task must abort in-flight LAN upgrade and finish < 500ms")
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_millis(500), stalled_cli_media).await;

    host_handle.shutdown().await;
    sb.close_acceptor();
}

#[tokio::test]
async fn rogue_peer_forged_rr_over_wss_and_quic_cannot_spoof_session_replaced() {
    use core_proto::{
        encode_quic_record, RelayRegisterPacket, RelayRegisterPayload, RelayReply, RelayStatus,
        Role,
    };
    use core_transport::{
        DefaultTransportConnector, NetworkRouteCache, Transport, TransportConnectConfig,
        TransportConnector, WssTransport, RP_QUIC_ALPN,
    };
    use relay_server::hub::RelayHub;
    use relay_server::quic::run_quic_listener;
    use relay_server::wss::run_wss_listener;
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{DigitallySignedStruct, Error as RustlsError, SignatureScheme};
    use sha2::{Digest, Sha256};

    #[derive(Debug)]
    struct PinVerifier([u8; 32]);
    impl ServerCertVerifier for PinVerifier {
        fn verify_server_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, RustlsError> {
            let d: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
            if d == self.0 {
                Ok(ServerCertVerified::assertion())
            } else {
                Err(RustlsError::General("pin mismatch".into()))
            }
        }
        fn verify_tls12_signature(
            &self,
            msg: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, RustlsError> {
            rustls::crypto::verify_tls12_signature(
                msg,
                cert,
                dss,
                &rustls::crypto::ring::default_provider().signature_verification_algorithms,
            )
        }
        fn verify_tls13_signature(
            &self,
            msg: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, RustlsError> {
            rustls::crypto::verify_tls13_signature(
                msg,
                cert,
                dss,
                &rustls::crypto::ring::default_provider().signature_verification_algorithms,
            )
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            rustls::crypto::ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into(), "localhost".into()]).unwrap();
    let cert_der = CertificateDer::from(cert.der().to_vec());
    let key_der = rustls::pki_types::PrivateKeyDer::from(
        rustls::pki_types::PrivatePkcs8KeyDer::from(signing_key.serialize_der()),
    );
    let tls_sha256: [u8; 32] = Sha256::digest(cert_der.as_ref()).into();

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut wss_tls = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der.clone()], key_der.clone_key())
        .unwrap();
    wss_tls.alpn_protocols = vec![b"http/1.1".to_vec()];

    let mut quic_tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap();
    quic_tls.alpn_protocols = vec![RP_QUIC_ALPN.to_vec()];
    let quic_crypto = quinn::crypto::rustls::QuicServerConfig::try_from(Arc::new(quic_tls)).unwrap();
    let q_ep = quinn::Endpoint::server(
        quinn::ServerConfig::with_crypto(Arc::new(quic_crypto)),
        "127.0.0.1:0".parse().unwrap(),
    )
    .unwrap();
    let quic_addr = q_ep.local_addr().unwrap();

    let tcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wss_addr = tcp_listener.local_addr().unwrap();

    let hub = RelayHub::new("tok-forged-rr".into());
    let (relay_stop_tx, relay_stop_rx) = tokio::sync::watch::channel(false);
    let wss_task = tokio::spawn(run_wss_listener(
        tcp_listener,
        Arc::new(wss_tls),
        Arc::clone(&hub),
        "/v1/connect".into(),
        relay_stop_rx.clone(),
    ));
    let quic_task = tokio::spawn(run_quic_listener(q_ep, Arc::clone(&hub), relay_stop_rx));

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: Some(quic_addr.to_string()),
        relay_token: "tok-forged-rr".into(),
        tls_sha256: Some(tls_sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };

    let forged_rr = RelayReply {
        status: RelayStatus::ReplacedByNewSession,
        reason: "spoofed-by-rogue-host".into(),
    }
    .encode()
    .unwrap();

    // --- Part A: Rogue WSS Host sends forged RR -> Victim ClientSession MUST NOT enter Replaced ---
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (_store, cred_wss) =
        seed_paired_trust(&host_id, &client_id, "room-spoof-wss", endpoint.clone());

    let mut cfg_wss = fast_session_config();
    cfg_wss.transport_mode = TransportMode::ForceWss;
    let (cli_wss, mut ev_wss, _t_wss) = ClientSession::connect(
        cred_wss,
        client_id.clone(),
        Arc::new(DefaultTransportConnector::new(Arc::new(
            NetworkRouteCache::default(),
        ))) as Arc<dyn TransportConnector>,
        cfg_wss,
    )
    .unwrap();

    wait_for_event(&mut ev_wss, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::StateChanged(SessionState::WaitingForPeer))
    })
    .await;

    // Rogue Host connects via WSS with relay_token (no Host Ed25519 key), pairs, and sends forged RR.
    let rogue_ws = WssTransport::connect_control(TransportConnectConfig::new(
        Role::Host,
        "room-spoof-wss",
        0,
        endpoint.clone(),
    ))
    .await
    .unwrap();
    if rogue_ws.initial_control_status() == RelayStatus::RegisteredWaiting {
        let _ = rogue_ws.recv(Channel::Control).await;
    }
    let _ = rogue_ws.send(Channel::Control, &forged_rr).await;

    // Victim ClientSession must see Reconnecting (after relay drops rogue host), NEVER Replaced!
    let ev = wait_for_event(&mut ev_wss, Duration::from_secs(2), |e| {
        matches!(
            e,
            SessionEvent::StateChanged(SessionState::Reconnecting { .. } | SessionState::Replaced)
        )
    })
    .await;
    assert!(
        !matches!(ev, SessionEvent::StateChanged(SessionState::Replaced)),
        "victim ClientSession MUST NOT enter Replaced on forged WSS RR: {ev:?}"
    );
    assert_ne!(cli_wss.state(), SessionState::Replaced);
    cli_wss.disconnect().await.unwrap();

    // --- Part B: Rogue QUIC Host sends forged RR -> Victim ClientSession MUST NOT enter Replaced ---
    let (_store_q, cred_quic) =
        seed_paired_trust(&host_id, &client_id, "room-spoof-quic", endpoint.clone());

    let mut cfg_quic = fast_session_config();
    cfg_quic.transport_mode = TransportMode::ForceQuic;
    let (cli_quic, mut ev_quic, _t_quic) = ClientSession::connect(
        cred_quic,
        client_id,
        Arc::new(DefaultTransportConnector::new(Arc::new(
            NetworkRouteCache::default(),
        ))) as Arc<dyn TransportConnector>,
        cfg_quic,
    )
    .unwrap();

    wait_for_event(&mut ev_quic, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::StateChanged(SessionState::WaitingForPeer))
    })
    .await;

    let mut q_client_tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(PinVerifier(tls_sha256)))
    .with_no_client_auth();
    q_client_tls.alpn_protocols = vec![RP_QUIC_ALPN.to_vec()];
    let q_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(q_client_tls)).unwrap();
    let mut rogue_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    rogue_ep.set_default_client_config(quinn::ClientConfig::new(Arc::new(q_crypto)));
    let rogue_conn = rogue_ep
        .connect(quic_addr, "localhost")
        .unwrap()
        .await
        .unwrap();
    let (mut rq_send, mut rq_recv) = rogue_conn.open_bi().await.unwrap();
    let rp_quic = RelayRegisterPacket {
        role: Role::Host,
        channel: Channel::Control,
        payload: RelayRegisterPayload {
            room_id: "room-spoof-quic".into(),
            relay_token: "tok-forged-rr".into(),
            conn_id: 0,
        },
    }
    .encode()
    .unwrap();
    rq_send.write_all(&rp_quic).await.unwrap();
    let mut hdr = [0u8; core_proto::RELAY_REPLY_HEADER_LEN];
    rq_recv.read_exact(&mut hdr).await.unwrap();
    let mlen = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
    if mlen > 0 {
        let mut tail = vec![0u8; mlen];
        rq_recv.read_exact(&mut tail).await.unwrap();
    }
    rq_send
        .write_all(&encode_quic_record(&forged_rr).unwrap())
        .await
        .unwrap();

    let ev_q = wait_for_event(&mut ev_quic, Duration::from_secs(2), |e| {
        matches!(
            e,
            SessionEvent::StateChanged(SessionState::Reconnecting { .. } | SessionState::Replaced)
        )
    })
    .await;
    assert!(
        !matches!(ev_q, SessionEvent::StateChanged(SessionState::Replaced)),
        "victim ClientSession MUST NOT enter Replaced on forged QUIC RR: {ev_q:?}"
    );
    assert_ne!(cli_quic.state(), SessionState::Replaced);
    cli_quic.disconnect().await.unwrap();

    rogue_conn.close(0u32.into(), b"done");
    rogue_ep.wait_idle().await;
    let _ = relay_stop_tx.send(true);
    let _ = wss_task.await;
    let _ = quic_task.await;
}

#[tokio::test]
async fn client_ignores_unknown_mode_b_control_frame_and_rejects_replay() {
    use core_proto::FRAME_HEADER_LEN;
    use core_transport::{
        SendMetrics, StallMetrics, StallTracker, Transport, TransportConnectConfig,
        TransportConnector, TransportError, TransportMessage,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Mutex as AsyncMutex;

    struct DirectPairTransport {
        ctrl_tx: mpsc::Sender<TransportMessage>,
        ctrl_rx: AsyncMutex<mpsc::Receiver<TransportMessage>>,
        media_rx: AsyncMutex<mpsc::Receiver<TransportMessage>>,
        media_open: AtomicBool,
        closed: AtomicBool,
        stall: StallTracker,
    }

    #[async_trait::async_trait]
    impl Transport for DirectPairTransport {
        fn kind(&self) -> TransportKind {
            TransportKind::Wss
        }
        fn conn_id(&self) -> u64 {
            1
        }
        fn initial_control_status(&self) -> core_proto::RelayStatus {
            core_proto::RelayStatus::PeerPaired
        }
        fn is_media_open(&self) -> bool {
            self.media_open.load(Ordering::Acquire)
        }
        async fn send(&self, ch: Channel, rec: &[u8]) -> Result<SendMetrics, TransportError> {
            if self.closed.load(Ordering::Acquire) {
                return Err(TransportError::Closed);
            }
            if ch == Channel::Control {
                self.ctrl_tx
                    .send(TransportMessage::WireRecord(bytes::Bytes::copy_from_slice(
                        rec,
                    )))
                    .await
                    .map_err(|_| TransportError::Closed)?;
            }
            Ok(SendMetrics { send_stall_ms: 0 })
        }
        async fn recv(&self, ch: Channel) -> Result<TransportMessage, TransportError> {
            match ch {
                Channel::Control => self
                    .ctrl_rx
                    .lock()
                    .await
                    .recv()
                    .await
                    .ok_or(TransportError::Closed),
                Channel::Media => self
                    .media_rx
                    .lock()
                    .await
                    .recv()
                    .await
                    .ok_or(TransportError::Closed),
            }
        }
        async fn open_media(&self) -> Result<(), TransportError> {
            self.media_open.store(true, Ordering::Release);
            Ok(())
        }
        async fn close_media(&self) -> Result<(), TransportError> {
            self.media_open.store(false, Ordering::Release);
            Ok(())
        }
        fn stall_metrics(&self, _ch: Channel) -> StallMetrics {
            self.stall.snapshot()
        }
        fn take_media_peak_stall_ms(&self) -> u64 {
            0
        }
        async fn close(&self) -> Result<(), TransportError> {
            self.closed.store(true, Ordering::Release);
            Ok(())
        }
    }

    struct SingleConnector(AsyncMutex<Option<Box<dyn Transport>>>);
    #[async_trait::async_trait]
    impl TransportConnector for SingleConnector {
        async fn connect_control(
            &self,
            _cfg: TransportConnectConfig,
        ) -> Result<Box<dyn Transport>, TransportError> {
            self.0
                .lock()
                .await
                .take()
                .ok_or(TransportError::Closed)
        }
    }

    let (endpoint, _) = make_endpoint_with_cert("tok-cli-unk");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-cli-unk", endpoint);

    let (h2c_ctrl_tx, h2c_ctrl_rx) = mpsc::channel(32);
    let (c2h_ctrl_tx, mut c2h_ctrl_rx) = mpsc::channel(32);
    let (_h2c_media_tx, h2c_media_rx) = mpsc::channel(32);
    let cli_tr = Box::new(DirectPairTransport {
        ctrl_tx: c2h_ctrl_tx,
        ctrl_rx: AsyncMutex::new(h2c_ctrl_rx),
        media_rx: AsyncMutex::new(h2c_media_rx),
        media_open: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        stall: StallTracker::default(),
    });
    let conn = Arc::new(SingleConnector(AsyncMutex::new(Some(cli_tr))));
    let (cli_handle, mut cli_events, cli_task) =
        ClientSession::connect(cred, client_id, conn, fast_session_config()).unwrap();

    // Perform raw Host-side E2EE auth.
    let Some(TransportMessage::WireRecord(hello_bytes)) = c2h_ctrl_rx.recv().await else {
        panic!("expected AuthHello");
    };
    let FramePayload::AuthHello(hello) =
        core_client::decode_pre_auth_control(&hello_bytes).unwrap().payload
    else {
        panic!("expected AuthHello payload");
    };
    let (h_hs, chal) =
        HostAuthHandshake::process_hello(&host_id, "room-cli-unk", &store, &hello).unwrap();
    let chal_wire =
        encode_cleartext(&Frame::new(1, 0, FramePayload::AuthChallenge(chal)).unwrap()).unwrap();
    h2c_ctrl_tx
        .send(TransportMessage::WireRecord(chal_wire.into()))
        .await
        .unwrap();
    let Some(TransportMessage::WireRecord(confirm_bytes)) = c2h_ctrl_rx.recv().await else {
        panic!("expected AuthConfirm");
    };
    let FramePayload::AuthConfirm(confirm) =
        core_client::decode_pre_auth_control(&confirm_bytes).unwrap().payload
    else {
        panic!("expected AuthConfirm payload");
    };
    let keys = h_hs.process_confirm(&confirm).unwrap();

    wait_for_event(&mut cli_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    // 1. Send authenticated unknown FrameType 0x7E with nonce 0 -> Client MUST ignore gracefully.
    let mut pt = [0u8; FRAME_HEADER_LEN + 2];
    pt[0] = 0x7E;
    pt[4..8].copy_from_slice(&1u32.to_be_bytes());
    pt[16..20].copy_from_slice(&2u32.to_be_bytes());
    pt[FRAME_HEADER_LEN..].copy_from_slice(&[0xCA, 0xFE]);
    let enc_unk = core_proto::encrypt_record_with_nonce_and_suite(
        keys.key_for(Channel::Control, Direction::HostToClient),
        keys.cipher_suite,
        Channel::Control,
        Direction::HostToClient,
        0,
        &pt,
    )
    .unwrap();
    h2c_ctrl_tx
        .send(TransportMessage::WireRecord(enc_unk.clone().into()))
        .await
        .unwrap();

    // 2. Follow with valid ClipboardSync at nonce 1 -> Client stays connected and delivers it!
    let mut host_aead = AeadSession::new(keys, Direction::HostToClient);
    let _ = host_aead.build_and_encrypt(
        Channel::Control,
        FramePayload::PingPong(PingPong {
            is_pong: false,
            timestamp_us: 1,
        }),
    );
    let clip_wire = host_aead
        .build_and_encrypt(
            Channel::Control,
            FramePayload::ClipboardSync(ClipboardSync {
                seq_hash: 77,
                text: "still-alive".into(),
            }),
        )
        .unwrap();
    h2c_ctrl_tx
        .send(TransportMessage::WireRecord(clip_wire.into()))
        .await
        .unwrap();

    wait_for_event(&mut cli_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Clipboard(c) if c.text == "still-alive")
    })
    .await;

    // 3. Replaying the exact 0x7E wire record (nonce 0) MUST trigger ProtocolViolation!
    h2c_ctrl_tx
        .send(TransportMessage::WireRecord(enc_unk.into()))
        .await
        .unwrap();
    wait_for_event(&mut cli_events, Duration::from_secs(2), |e| {
        matches!(
            e,
            SessionEvent::ProtocolViolation {
                channel: Channel::Control,
                ..
            }
        )
    })
    .await;

    let _ = cli_handle.disconnect().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), cli_task).await;
}

#[tokio::test]
async fn client_disconnect_cancels_peer_wait_and_switch_mode_interrupts_reconnect_backoff() {
    use core_proto::{RelayReply, RelayStatus};
    use core_transport::{
        SendMetrics, StallMetrics, StallTracker, Transport, TransportConnectConfig,
        TransportConnector, TransportError, TransportMessage,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct WaitingTransport {
        sent_waiting: AtomicBool,
        closed: Arc<AtomicBool>,
        stall: StallTracker,
    }
    #[async_trait::async_trait]
    impl Transport for WaitingTransport {
        fn kind(&self) -> TransportKind {
            TransportKind::Wss
        }
        fn conn_id(&self) -> u64 {
            2
        }
        fn initial_control_status(&self) -> core_proto::RelayStatus {
            core_proto::RelayStatus::RegisteredWaiting
        }
        fn is_media_open(&self) -> bool {
            false
        }
        async fn send(&self, _ch: Channel, _rec: &[u8]) -> Result<SendMetrics, TransportError> {
            Ok(SendMetrics { send_stall_ms: 0 })
        }
        async fn recv(&self, _ch: Channel) -> Result<TransportMessage, TransportError> {
            if !self.sent_waiting.swap(true, Ordering::AcqRel) {
                return Ok(TransportMessage::RelayNotice(RelayReply {
                    status: RelayStatus::RegisteredWaiting,
                    reason: "waiting forever".into(),
                }));
            }
            std::future::pending().await
        }
        async fn open_media(&self) -> Result<(), TransportError> {
            Ok(())
        }
        async fn close_media(&self) -> Result<(), TransportError> {
            Ok(())
        }
        fn stall_metrics(&self, _ch: Channel) -> StallMetrics {
            self.stall.snapshot()
        }
        fn take_media_peak_stall_ms(&self) -> u64 {
            0
        }
        async fn close(&self) -> Result<(), TransportError> {
            self.closed.store(true, Ordering::Release);
            Ok(())
        }
    }
    struct WaitingConnector(Arc<AtomicBool>);
    #[async_trait::async_trait]
    impl TransportConnector for WaitingConnector {
        async fn connect_control(
            &self,
            _cfg: TransportConnectConfig,
        ) -> Result<Box<dyn Transport>, TransportError> {
            Ok(Box::new(WaitingTransport {
                sent_waiting: AtomicBool::new(false),
                closed: Arc::clone(&self.0),
                stall: StallTracker::default(),
            }))
        }
    }

    let (endpoint, _) = make_endpoint_with_cert("tok-cancel");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (_store, cred) = seed_paired_trust(&host_id, &client_id, "room-cancel", endpoint);

    // Part A: disconnect() cancels immediately during wait_for_peer_paired & closes transport.
    let closed_flag = Arc::new(AtomicBool::new(false));
    let mut cfg = fast_session_config();
    cfg.peer_wait_timeout = Duration::from_secs(30);
    let (h, mut ev, task) = ClientSession::connect(
        cred.clone(),
        client_id.clone(),
        Arc::new(WaitingConnector(Arc::clone(&closed_flag))),
        cfg,
    )
    .unwrap();
    wait_for_event(&mut ev, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::StateChanged(SessionState::WaitingForPeer))
    })
    .await;
    let t0 = Instant::now();
    h.disconnect().await.unwrap();
    tokio::time::timeout(Duration::from_millis(400), task)
        .await
        .expect("disconnect() must cancel wait_for_peer_paired promptly")
        .unwrap();
    assert!(t0.elapsed() < Duration::from_millis(400));
    assert!(closed_flag.load(Ordering::Acquire));

    // Part B: SwitchTransportMode interrupts a long 10s Reconnecting backoff immediately!
    struct CountingFailConnector(Arc<AtomicUsize>, Arc<tokio::sync::Notify>);
    #[async_trait::async_trait]
    impl TransportConnector for CountingFailConnector {
        async fn connect_control(
            &self,
            _cfg: TransportConnectConfig,
        ) -> Result<Box<dyn Transport>, TransportError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            self.1.notify_waiters();
            Err(TransportError::WebSocket("offline".into()))
        }
    }
    let attempts = Arc::new(AtomicUsize::new(0));
    let notify = Arc::new(tokio::sync::Notify::new());
    let mut slow_cfg = fast_session_config();
    slow_cfg.reconnect.initial_delay = Duration::from_secs(10);
    slow_cfg.reconnect.max_delay = Duration::from_secs(10);
    slow_cfg.transport_mode = TransportMode::Auto;
    let (h2, mut ev2, task2) = ClientSession::connect(
        cred,
        client_id,
        Arc::new(CountingFailConnector(
            Arc::clone(&attempts),
            Arc::clone(&notify),
        )),
        slow_cfg,
    )
    .unwrap();
    wait_for_event(&mut ev2, Duration::from_secs(2), |e| {
        matches!(
            e,
            SessionEvent::StateChanged(SessionState::Reconnecting { .. })
        )
    })
    .await;
    assert_eq!(attempts.load(Ordering::SeqCst), 1);

    let t_sw = Instant::now();
    h2.switch_transport_mode(TransportMode::ForceWss)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_millis(500), async {
        while attempts.load(Ordering::SeqCst) < 2 {
            notify.notified().await;
        }
    })
    .await
    .expect("SwitchTransportMode must interrupt 10s Reconnecting backoff immediately");
    assert!(t_sw.elapsed() < Duration::from_millis(500));

    h2.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), task2).await;
}

#[tokio::test]
async fn client_lan_fallback_ignores_stale_lower_nonce_relay_media_and_requests_recovery_idr() {
    use core_transport::{
        SendMetrics, StallMetrics, StallTracker, Transport, TransportConnectConfig,
        TransportConnector, TransportError, TransportMessage,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::{watch, Mutex as AsyncMutex};

    struct SwitchableKindTransport {
        kind_rx: watch::Receiver<TransportKind>,
        ctrl_tx: mpsc::Sender<TransportMessage>,
        ctrl_rx: AsyncMutex<mpsc::Receiver<TransportMessage>>,
        media_rx: AsyncMutex<mpsc::Receiver<TransportMessage>>,
        media_open: AtomicBool,
        closed: AtomicBool,
        stall: StallTracker,
    }
    #[async_trait::async_trait]
    impl Transport for SwitchableKindTransport {
        fn kind(&self) -> TransportKind {
            *self.kind_rx.borrow()
        }
        fn conn_id(&self) -> u64 {
            3
        }
        fn initial_control_status(&self) -> core_proto::RelayStatus {
            core_proto::RelayStatus::PeerPaired
        }
        async fn wait_kind_change(&self, current: TransportKind) -> TransportKind {
            let mut rx = self.kind_rx.clone();
            loop {
                let k = *rx.borrow_and_update();
                if k != current {
                    return k;
                }
                if rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        }
        fn is_media_open(&self) -> bool {
            self.media_open.load(Ordering::Acquire)
        }
        async fn send(&self, ch: Channel, rec: &[u8]) -> Result<SendMetrics, TransportError> {
            if self.closed.load(Ordering::Acquire) {
                return Err(TransportError::Closed);
            }
            if ch == Channel::Control {
                let _ = self
                    .ctrl_tx
                    .send(TransportMessage::WireRecord(bytes::Bytes::copy_from_slice(
                        rec,
                    )))
                    .await;
            }
            Ok(SendMetrics { send_stall_ms: 0 })
        }
        async fn recv(&self, ch: Channel) -> Result<TransportMessage, TransportError> {
            match ch {
                Channel::Control => self
                    .ctrl_rx
                    .lock()
                    .await
                    .recv()
                    .await
                    .ok_or(TransportError::Closed),
                Channel::Media => self
                    .media_rx
                    .lock()
                    .await
                    .recv()
                    .await
                    .ok_or(TransportError::Closed),
            }
        }
        async fn open_media(&self) -> Result<(), TransportError> {
            self.media_open.store(true, Ordering::Release);
            Ok(())
        }
        async fn close_media(&self) -> Result<(), TransportError> {
            self.media_open.store(false, Ordering::Release);
            Ok(())
        }
        fn stall_metrics(&self, _ch: Channel) -> StallMetrics {
            self.stall.snapshot()
        }
        fn take_media_peak_stall_ms(&self) -> u64 {
            0
        }
        async fn close(&self) -> Result<(), TransportError> {
            self.closed.store(true, Ordering::Release);
            Ok(())
        }
    }
    struct OnceConn(AsyncMutex<Option<Box<dyn Transport>>>);
    #[async_trait::async_trait]
    impl TransportConnector for OnceConn {
        async fn connect_control(
            &self,
            _cfg: TransportConnectConfig,
        ) -> Result<Box<dyn Transport>, TransportError> {
            self.0.lock().await.take().ok_or(TransportError::Closed)
        }
    }

    let (endpoint, _) = make_endpoint_with_cert("tok-fb-nonce");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-fb-nonce", endpoint);

    let (kind_tx, kind_rx) = watch::channel(TransportKind::WssLanDirect);
    let (h2c_ctrl_tx, h2c_ctrl_rx) = mpsc::channel(32);
    let (c2h_ctrl_tx, mut c2h_ctrl_rx) = mpsc::channel(32);
    let (h2c_media_tx, h2c_media_rx) = mpsc::channel(32);

    let tr = Box::new(SwitchableKindTransport {
        kind_rx,
        ctrl_tx: c2h_ctrl_tx,
        ctrl_rx: AsyncMutex::new(h2c_ctrl_rx),
        media_rx: AsyncMutex::new(h2c_media_rx),
        media_open: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        stall: StallTracker::default(),
    });
    let (cli_handle, mut cli_events, cli_task) = ClientSession::connect(
        cred,
        client_id,
        Arc::new(OnceConn(AsyncMutex::new(Some(tr)))),
        fast_session_config(),
    )
    .unwrap();

    // Complete Host-side E2EE auth
    let Some(TransportMessage::WireRecord(hb)) = c2h_ctrl_rx.recv().await else {
        panic!("expected hello");
    };
    let FramePayload::AuthHello(hello) =
        core_client::decode_pre_auth_control(&hb).unwrap().payload
    else {
        panic!("hello");
    };
    let (h_hs, chal) =
        HostAuthHandshake::process_hello(&host_id, "room-fb-nonce", &store, &hello).unwrap();
    h2c_ctrl_tx
        .send(TransportMessage::WireRecord(
            encode_cleartext(&Frame::new(1, 0, FramePayload::AuthChallenge(chal)).unwrap())
                .unwrap()
                .into(),
        ))
        .await
        .unwrap();
    let Some(TransportMessage::WireRecord(cb)) = c2h_ctrl_rx.recv().await else {
        panic!("expected confirm");
    };
    let FramePayload::AuthConfirm(confirm) =
        core_client::decode_pre_auth_control(&cb).unwrap().payload
    else {
        panic!("confirm");
    };
    let keys = h_hs.process_confirm(&confirm).unwrap();
    let mut host_aead = AeadSession::new(keys, Direction::HostToClient);

    wait_for_event(&mut cli_events, Duration::from_secs(2), |e| {
        matches!(
            e,
            SessionEvent::StateChanged(SessionState::Connected {
                transport: TransportKind::WssLanDirect
            })
        )
    })
    .await;

    // Encrypt 3 media frames (nonces 0, 1, 2) and send 0, 2 (keeping stale nonce 1 buffered!).
    let m0 = host_aead
        .build_and_encrypt(
            Channel::Media,
            FramePayload::VideoFrame(VideoFrame {
                is_idr: true,
                data: vec![0, 0, 0, 1, 0x65, 0],
            }),
        )
        .unwrap();
    let m1_stale = host_aead
        .build_and_encrypt(
            Channel::Media,
            FramePayload::VideoFrame(VideoFrame {
                is_idr: false,
                data: vec![0, 0, 0, 1, 0x41, 1],
            }),
        )
        .unwrap();
    let m2 = host_aead
        .build_and_encrypt(
            Channel::Media,
            FramePayload::VideoFrame(VideoFrame {
                is_idr: false,
                data: vec![0, 0, 0, 1, 0x41, 2],
            }),
        )
        .unwrap();
    let m3_fresh = host_aead
        .build_and_encrypt(
            Channel::Media,
            FramePayload::VideoFrame(VideoFrame {
                is_idr: true,
                data: vec![0, 0, 0, 1, 0x65, 3],
            }),
        )
        .unwrap();

    h2c_media_tx
        .send(TransportMessage::WireRecord(m0.into()))
        .await
        .unwrap();
    h2c_media_tx
        .send(TransportMessage::WireRecord(m2.into()))
        .await
        .unwrap();
    wait_for_event(&mut cli_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::VideoFrame { frame, .. } if frame.data.last() == Some(&2))
    })
    .await;

    // Drain initial client control frames (RequestIdr + RequestMonitors) before fallback.
    tokio::time::sleep(Duration::from_millis(30)).await;
    while let Ok(TransportMessage::WireRecord(rec)) = c2h_ctrl_rx.try_recv() {
        let _ = host_aead.decrypt_and_validate(Channel::Control, &rec);
    }

    // Trigger LAN -> WSS fallback!
    kind_tx.send(TransportKind::Wss).unwrap();
    wait_for_event(&mut cli_events, Duration::from_secs(2), |e| {
        matches!(
            e,
            SessionEvent::StateChanged(SessionState::Connected {
                transport: TransportKind::Wss
            })
        )
    })
    .await;

    // Verify automatic RequestIdr(Recovery) is emitted on fallback.
    let got_recovery_idr = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(TransportMessage::WireRecord(rec)) = c2h_ctrl_rx.recv().await {
            if let Ok(frame) = host_aead.decrypt_and_validate(Channel::Control, &rec) {
                if matches!(
                    frame.payload,
                    FramePayload::RequestIdr(r) if r.reason == IdrReason::Recovery
                ) {
                    return true;
                }
            }
        }
        false
    })
    .await
    .unwrap();
    assert!(got_recovery_idr, "fallback must auto-send RequestIdr(Recovery)");

    // Inject stale lower-nonce m1_stale (nonce 1 <= floor 2), followed by m3_fresh (nonce 3).
    // Client MUST drop m1_stale silently (ZERO ProtocolViolation) and deliver m3_fresh!
    h2c_media_tx
        .send(TransportMessage::WireRecord(m1_stale.into()))
        .await
        .unwrap();
    h2c_media_tx
        .send(TransportMessage::WireRecord(m3_fresh.into()))
        .await
        .unwrap();

    let got_fresh = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(ev) = cli_events.recv().await {
            match ev {
                ev @ SessionEvent::ProtocolViolation { .. } => {
                    panic!("stale lower-nonce frame after LAN->WSS fallback caused fatal ProtocolViolation: {ev:?}");
                }
                SessionEvent::VideoFrame { frame, .. } if frame.data.last() == Some(&3) => {
                    return true;
                }
                SessionEvent::VideoFrame { frame, .. } if frame.data.last() == Some(&1) => {
                    panic!("stale pre-upgrade frame must not be delivered");
                }
                _ => {}
            }
        }
        false
    })
    .await
    .unwrap();
    assert!(got_fresh);

    cli_handle.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), cli_task).await;
}

#[tokio::test]
async fn host_does_not_send_unprompted_monitor_list_and_directory_announcer_reconnects_on_ack_stall()
{
    use core_client::{run_host_directory_announcer_with_timeouts, HostAnnounceStatus};
    use core_proto::RequestMonitors;
    use futures_util::{SinkExt, StreamExt};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;
    use tokio::sync::watch;
    use tokio_rustls::TlsAcceptor;
    use tokio_tungstenite::tungstenite::Message;

    // Part A: HostSessionManager does NOT emit unprompted MonitorList (0x42) to v0.2.7 peer.
    let (endpoint, _) = make_endpoint_with_cert("tok-noup-mon");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-noup-mon", endpoint);
    let sb = MockSwitchboard::new();
    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-noup-mon",
        host_id.clone(),
        Arc::new(InMemoryTrustStoreRepo::with_store(store)),
        sb.host_acceptor(),
        fast_session_config(),
    )
    .unwrap();

    use core_transport::TransportConnector;
    let raw_conn = sb
        .client_connector("tok-noup-mon")
        .connect_control(core_transport::TransportConnectConfig::new(
            core_proto::Role::Client,
            "room-noup-mon",
            7001,
            cred.relay_config.clone(),
        ))
        .await
        .unwrap();
    let (chs, hello) = ClientAuthHandshake::start(
        &client_id,
        "room-noup-mon".into(),
        SessionConfig::default().capabilities,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    raw_conn
        .send(
            Channel::Control,
            &encode_cleartext(&Frame::new(1, 0, FramePayload::AuthHello(hello)).unwrap()).unwrap(),
        )
        .await
        .unwrap();
    let core_transport::TransportMessage::WireRecord(chal_bytes) =
        raw_conn.recv(Channel::Control).await.unwrap()
    else {
        panic!("expected challenge");
    };
    let FramePayload::AuthChallenge(chal) =
        core_client::decode_pre_auth_control(&chal_bytes).unwrap().payload
    else {
        panic!("expected challenge");
    };
    let (confirm, keys) = chs.process_challenge(&chal, &cred.trust_secret).unwrap();
    raw_conn
        .send(
            Channel::Control,
            &encode_cleartext(&Frame::new(2, 0, FramePayload::AuthConfirm(confirm)).unwrap())
                .unwrap(),
        )
        .await
        .unwrap();
    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;

    let mut client_aead = AeadSession::new(keys, Direction::ClientToHost);
    // Ensure no MonitorList arrives for 150ms when client never sent RequestMonitors (0x44).
    let unprompted = tokio::time::timeout(Duration::from_millis(150), async {
        while let Ok(core_transport::TransportMessage::WireRecord(rec)) =
            raw_conn.recv(Channel::Control).await
        {
            if let Ok(frame) = client_aead.decrypt_and_validate(Channel::Control, &rec) {
                if matches!(frame.payload, FramePayload::MonitorList(_)) {
                    return true;
                }
            }
        }
        false
    })
    .await;
    assert_ne!(unprompted, Ok(true), "Host must not send unprompted MonitorList");

    // Once client explicitly sends RequestMonitors (0x44), Host emits MonitorsRequested.
    let req_wire = client_aead
        .build_and_encrypt(Channel::Control, FramePayload::RequestMonitors(RequestMonitors {}))
        .unwrap();
    raw_conn.send(Channel::Control, &req_wire).await.unwrap();
    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::MonitorsRequested)
    })
    .await;

    let _ = raw_conn.close().await;
    host_handle.shutdown().await;
    sb.close_acceptor();

    // Part B: Stalled directory keepalive ACK triggers timeout + automatic reconnect.
    let kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let params = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    let cert = params.self_signed(&kp).unwrap();
    let cert_der = rustls::pki_types::CertificateDer::from(cert.der().to_vec());
    let sha: [u8; 32] = Sha256::digest(cert_der.as_ref()).into();
    let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
        rustls::pki_types::PrivatePkcs8KeyDer::from(kp.serialize_der()),
    );
    let srv_tls = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap(),
    );
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let conn_count = Arc::new(AtomicUsize::new(0));
    let conn_notify = Arc::new(tokio::sync::Notify::new());
    let cc = Arc::clone(&conn_count);
    let cn = Arc::clone(&conn_notify);
    let srv_task = tokio::spawn(async move {
        let acceptor = TlsAcceptor::from(srv_tls);
        while let Ok((stream, _)) = tcp.accept().await {
            let acc = acceptor.clone();
            let idx = cc.fetch_add(1, Ordering::SeqCst);
            cn.notify_waiters();
            tokio::spawn(async move {
                let Ok(tls) = acc.accept(stream).await else { return; };
                let Ok(mut ws) = tokio_tungstenite::accept_async(tls).await else { return; };
                // ACK the initial announce_host.
                if let Some(Ok(Message::Text(_))) = ws.next().await {
                    let _ = ws.send(Message::Text(r#"{"ok":true}"#.into())).await;
                }
                if idx == 0 {
                    // Silently swallow keepalive without replying -> must hit io_timeout!
                    while let Some(Ok(_)) = ws.next().await {}
                } else {
                    while let Some(Ok(Message::Text(_))) = ws.next().await {
                        let _ = ws.send(Message::Text(r#"{"ok":true}"#.into())).await;
                    }
                }
            });
        }
    });

    let dir_ep = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", addr.port()),
        quic_addr: None,
        relay_token: "tok-dir-stall".into(),
        tls_sha256: Some(sha),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let (_st_tx, st_rx) = watch::channel(HostAnnounceStatus {
        room_id: "room-dir-stall".into(),
        host_name: "TestHost".into(),
        host_id_pub: host_id.public_bytes(),
        width: 1920,
        height: 1080,
        fps: 60,
        in_session: false,
        active_client_name: None,
        locked: false,
        screen_state: core_client::HostScreenState::Unknown,
        platform: core_proto::HostPlatform::Windows,
    });
    let (shut_tx, shut_rx) = watch::channel(false);
    let ann_task = tokio::spawn(run_host_directory_announcer_with_timeouts(
        dir_ep,
        st_rx,
        shut_rx,
        Duration::from_secs(2),
        Duration::from_millis(120),
        Duration::from_millis(60),
        Duration::from_millis(30),
    ));

    tokio::time::timeout(Duration::from_secs(3), async {
        while conn_count.load(Ordering::SeqCst) < 2 {
            conn_notify.notified().await;
        }
    })
    .await
    .expect("directory announcer must timeout stalled keepalive ACK and reconnect");

    let _ = shut_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), ann_task).await;
    srv_task.abort();
}

#[tokio::test]
async fn critical_session_events_survive_512_event_burst_when_consumer_drains() {
    let (endpoint, _) = make_endpoint_with_cert("tok-burst");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-burst", endpoint);
    let sb = MockSwitchboard::new();

    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-burst",
        host_id.clone(),
        Arc::new(InMemoryTrustStoreRepo::with_store(store)),
        sb.host_acceptor(),
        fast_session_config(),
    )
    .unwrap();
    let (client_handle, mut client_events, client_task) = ClientSession::connect(
        cred,
        client_id,
        sb.client_connector("tok-burst"),
        fast_session_config(),
    )
    .unwrap();

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::StateChanged(SessionState::Connected { .. }))
    })
    .await;

    // Start sending a 600-event burst of non-critical MouseMoveRel events followed immediately
    // by a critical RequestIdr while consumer pauses briefly then drains.
    let burst_client = client_handle.clone();
    let send_task = tokio::spawn(async move {
        for i in 0..600i32 {
            let _ = burst_client
                .send_mouse_move_rel(MouseMoveRel { dx: i % 5, dy: 1 })
                .await;
        }
        burst_client.request_idr(IdrReason::Recovery).await.unwrap();
    });

    tokio::time::sleep(Duration::from_millis(15)).await;
    let got_idr = tokio::time::timeout(Duration::from_secs(4), async {
        while let Some(ev) = host_events.recv().await {
            if matches!(ev, SessionEvent::IdrRequested { reason: IdrReason::Recovery }) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap();
    send_task.await.unwrap();
    assert!(got_idr, "critical IdrRequested must survive >512 input event burst");

    client_handle.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), client_task).await;
    host_handle.shutdown().await;
    sb.close_acceptor();
}

#[test]
fn session_config_and_transport_config_align_p2p_defaults_and_ewma_alpha() {
    use core_client::EWMA_ALPHA;
    use core_transport::traits::{DEFAULT_P2P_PROBE_TIMEOUT_MS, DEFAULT_P2P_RTT_THRESHOLD_MS};
    use core_transport::TransportConnectConfig;

    assert!((EWMA_ALPHA - 0.125).abs() < f64::EPSILON);

    let sc = SessionConfig::default();
    let ep = RelayEndpointConfig {
        wss_url: "wss://127.0.0.1:8443/v1/connect".into(),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };
    let tc = TransportConnectConfig::new(core_proto::Role::Client, "r-align", 1, ep);
    assert_eq!(sc.lan_probe_timeout_ms, DEFAULT_P2P_PROBE_TIMEOUT_MS);
    assert_eq!(sc.lan_rtt_threshold_ms, DEFAULT_P2P_RTT_THRESHOLD_MS);
    assert_eq!(sc.lan_probe_timeout_ms, tc.lan_probe_timeout_ms);
    assert_eq!(sc.lan_rtt_threshold_ms, tc.lan_rtt_threshold_ms);
}

#[tokio::test]
async fn sec01_host_rejects_public_vpskey_string_without_relay_token() {
    use core_proto::{ClientPairingHandshake, PairingBundle, VPS_KEY_AUTO_PAIR_CODE};
    use core_transport::{TransportConnectConfig, TransportConnector, TransportMessage};

    let (endpoint, _) = make_endpoint_with_cert("real-vps-secret-token");
    let host_id = IdentityKeypair::generate();
    let attacker_id = IdentityKeypair::generate();
    let legit_id = IdentityKeypair::generate();
    let sb = MockSwitchboard::new();

    let mut host_cfg = fast_session_config();
    host_cfg.allow_vps_key_auto_enroll = true;
    host_cfg.vps_enroll_relay_token = Some(endpoint.relay_token.clone());

    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-sec01-e2e",
        host_id.clone(),
        Arc::new(InMemoryTrustStoreRepo::new()),
        sb.host_acceptor(),
        host_cfg,
    )
    .unwrap();

    // 1. Attacker sends PairRequest derived from public "VPSKEY" string (without relay_token) -> REJECTED!
    let attacker_conn = sb
        .client_connector("real-vps-secret-token")
        .connect_control(TransportConnectConfig::new(
            core_proto::Role::Client,
            "room-sec01-e2e",
            1,
            endpoint.clone(),
        ))
        .await
        .unwrap();
    let (_hs_att, req_att) = ClientPairingHandshake::start(
        &attacker_id,
        "room-sec01-e2e".into(),
        "Attacker".into(),
        VPS_KEY_AUTO_PAIR_CODE,
        Some(host_id.public_bytes()),
    )
    .unwrap();
    let att_wire = encode_cleartext(&Frame::new(1, 0, FramePayload::PairRequest(req_att)).unwrap())
        .unwrap();
    attacker_conn
        .send(Channel::Control, &att_wire)
        .await
        .unwrap();
    let att_resp = loop {
        match attacker_conn.recv(Channel::Control).await.unwrap() {
            TransportMessage::WireRecord(b) => {
                break core_client::decode_pre_auth_control(&b).unwrap();
            }
            TransportMessage::RelayNotice(_) => continue,
        }
    };
    let FramePayload::PairResponse(resp) = att_resp.payload else {
        panic!("expected PairResponse");
    };
    assert!(
        !resp.accepted,
        "Host MUST reject public 'VPSKEY' literal PairRequest without relay_token HKDF proof"
    );
    attacker_conn.close().await.unwrap();
    assert!(host_handle.list_trusted_devices().is_empty());

    // 2. Legitimate client using enroll_with_vps_key (derives HKDF from relay_token) -> ACCEPTED!
    let legit_store = InMemoryCredentialStore::new();
    let bundle = PairingBundle {
        room_id: "room-sec01-e2e".into(),
        pairing_code: VPS_KEY_AUTO_PAIR_CODE.into(),
        host_id_pub: host_id.public_bytes(),
        relay_config: endpoint.clone(),
    };
    let cred = core_client::pair_with_bundle(
        &bundle,
        &legit_id,
        "LegitAndroid",
        sb.client_connector("real-vps-secret-token"),
        &legit_store,
        &fast_session_config(),
    )
    .await
    .expect("legitimate HKDF VPS-Key auto-enroll must succeed");
    assert_eq!(cred.host_id_pub, host_id.public_bytes());
    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::DevicePaired(d) if d.device_id == legit_id.device_id())
    })
    .await;

    host_handle.shutdown().await;
    sb.close_acceptor();
}

#[tokio::test]
async fn net03_host_stalled_control_does_not_hang_heartbeat_revoke_or_router_fence() {
    use core_transport::{Transport, TransportError, TransportKind, TransportMessage};
    use tokio::sync::Notify;

    struct ControlStallTransport {
        inner: Box<dyn Transport>,
        stall_ctrl_send: Arc<std::sync::atomic::AtomicBool>,
        drop_ctrl_rx: Arc<std::sync::atomic::AtomicBool>,
        unblock_notify: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl Transport for ControlStallTransport {
        fn kind(&self) -> TransportKind {
            self.inner.kind()
        }
        fn conn_id(&self) -> u64 {
            self.inner.conn_id()
        }
        fn initial_control_status(&self) -> core_proto::RelayStatus {
            self.inner.initial_control_status()
        }
        fn is_media_open(&self) -> bool {
            self.inner.is_media_open()
        }
        async fn send(
            &self,
            channel: Channel,
            record: &[u8],
        ) -> Result<core_transport::SendMetrics, TransportError> {
            if channel == Channel::Control
                && self.stall_ctrl_send.load(std::sync::atomic::Ordering::Acquire)
            {
                self.unblock_notify.notified().await;
                return Err(TransportError::Closed);
            }
            self.inner.send(channel, record).await
        }
        async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
            if channel == Channel::Control
                && self.drop_ctrl_rx.load(std::sync::atomic::Ordering::Acquire)
            {
                self.unblock_notify.notified().await;
                return Err(TransportError::Closed);
            }
            self.inner.recv(channel).await
        }
        async fn open_media(&self) -> Result<(), TransportError> {
            self.inner.open_media().await
        }
        async fn close_media(&self) -> Result<(), TransportError> {
            self.inner.close_media().await
        }
        fn stall_metrics(&self, channel: Channel) -> core_transport::StallMetrics {
            self.inner.stall_metrics(channel)
        }
        fn take_media_peak_stall_ms(&self) -> u64 {
            self.inner.take_media_peak_stall_ms()
        }
        async fn close(&self) -> Result<(), TransportError> {
            self.unblock_notify.notify_waiters();
            self.inner.close().await
        }
    }

    struct CtrlStallAcceptor {
        inner: Arc<dyn core_client::HostTransportAcceptor>,
        stall_ctrl_send: Arc<std::sync::atomic::AtomicBool>,
        drop_ctrl_rx: Arc<std::sync::atomic::AtomicBool>,
        unblock_notify: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl core_client::HostTransportAcceptor for CtrlStallAcceptor {
        async fn accept_control(&self) -> Result<Box<dyn Transport>, ClientError> {
            let inner = self.inner.accept_control().await?;
            Ok(Box::new(ControlStallTransport {
                inner,
                stall_ctrl_send: Arc::clone(&self.stall_ctrl_send),
                drop_ctrl_rx: Arc::clone(&self.drop_ctrl_rx),
                unblock_notify: Arc::clone(&self.unblock_notify),
            }))
        }
    }

    // --- Part A: Stalled Host Control does NOT hang revoke_device or router_task ---
    let (endpoint, _) = make_endpoint_with_cert("tok-net03-a");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-net03-a", endpoint);
    let sb = MockSwitchboard::new();
    let stall_ctrl = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let drop_rx = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let unblock = Arc::new(Notify::new());
    let acceptor = Arc::new(CtrlStallAcceptor {
        inner: sb.host_acceptor(),
        stall_ctrl_send: Arc::clone(&stall_ctrl),
        drop_ctrl_rx: Arc::clone(&drop_rx),
        unblock_notify: Arc::clone(&unblock),
    });

    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-net03-a",
        host_id.clone(),
        Arc::new(InMemoryTrustStoreRepo::with_store(store)),
        acceptor,
        fast_session_config(),
    )
    .unwrap();
    let (client_handle, mut client_events, client_task) = ClientSession::connect(
        cred,
        client_id.clone(),
        sb.client_connector("tok-net03-a"),
        fast_session_config(),
    )
    .unwrap();

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    // Arm Control write stall and flood 200 Control commands so queues saturate completely.
    stall_ctrl.store(true, std::sync::atomic::Ordering::Release);
    let mut floods = Vec::new();
    for i in 0..200 {
        let sess = host_handle.session().clone();
        floods.push(tokio::spawn(async move {
            let _ = sess
                .send_cursor_state(CursorState {
                    visible: true,
                    x: i,
                    y: i,
                    cursor_hash: i as u64,
                })
                .await;
        }));
    }
    tokio::time::sleep(Duration::from_millis(50)).await;

    // revoke_device MUST finish quickly (<= 1.5s) even though Host Control write is permanently stalled!
    let t_rev = tokio::time::Instant::now();
    let revoked = tokio::time::timeout(
        Duration::from_secs(2),
        host_handle.revoke_device(&client_id.device_id()),
    )
    .await
    .expect("revoke_device must NOT hang when Host Control is stalled")
    .unwrap();
    assert!(revoked);
    assert!(t_rev.elapsed() < Duration::from_millis(1_500));

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::StateChanged(SessionState::Disconnected))
    })
    .await;

    unblock.notify_waiters();
    for f in floods {
        let _ = f.await;
    }
    client_handle.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), client_task).await;
    host_handle.shutdown().await;
    sb.close_acceptor();

    // --- Part B: Stalled Host Control does NOT hang heartbeat timeout ---
    let (endpoint_b, _) = make_endpoint_with_cert("tok-net03-b");
    let host_id_b = IdentityKeypair::generate();
    let client_id_b = IdentityKeypair::generate();
    let (store_b, cred_b) = seed_paired_trust(&host_id_b, &client_id_b, "room-net03-b", endpoint_b);
    let sb_b = MockSwitchboard::new();
    let stall_ctrl_b = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let drop_rx_b = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let unblock_b = Arc::new(Notify::new());
    let acceptor_b = Arc::new(CtrlStallAcceptor {
        inner: sb_b.host_acceptor(),
        stall_ctrl_send: Arc::clone(&stall_ctrl_b),
        drop_ctrl_rx: Arc::clone(&drop_rx_b),
        unblock_notify: Arc::clone(&unblock_b),
    });

    let mut cfg_b = fast_session_config();
    cfg_b.heartbeat_interval = Duration::from_millis(120);
    cfg_b.heartbeat_timeout = Duration::from_millis(450);

    let (host_handle_b, mut host_events_b, _ht_b) = HostSessionManager::start(
        "room-net03-b",
        host_id_b,
        Arc::new(InMemoryTrustStoreRepo::with_store(store_b)),
        acceptor_b,
        cfg_b.clone(),
    )
    .unwrap();
    let (client_handle_b, mut client_events_b, client_task_b) = ClientSession::connect(
        cred_b,
        client_id_b,
        sb_b.client_connector("tok-net03-b"),
        cfg_b,
    )
    .unwrap();

    wait_for_event(&mut host_events_b, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut client_events_b, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    // Stall BOTH Control send AND Control rx -> Host heartbeat timeout MUST still fire cleanly (< 2s)!
    stall_ctrl_b.store(true, std::sync::atomic::Ordering::Release);
    drop_rx_b.store(true, std::sync::atomic::Ordering::Release);
    let sess_b = host_handle_b.session().clone();
    let stalled_ctrl_b = tokio::spawn(async move {
        let _ = sess_b
            .send_cursor_state(CursorState {
                visible: true,
                x: 1,
                y: 1,
                cursor_hash: 1,
            })
            .await;
    });

    wait_for_event(&mut host_events_b, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::StateChanged(SessionState::Disconnected))
    })
    .await;

    unblock_b.notify_waiters();
    let _ = stalled_ctrl_b.await;
    client_handle_b.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), client_task_b).await;
    host_handle_b.shutdown().await;
    sb_b.close_acceptor();
}

#[tokio::test]
async fn net05_concurrent_lan_candidates_do_not_abort_inflight_upgrade() {
    use core_proto::LanCandidates;
    use core_transport::{
        Transport, TransportConnectConfig, TransportConnector, TransportError, TransportKind,
        TransportMessage,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct SlowUpgradeTransport {
        inner: Box<dyn Transport>,
        kind_upgraded: Arc<AtomicBool>,
        calls: Arc<AtomicUsize>,
        aborted_calls: Arc<AtomicUsize>,
        fail_first: bool,
    }

    struct AbortGuard {
        completed: bool,
        aborted_calls: Arc<AtomicUsize>,
    }
    impl Drop for AbortGuard {
        fn drop(&mut self) {
            if !self.completed {
                self.aborted_calls.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    #[async_trait::async_trait]
    impl Transport for SlowUpgradeTransport {
        fn kind(&self) -> TransportKind {
            if self.kind_upgraded.load(Ordering::Acquire) {
                TransportKind::QuicLanDirect
            } else {
                self.inner.kind()
            }
        }
        fn conn_id(&self) -> u64 {
            self.inner.conn_id()
        }
        fn initial_control_status(&self) -> core_proto::RelayStatus {
            self.inner.initial_control_status()
        }
        fn is_media_open(&self) -> bool {
            self.inner.is_media_open()
        }
        async fn send(
            &self,
            channel: Channel,
            record: &[u8],
        ) -> Result<core_transport::SendMetrics, TransportError> {
            self.inner.send(channel, record).await
        }
        async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
            self.inner.recv(channel).await
        }
        async fn open_media(&self) -> Result<(), TransportError> {
            self.inner.open_media().await
        }
        async fn close_media(&self) -> Result<(), TransportError> {
            self.inner.close_media().await
        }
        fn stall_metrics(&self, channel: Channel) -> core_transport::StallMetrics {
            self.inner.stall_metrics(channel)
        }
        fn take_media_peak_stall_ms(&self) -> u64 {
            self.inner.take_media_peak_stall_ms()
        }
        async fn try_lan_upgrade(
            &self,
            _candidates: LanCandidates,
        ) -> Result<Option<TransportKind>, TransportError> {
            let mut guard = AbortGuard {
                completed: false,
                aborted_calls: Arc::clone(&self.aborted_calls),
            };
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(120)).await;
            guard.completed = true;
            if self.fail_first && idx == 0 {
                return Ok(None);
            }
            self.kind_upgraded.store(true, Ordering::Release);
            Ok(Some(TransportKind::QuicLanDirect))
        }
        async fn close(&self) -> Result<(), TransportError> {
            self.inner.close().await
        }
    }

    struct SlowUpgradeConnector {
        inner: Arc<dyn TransportConnector>,
        kind_upgraded: Arc<AtomicBool>,
        calls: Arc<AtomicUsize>,
        aborted_calls: Arc<AtomicUsize>,
        fail_first: bool,
    }

    #[async_trait::async_trait]
    impl TransportConnector for SlowUpgradeConnector {
        async fn connect_control(
            &self,
            config: TransportConnectConfig,
        ) -> Result<Box<dyn Transport>, TransportError> {
            let inner = self.inner.connect_control(config).await?;
            Ok(Box::new(SlowUpgradeTransport {
                inner,
                kind_upgraded: Arc::clone(&self.kind_upgraded),
                calls: Arc::clone(&self.calls),
                aborted_calls: Arc::clone(&self.aborted_calls),
                fail_first: self.fail_first,
            }))
        }
    }

    struct TwoWaveCandHostTransport {
        inner: Box<dyn Transport>,
        c1: LanCandidates,
        c2: LanCandidates,
    }

    #[async_trait::async_trait]
    impl Transport for TwoWaveCandHostTransport {
        fn kind(&self) -> TransportKind {
            self.inner.kind()
        }
        fn conn_id(&self) -> u64 {
            self.inner.conn_id()
        }
        fn initial_control_status(&self) -> core_proto::RelayStatus {
            self.inner.initial_control_status()
        }
        fn is_media_open(&self) -> bool {
            self.inner.is_media_open()
        }
        async fn send(
            &self,
            channel: Channel,
            record: &[u8],
        ) -> Result<core_transport::SendMetrics, TransportError> {
            self.inner.send(channel, record).await
        }
        async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
            self.inner.recv(channel).await
        }
        async fn open_media(&self) -> Result<(), TransportError> {
            self.inner.open_media().await
        }
        async fn close_media(&self) -> Result<(), TransportError> {
            self.inner.close_media().await
        }
        fn stall_metrics(&self, channel: Channel) -> core_transport::StallMetrics {
            self.inner.stall_metrics(channel)
        }
        fn take_media_peak_stall_ms(&self) -> u64 {
            self.inner.take_media_peak_stall_ms()
        }
        fn local_lan_candidates(&self) -> Option<LanCandidates> {
            Some(self.c1.clone())
        }
        async fn discover_local_lan_candidates(&self) -> Option<LanCandidates> {
            tokio::time::sleep(Duration::from_millis(25)).await;
            Some(self.c2.clone())
        }
        async fn close(&self) -> Result<(), TransportError> {
            self.inner.close().await
        }
    }

    struct TwoWaveCandAcceptor {
        inner: Arc<dyn core_client::HostTransportAcceptor>,
        c1: LanCandidates,
        c2: LanCandidates,
    }

    #[async_trait::async_trait]
    impl core_client::HostTransportAcceptor for TwoWaveCandAcceptor {
        async fn accept_control(&self) -> Result<Box<dyn Transport>, ClientError> {
            let inner = self.inner.accept_control().await?;
            Ok(Box::new(TwoWaveCandHostTransport {
                inner,
                c1: self.c1.clone(),
                c2: self.c2.clone(),
            }))
        }
    }

    // Subcase 1 (fail_first=false): Attempt #1 succeeds while STUN #2 arrives -> #1 is NOT aborted and #2 is discarded!
    // Subcase 2 (fail_first=true): Attempt #1 fails while STUN #2 arrives -> #1 is NOT aborted and #2 runs immediately!
    for fail_first in [false, true] {
        let (endpoint, _) = make_endpoint_with_cert("tok-net05-conc");
        let host_id = IdentityKeypair::generate();
        let client_id = IdentityKeypair::generate();
        let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-net05-conc", endpoint);
        let sb = MockSwitchboard::new();

        let c1 = LanCandidates {
            addrs: vec!["127.0.0.1:4433".into()],
            probe_token: [0x11; 16],
        };
        let c2 = LanCandidates {
            addrs: vec!["127.0.0.1:4433".into(), "192.168.1.10:4433".into()],
            probe_token: [0x11; 16],
        };
        let host_acceptor = Arc::new(TwoWaveCandAcceptor {
            inner: sb.host_acceptor(),
            c1,
            c2,
        });

        let kind_upgraded = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let aborted_calls = Arc::new(AtomicUsize::new(0));
        let connector = Arc::new(SlowUpgradeConnector {
            inner: sb.client_connector("tok-net05-conc"),
            kind_upgraded: Arc::clone(&kind_upgraded),
            calls: Arc::clone(&calls),
            aborted_calls: Arc::clone(&aborted_calls),
            fail_first,
        });

        let mut cfg = fast_session_config();
        cfg.enable_lan_probe = true;

        let (host_handle, mut host_events, _ht) = HostSessionManager::start(
            "room-net05-conc",
            host_id,
            Arc::new(InMemoryTrustStoreRepo::with_store(store)),
            host_acceptor,
            cfg.clone(),
        )
        .unwrap();
        let (client_handle, mut client_events, client_task) =
            ClientSession::connect(cred, client_id, connector, cfg).unwrap();

        wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
            matches!(e, SessionEvent::PeerAuthenticated { .. })
        })
        .await;
        wait_for_event(&mut client_events, Duration::from_secs(3), |e| {
            matches!(
                e,
                SessionEvent::StateChanged(SessionState::Connected {
                    transport: TransportKind::QuicLanDirect
                })
            )
        })
        .await;

        assert_eq!(
            aborted_calls.load(Ordering::SeqCst),
            0,
            "concurrent LanCandidates MUST NOT abort an in-flight try_lan_upgrade (fail_first={fail_first})"
        );
        if fail_first {
            assert_eq!(
                calls.load(Ordering::SeqCst),
                2,
                "queued follow-up LanCandidates must run immediately after #1 fails"
            );
        } else {
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "queued follow-up LanCandidates must be discarded once #1 succeeds"
            );
        }

        client_handle.disconnect().await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), client_task).await;
        host_handle.shutdown().await;
        sb.close_acceptor();
    }
}

#[test]
fn net06_aead_session_delivers_late_pre_upgrade_key_up_and_rejects_duplicate() {
    use core_proto::SessionKeys;
    let keys = SessionKeys {
        k_h2c_ctrl: [11; 32],
        k_c2h_ctrl: [22; 32],
        k_h2c_media: [33; 32],
        k_c2h_media: [44; 32],
        cipher_suite: core_proto::CipherSuite::ChaCha20Poly1305,
    };
    let mut client = AeadSession::new(keys.clone(), Direction::ClientToHost);
    let mut host = AeadSession::new(keys, Direction::HostToClient);

    let key_down = client
        .build_and_encrypt(
            Channel::Control,
            FramePayload::KeyEvent(core_proto::KeyEvent {
                scancode: 0x1E,
                vk: 0x41,
                pressed: true,
                modifiers: 0,
            }),
        )
        .unwrap();
    let key_up = client
        .build_and_encrypt(
            Channel::Control,
            FramePayload::KeyEvent(core_proto::KeyEvent {
                scancode: 0x1E,
                vk: 0x41,
                pressed: false,
                modifiers: 0,
            }),
        )
        .unwrap();
    let direct_idr = client
        .build_and_encrypt(
            Channel::Control,
            FramePayload::RequestIdr(core_proto::RequestIdr {
                reason: IdrReason::Recovery,
            }),
        )
        .unwrap();

    // Deliver KeyEvent(DOWN) (nonce 1), then fast direct RequestIdr (nonce 3), THEN late relay KeyEvent(UP) (nonce 2)!
    let f1 = host.decrypt_and_validate(Channel::Control, &key_down).unwrap();
    assert!(matches!(f1.payload, FramePayload::KeyEvent(k) if k.pressed));
    let f3 = host.decrypt_and_validate(Channel::Control, &direct_idr).unwrap();
    assert!(matches!(f3.payload, FramePayload::RequestIdr(_)));
    let f2 = host
        .decrypt_and_validate(Channel::Control, &key_up)
        .expect("late unseen pre-upgrade KeyEvent(UP) must be delivered via sliding-window ReplayGuard");
    assert!(matches!(f2.payload, FramePayload::KeyEvent(k) if !k.pressed));

    // Replaying KeyEvent(UP) a second time MUST still be rejected!
    assert!(matches!(
        host.decrypt_and_validate(Channel::Control, &key_up),
        Err(ClientError::Proto(core_proto::ProtoError::ReplayNonce { .. }))
    ));
}

#[test]
fn sec06_file_stores_write_atomically_without_leftover_temps() {
    use core_client::{
        load_relay_config_uri, save_relay_config_uri, FileCredentialStore, FileTrustStoreRepo,
    };

    let root = std::env::temp_dir().join(format!(
        "rp-sec06-client-test-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let priv_dir = root.join("client-private");
    let cred_path = priv_dir.join("credentials.postcard");
    let trust_path = priv_dir.join("trust.postcard");
    let uri_path = priv_dir.join("relay.txt");

    let cred_store = FileCredentialStore::new(&cred_path);
    let id = IdentityKeypair::generate();
    cred_store.save_identity(&id).unwrap();
    assert_eq!(cred_store.load_identity().unwrap().unwrap().public_bytes(), id.public_bytes());

    let trust_repo = FileTrustStoreRepo::new(&trust_path);
    let mut ts = core_proto::TrustStore::new();
    ts.upsert(core_proto::TrustedDevice {
        device_id: id.device_id(),
        device_name: "Pixel".into(),
        client_id_pub: id.public_bytes(),
        trust_secret: [0x55; 32],
        paired_at: 123,
        revoked: false,
    });
    trust_repo.save_trust_store(&ts).unwrap();
    assert_eq!(trust_repo.load_trust_store().unwrap().list().len(), 1);

    let (ep, _) = make_endpoint_with_cert("tok-sec06-client");
    let uri = ep.to_uri().unwrap();
    save_relay_config_uri(&uri_path, &uri).unwrap();
    let (loaded_uri, _) = load_relay_config_uri(&uri_path).unwrap().unwrap();
    assert_eq!(loaded_uri, uri);

    for entry in std::fs::read_dir(&priv_dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(!name.contains(".tmp."), "leftover temp file found: {name}");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for p in [&cred_path, &trust_path, &uri_path] {
            let mode = std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{} must be 0o600", p.display());
        }
        let dir_mode = std::fs::metadata(&priv_dir).unwrap().permissions().mode() & 0o700;
        assert_eq!(dir_mode, 0o700, "private client dir must be 0o700");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn live_set_p2p_enabled_and_refresh_candidates_toggles_direct_without_disconnect() {
    use core_client::DirectPathKind;

    let endpoint = RelayEndpointConfig {
        wss_url: "wss://127.0.0.1:8443/v1/connect".into(),
        quic_addr: None,
        relay_token: "tok-p2p-live".into(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-p2p-live", endpoint.clone());

    let relay = StandbyRelayMock::new("tok-p2p-live", true);
    let acceptor = Arc::new(
        RelayHostAcceptor::new(
            "room-p2p-live",
            endpoint,
            relay.connector(),
            TransportMode::Auto,
        )
        .with_lan_config(Some("127.0.0.1:0".parse().unwrap()), true, None, None)
        .with_stun_servers(Vec::new()),
    );
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::with_store(store));

    let mut cfg = fast_session_config();
    cfg.enable_lan_probe = true;
    cfg.stun_servers.clear();

    let (host_handle, mut host_events, _ht) = HostSessionManager::start(
        "room-p2p-live",
        host_id,
        trust_repo,
        acceptor,
        cfg.clone(),
    )
    .unwrap();
    let (client_handle, mut client_events, _ct) =
        ClientSession::connect(cred, client_id, relay.connector(), cfg).unwrap();

    wait_for_event(&mut host_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await;
    wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::Authenticated { .. })
    })
    .await;

    for _ in 0..80 {
        if host_handle.stats().direct_path == DirectPathKind::LanDirect
            && client_handle.stats().direct_path == DirectPathKind::LanDirect
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(host_handle.stats().direct_path, DirectPathKind::LanDirect);
    assert_eq!(client_handle.stats().direct_path, DirectPathKind::LanDirect);
    assert!(client_handle.stats().direct_control_active);

    // 1. Live disable P2P on Client -> reverts to relay without disconnect and delivers Media cleanly.
    client_handle.set_p2p_enabled(false).await.unwrap();
    for _ in 0..60 {
        if client_handle.stats().direct_path == DirectPathKind::None {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(client_handle.stats().direct_path, DirectPathKind::None);
    assert!(!client_handle.stats().direct_control_active);
    assert!(matches!(
        client_handle.state(),
        SessionState::Connected { .. }
    ));
    assert_eq!(client_handle.stats().reconnect_count, 0);

    // Send a Media frame over relay after P2P disabled; Client receives it immediately.
    host_handle
        .session()
        .send_video_frame(VideoFrame {
            is_idr: true,
            data: vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x11],
        })
        .await
        .unwrap();
    match wait_for_event(&mut client_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::VideoFrame { .. })
    })
    .await
    {
        SessionEvent::VideoFrame { frame, .. } => {
            assert_eq!(frame.data, vec![0x00, 0x00, 0x00, 0x01, 0x67, 0x11]);
        }
        _ => unreachable!(),
    }

    // 2. Live re-enable P2P + refresh candidates -> upgrades cleanly back to LanDirect!
    client_handle.set_p2p_enabled(true).await.unwrap();
    client_handle.refresh_p2p_candidates().await.unwrap();
    for _ in 0..80 {
        if client_handle.stats().direct_path == DirectPathKind::LanDirect
            && host_handle.stats().direct_path == DirectPathKind::LanDirect
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(client_handle.stats().direct_path, DirectPathKind::LanDirect);
    assert_eq!(client_handle.stats().reconnect_count, 0);

    client_handle.disconnect().await.unwrap();
    host_handle.shutdown().await;
}

#[tokio::test]
async fn milestone2_preview_non_preempting_interactive_takeover_and_inplace_upgrade() {
    use core_proto::{SessionMode, SessionModeConfig};

    let (endpoint, _) = make_endpoint_with_cert("tok-m2-preview");
    let room_id = "room-m2-preview".to_owned();
    let host_id = IdentityKeypair::generate();
    let client_a_id = IdentityKeypair::generate();
    let client_b_id = IdentityKeypair::generate();
    let sb = MockSwitchboard::new();

    let (mut initial_trust, cred_a) =
        seed_paired_trust(&host_id, &client_a_id, &room_id, endpoint.clone());
    let secret_b = [0x32u8; 32];
    initial_trust.upsert(TrustedDevice {
        device_id: client_b_id.device_id(),
        client_id_pub: client_b_id.public_bytes(),
        device_name: "Client B".into(),
        trust_secret: secret_b,
        paired_at: 1,
        revoked: false,
    });
    let cred_b = ClientCredential {
        room_id: room_id.clone(),
        host_id_pub: host_id.public_bytes(),
        trust_secret: secret_b,
        relay_config: endpoint,
        paired_at_sec: 1,
    };

    let mut host_cfg = fast_session_config();
    host_cfg.enable_lan_probe = false;
    let (host_handle, mut host_events, _host_task) = HostSessionManager::start(
        room_id.clone(),
        host_id,
        Arc::new(InMemoryTrustStoreRepo::with_store(initial_trust)),
        sb.host_acceptor(),
        host_cfg,
    )
    .unwrap();

    let mut interactive_cfg = fast_session_config();
    interactive_cfg.enable_lan_probe = false;
    interactive_cfg.reconnect.enabled = false;

    let mut preview_cfg = fast_session_config();
    preview_cfg.enable_lan_probe = false;
    preview_cfg.reconnect.enabled = false;
    preview_cfg.initial_session_mode = Some(SessionModeConfig {
        mode: SessionMode::Preview,
        max_bitrate_kbps: 900,
        target_fps: 12,
        composite_dual_monitor: true,
        target_monitor_index: u32::MAX,
    });

    // (a) Active Interactive A rejects newcomer Preview B with host_busy_interactive without drop.
    let (a_handle, mut a_events, _a_task) = ClientSession::connect(
        cred_a.clone(),
        client_a_id.clone(),
        sb.client_connector("tok-m2-preview"),
        interactive_cfg.clone(),
    )
    .unwrap();
    match wait_for_event(&mut host_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await
    {
        SessionEvent::PeerAuthenticated {
            device_id,
            is_preview,
            ..
        } => {
            assert_eq!(device_id, client_a_id.device_id());
            assert!(!is_preview);
        }
        _ => unreachable!(),
    }
    let _ = wait_for_event(&mut a_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::StateChanged(SessionState::Connected { .. }))
    })
    .await;

    let (b_handle, mut b_events, _b_task) = ClientSession::connect(
        cred_b.clone(),
        client_b_id.clone(),
        sb.client_connector("tok-m2-preview"),
        preview_cfg.clone(),
    )
    .unwrap();
    match wait_for_event(&mut b_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::AuthRejected { .. })
    })
    .await
    {
        SessionEvent::AuthRejected { reason, .. } => {
            assert!(reason.contains("host_busy_interactive"), "unexpected reason: {reason}");
        }
        _ => unreachable!(),
    }
    assert!(
        matches!(a_handle.state(), SessionState::Connected { .. }),
        "Interactive client A must stay undisturbed when Preview B connects"
    );
    let _ = b_handle.disconnect().await;
    a_handle.disconnect().await.unwrap();
    let _ = wait_for_event(&mut host_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::StateChanged(SessionState::Disconnected))
    })
    .await;

    // (b) Connect Preview B, verify Preview auth + SessionModeConfig, then Interactive A supersedes it.
    let (b_prev_handle, mut b_prev_events, _bp_task) = ClientSession::connect(
        cred_b.clone(),
        client_b_id.clone(),
        sb.client_connector("tok-m2-preview"),
        preview_cfg.clone(),
    )
    .unwrap();
    match wait_for_event(&mut host_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::PeerAuthenticated { .. })
    })
    .await
    {
        SessionEvent::PeerAuthenticated {
            device_id,
            is_preview,
            ..
        } => {
            assert_eq!(device_id, client_b_id.device_id());
            assert!(is_preview);
        }
        _ => unreachable!(),
    }
    let _ = wait_for_event(&mut b_prev_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::StateChanged(SessionState::Connected { .. }))
    })
    .await;
    let _ = wait_for_event(&mut host_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::SessionModeChanged(cfg) if cfg.mode == SessionMode::Preview)
    })
    .await;

    let (a2_handle, _a2_events, _a2_task) = ClientSession::connect(
        cred_a,
        client_a_id.clone(),
        sb.client_connector("tok-m2-preview"),
        interactive_cfg,
    )
    .unwrap();
    match wait_for_event(&mut host_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::SessionReplaced { .. })
    })
    .await
    {
        SessionEvent::SessionReplaced {
            old_device_id,
            new_device_id,
        } => {
            assert_eq!(old_device_id, client_b_id.device_id());
            assert_eq!(new_device_id, client_a_id.device_id());
        }
        _ => unreachable!(),
    }
    let _ = b_prev_handle.disconnect().await;
    a2_handle.disconnect().await.unwrap();
    let _ = wait_for_event(&mut host_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::StateChanged(SessionState::Disconnected))
    })
    .await;

    // (c) Preview B upgrades in-place to Interactive over the exact same E2EE connection (0 reconnect).
    let (b_up_handle, mut b_up_events, _bu_task) = ClientSession::connect(
        cred_b,
        client_b_id,
        sb.client_connector("tok-m2-preview"),
        preview_cfg,
    )
    .unwrap();
    let _ = wait_for_event(&mut b_up_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::StateChanged(SessionState::Connected { .. }))
    })
    .await;
    let _ = wait_for_event(&mut host_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::SessionModeChanged(cfg) if cfg.mode == SessionMode::Preview)
    })
    .await;

    b_up_handle
        .send_session_mode(SessionModeConfig {
            mode: SessionMode::Interactive,
            max_bitrate_kbps: 0,
            target_fps: 0,
            composite_dual_monitor: false,
            target_monitor_index: 1,
        })
        .await
        .unwrap();
    match wait_for_event(&mut host_events, Duration::from_secs(3), |e| {
        matches!(e, SessionEvent::SessionModeChanged(cfg) if cfg.mode == SessionMode::Interactive)
    })
    .await
    {
        SessionEvent::SessionModeChanged(cfg) => {
            assert_eq!(cfg.target_monitor_index, 1);
            assert!(!cfg.composite_dual_monitor);
        }
        _ => unreachable!(),
    }
    assert_eq!(b_up_handle.stats().reconnect_count, 0);

    b_up_handle.disconnect().await.unwrap();
    host_handle.shutdown().await;
}

#[tokio::test]
async fn high_rtt_media_replay_window_and_non_fatal_out_of_window_drop() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use core_proto::RelayStatus;
    use core_transport::{
        SendMetrics, StallMetrics, StallTracker, Transport, TransportConnectConfig,
        TransportConnector, TransportError, TransportKind, TransportMessage,
    };
    use tokio::sync::Mutex as AsyncMutex;

    struct DirectTestTransport {
        ctrl_tx: mpsc::Sender<TransportMessage>,
        ctrl_rx: AsyncMutex<mpsc::Receiver<TransportMessage>>,
        media_rx: AsyncMutex<mpsc::Receiver<TransportMessage>>,
        media_open: AtomicBool,
        closed: AtomicBool,
        stall: StallTracker,
    }
    #[async_trait::async_trait]
    impl Transport for DirectTestTransport {
        fn kind(&self) -> TransportKind {
            TransportKind::NoiseUdp
        }
        fn conn_id(&self) -> u64 {
            1
        }
        fn initial_control_status(&self) -> RelayStatus {
            RelayStatus::PeerPaired
        }
        fn is_media_open(&self) -> bool {
            self.media_open.load(Ordering::Acquire)
        }
        async fn send(&self, ch: Channel, rec: &[u8]) -> Result<SendMetrics, TransportError> {
            if self.closed.load(Ordering::Acquire) {
                return Err(TransportError::Closed);
            }
            if ch == Channel::Control {
                let _ = self
                    .ctrl_tx
                    .send(TransportMessage::WireRecord(bytes::Bytes::copy_from_slice(
                        rec,
                    )))
                    .await;
            }
            Ok(SendMetrics { send_stall_ms: 0 })
        }
        async fn recv(&self, ch: Channel) -> Result<TransportMessage, TransportError> {
            match ch {
                Channel::Control => self
                    .ctrl_rx
                    .lock()
                    .await
                    .recv()
                    .await
                    .ok_or(TransportError::Closed),
                Channel::Media => self
                    .media_rx
                    .lock()
                    .await
                    .recv()
                    .await
                    .ok_or(TransportError::Closed),
            }
        }
        async fn open_media(&self) -> Result<(), TransportError> {
            self.media_open.store(true, Ordering::Release);
            Ok(())
        }
        async fn close_media(&self) -> Result<(), TransportError> {
            self.media_open.store(false, Ordering::Release);
            Ok(())
        }
        fn stall_metrics(&self, _ch: Channel) -> StallMetrics {
            self.stall.snapshot()
        }
        fn take_media_peak_stall_ms(&self) -> u64 {
            0
        }
        async fn close(&self) -> Result<(), TransportError> {
            self.closed.store(true, Ordering::Release);
            Ok(())
        }
    }
    struct OnceConn(AsyncMutex<Option<Box<dyn Transport>>>);
    #[async_trait::async_trait]
    impl TransportConnector for OnceConn {
        async fn connect_control(
            &self,
            _cfg: TransportConnectConfig,
        ) -> Result<Box<dyn Transport>, TransportError> {
            self.0.lock().await.take().ok_or(TransportError::Closed)
        }
    }

    let (endpoint, _) = make_endpoint_with_cert("tok-media-replay");
    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let (store, cred) = seed_paired_trust(&host_id, &client_id, "room-media-replay", endpoint);

    let (h2c_ctrl_tx, h2c_ctrl_rx) = mpsc::channel(32);
    let (c2h_ctrl_tx, mut c2h_ctrl_rx) = mpsc::channel(32);
    let (h2c_media_tx, h2c_media_rx) = mpsc::channel(2048);

    let tr = Box::new(DirectTestTransport {
        ctrl_tx: c2h_ctrl_tx,
        ctrl_rx: AsyncMutex::new(h2c_ctrl_rx),
        media_rx: AsyncMutex::new(h2c_media_rx),
        media_open: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        stall: StallTracker::default(),
    });
    let (cli_handle, mut cli_events, cli_task) = ClientSession::connect(
        cred,
        client_id,
        Arc::new(OnceConn(AsyncMutex::new(Some(tr)))),
        fast_session_config(),
    )
    .unwrap();

    let Some(TransportMessage::WireRecord(hb)) = c2h_ctrl_rx.recv().await else {
        panic!("expected hello");
    };
    let FramePayload::AuthHello(hello) =
        core_client::decode_pre_auth_control(&hb).unwrap().payload
    else {
        panic!("hello");
    };
    let (h_hs, chal) =
        HostAuthHandshake::process_hello(&host_id, "room-media-replay", &store, &hello).unwrap();
    h2c_ctrl_tx
        .send(TransportMessage::WireRecord(
            encode_cleartext(&Frame::new(1, 0, FramePayload::AuthChallenge(chal)).unwrap())
                .unwrap()
                .into(),
        ))
        .await
        .unwrap();
    let Some(TransportMessage::WireRecord(cb)) = c2h_ctrl_rx.recv().await else {
        panic!("expected confirm");
    };
    let FramePayload::AuthConfirm(confirm) =
        core_client::decode_pre_auth_control(&cb).unwrap().payload
    else {
        panic!("confirm");
    };
    let keys = h_hs.process_confirm(&confirm).unwrap();
    let mut host_aead = AeadSession::new(keys, Direction::HostToClient);

    wait_for_event(&mut cli_events, Duration::from_secs(2), |e| {
        matches!(e, SessionEvent::StateChanged(SessionState::Connected { .. }))
    })
    .await;

    // 1. Encrypt an early IDR (nonce 0), overtake it with 120 datagram P-frames (nonces 1..=120),
    //    then deliver nonce 0 -> must decrypt cleanly via 1024-slot media ReplayGuard!
    let late_idr = host_aead
        .build_and_encrypt(
            Channel::Media,
            FramePayload::VideoFrame(VideoFrame {
                is_idr: true,
                data: vec![0, 0, 0, 1, 0x65, 0x11],
            }),
        )
        .unwrap();
    for i in 1u8..=120 {
        let p = host_aead
            .build_and_encrypt(
                Channel::Media,
                FramePayload::VideoFrame(VideoFrame {
                    is_idr: false,
                    data: vec![0, 0, 0, 1, 0x41, i],
                }),
            )
            .unwrap();
        h2c_media_tx
            .send(TransportMessage::WireRecord(p.into()))
            .await
            .unwrap();
    }
    h2c_media_tx
        .send(TransportMessage::WireRecord(late_idr.into()))
        .await
        .unwrap();

    let saw_late_idr = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(ev) = cli_events.recv().await {
            match ev {
                ev @ SessionEvent::ProtocolViolation { .. } => {
                    panic!("120-nonce overtaken IDR must not trigger ProtocolViolation: {ev:?}");
                }
                SessionEvent::VideoFrame { frame, .. }
                    if frame.is_idr && frame.data.last() == Some(&0x11) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        false
    })
    .await
    .unwrap();
    assert!(saw_late_idr);

    // 2. Encrypt nonce 121 (held back), push 1050 frames (nonces 122..=1171) so nonce 121 falls
    //    >1024 behind last_seen_nonce, deliver stale nonce 121, then fresh IDR nonce 1172 ->
    //    nonce 121 MUST be dropped silently (NO ProtocolViolation / NO disconnect!) and 1172 delivered.
    let stale_oob = host_aead
        .build_and_encrypt(
            Channel::Media,
            FramePayload::VideoFrame(VideoFrame {
                is_idr: true,
                data: vec![0, 0, 0, 1, 0x65, 0x22],
            }),
        )
        .unwrap();
    for _ in 0..1050 {
        let p = host_aead
            .build_and_encrypt(
                Channel::Media,
                FramePayload::AudioFrame(core_proto::AudioFrame {
                    data: vec![1, 2, 3, 4],
                }),
            )
            .unwrap();
        h2c_media_tx
            .send(TransportMessage::WireRecord(p.into()))
            .await
            .unwrap();
    }
    let fresh_idr = host_aead
        .build_and_encrypt(
            Channel::Media,
            FramePayload::VideoFrame(VideoFrame {
                is_idr: true,
                data: vec![0, 0, 0, 1, 0x65, 0x33],
            }),
        )
        .unwrap();
    h2c_media_tx
        .send(TransportMessage::WireRecord(stale_oob.into()))
        .await
        .unwrap();
    h2c_media_tx
        .send(TransportMessage::WireRecord(fresh_idr.into()))
        .await
        .unwrap();

    let saw_fresh_idr = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = cli_events.recv().await {
            match ev {
                ev @ SessionEvent::ProtocolViolation { .. } => {
                    panic!("out-of-window media ReplayNonce must be non-fatal: {ev:?}");
                }
                SessionEvent::VideoFrame { frame, .. }
                    if frame.is_idr && frame.data.last() == Some(&0x22) =>
                {
                    panic!("out-of-window stale IDR must be dropped");
                }
                SessionEvent::VideoFrame { frame, .. }
                    if frame.is_idr && frame.data.last() == Some(&0x33) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        false
    })
    .await
    .unwrap();
    assert!(saw_fresh_idr);

    cli_handle.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), cli_task).await;
}
