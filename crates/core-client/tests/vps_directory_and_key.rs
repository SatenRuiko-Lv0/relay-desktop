use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::watch;

use core_client::{
    discover_online_hosts, enroll_with_vps_key, fetch_relay_geo_policy,
    run_host_directory_announcer, set_relay_geo_policy, ClientError, ClientSession, GeoPolicyMode,
    HostAnnounceStatus, HostSessionManager, InMemoryCredentialStore, InMemoryTrustStoreRepo,
    RelayHostAcceptor, SessionConfig, SessionState, VpsRegion,
};
use core_proto::{IdentityKeypair, RelayEndpointConfig};
use core_transport::{
    DefaultTransportConnector, NetworkRouteCache, TransportConnector, TransportMode,
};
use relay_server::cert::{build_rustls_server_config, generate_self_signed_cert};
use relay_server::hub::RelayHub;
use relay_server::wss::run_wss_listener;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

struct TestRelay {
    hub: Arc<RelayHub>,
    endpoint: RelayEndpointConfig,
    shutdown_tx: watch::Sender<bool>,
}

async fn start_test_relay(token: &str) -> TestRelay {
    let generated = generate_self_signed_cert(&[]).expect("cert");
    let cert_der = CertificateDer::from(generated.cert_der.clone());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(generated.key_der.clone()));
    let tls_cfg = build_rustls_server_config(vec![cert_der], key_der, vec![]).expect("tls");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let hub = RelayHub::new(token.to_string());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let hub_clone = Arc::clone(&hub);
    tokio::spawn(async move {
        let _ = run_wss_listener(
            listener,
            tls_cfg,
            hub_clone,
            "/v1/connect".to_string(),
            shutdown_rx,
        )
        .await;
    });

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", addr.port()),
        quic_addr: None,
        relay_token: token.to_string(),
        tls_sha256: Some(generated.tls_sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };

    TestRelay {
        hub,
        endpoint,
        shutdown_tx,
    }
}

#[tokio::test]
async fn vps_directory_announce_discover_vps_key_enroll_block_and_unblock() {
    let relay = start_test_relay("personal-vps-secret-token-0123456789abcdef").await;

    // 1. Wrong relay token is strictly rejected by /v1/directory.
    let mut bad_ep = relay.endpoint.clone();
    bad_ep.relay_token = "wrong-token".to_string();
    let err = discover_online_hosts(&bad_ep, Duration::from_secs(3))
        .await
        .expect_err("wrong token must be rejected");
    assert!(
        matches!(err, ClientError::RelayAuthRejected(_)),
        "expected RelayAuthRejected, got {err:?}"
    );

    // 2. Empty directory before any host announces.
    let initial = discover_online_hosts(&relay.endpoint, Duration::from_secs(3))
        .await
        .expect("list empty");
    assert!(initial.is_empty());

    // 3. Start host with VPS-Key auto-enroll enabled + announcer.
    let room_id = "pc-studio-room".to_string();
    let host_id = IdentityKeypair::generate();
    let trust_repo = Arc::new(InMemoryTrustStoreRepo::new());
    let connector: Arc<dyn TransportConnector> =
        Arc::new(DefaultTransportConnector::new(Arc::new(NetworkRouteCache::default())));
    let acceptor = Arc::new(RelayHostAcceptor::new(
        room_id.clone(),
        relay.endpoint.clone(),
        Arc::clone(&connector),
        TransportMode::ForceWss,
    ));
    let host_cfg = SessionConfig {
        transport_mode: TransportMode::ForceWss,
        enable_lan_probe: false,
        allow_vps_key_auto_enroll: true,
        ..SessionConfig::default()
    };

    let (host_handle, mut host_events, _host_task) = HostSessionManager::start(
        room_id.clone(),
        host_id.clone(),
        trust_repo,
        acceptor,
        host_cfg,
    )
    .expect("host start");

    let (ann_status_tx, ann_status_rx) = watch::channel(HostAnnounceStatus {
        room_id: room_id.clone(),
        host_name: "My-Workstation".to_string(),
        host_id_pub: host_id.public_bytes(),
        width: 2560,
        height: 1440,
        fps: 60,
        in_session: false,
        active_client_name: None,
        locked: false,
        screen_state: core_client::HostScreenState::Unknown,
        platform: core_proto::HostPlatform::Windows,
    });
    let (ann_stop_tx, ann_stop_rx) = watch::channel(false);
    let ann_ep = relay.endpoint.clone();
    let ann_task = tokio::spawn(async move {
        run_host_directory_announcer(ann_ep, ann_status_rx, ann_stop_rx).await;
    });

    // Wait until host appears in /v1/directory.
    let discovered = loop {
        let hosts = discover_online_hosts(&relay.endpoint, Duration::from_secs(3))
            .await
            .expect("list hosts");
        if !hosts.is_empty() {
            break hosts;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].room_id, room_id);
    assert_eq!(discovered[0].host_name, "My-Workstation");
    assert_eq!(discovered[0].host_id_pub, host_id.public_bytes());
    assert_eq!(discovered[0].width, 2560);
    assert_eq!(discovered[0].fps, 60);

    // 4. Client enrolls with VPS key (NO expiring pairing code!) and immediately connects.
    let client_id = IdentityKeypair::generate();
    let client_store = Arc::new(InMemoryCredentialStore::new());
    let client_cfg = SessionConfig {
        transport_mode: TransportMode::ForceWss,
        enable_lan_probe: false,
        ..SessionConfig::default()
    };

    let cred = enroll_with_vps_key(
        &relay.endpoint,
        &discovered[0].room_id,
        discovered[0].host_id_pub,
        &client_id,
        "Pixel-9-Pro",
        Arc::clone(&connector),
        client_store.as_ref(),
        &client_cfg,
    )
    .await
    .expect("vps key enroll");
    assert_eq!(cred.room_id, room_id);

    let (client_handle, _client_events, _client_task) = ClientSession::connect(
        cred.clone(),
        client_id.clone(),
        Arc::clone(&connector),
        client_cfg.clone(),
    )
    .expect("client connect");

    let mut host_state = host_handle.subscribe_state();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(*host_state.borrow(), SessionState::Connected { .. }) {
                break;
            }
            host_state.changed().await.expect("state");
        }
    })
    .await
    .expect("connected");

    // Verify active_client_info returns device_id & device_name.
    let (active_dev_id, active_dev_name) = host_handle
        .active_client_info()
        .expect("active_client_info");
    assert_eq!(active_dev_name, "Pixel-9-Pro");

    // 5. Block/revoke device -> kicks active client & blocks subsequent VPS-Key re-enroll!
    assert!(host_handle
        .revoke_device(&active_dev_id)
        .await
        .expect("revoke"));
    let _ = client_handle.disconnect().await;

    let re_enroll_err = enroll_with_vps_key(
        &relay.endpoint,
        &room_id,
        host_id.public_bytes(),
        &client_id,
        "Pixel-9-Pro",
        Arc::clone(&connector),
        client_store.as_ref(),
        &client_cfg,
    )
    .await
    .expect_err("revoked device must be rejected even with valid VPS key");
    assert!(
        matches!(re_enroll_err, ClientError::PairingFailed(_)),
        "expected PairingFailed, got {re_enroll_err:?}"
    );

    // 6. Unblock device -> re-enroll succeeds again!
    assert!(host_handle
        .unrevoke_device(&active_dev_id)
        .expect("unrevoke"));
    let cred2 = enroll_with_vps_key(
        &relay.endpoint,
        &room_id,
        host_id.public_bytes(),
        &client_id,
        "Pixel-9-Pro",
        Arc::clone(&connector),
        client_store.as_ref(),
        &client_cfg,
    )
    .await
    .expect("unrevoked device should enroll again");
    assert_eq!(cred2.room_id, room_id);

    // 7. Token rotation (kick_all) immediately clears online host directory!
    relay.hub.kick_all();
    let after_kick = discover_online_hosts(&relay.endpoint, Duration::from_secs(3))
        .await
        .expect("list after kick");
    assert!(
        after_kick.is_empty(),
        "directory should be cleared on kick_all"
    );

    // Clean teardown
    let _ = ann_status_tx;
    let _ = ann_stop_tx.send(true);
    let _ = ann_task.await;
    host_handle.shutdown().await;
    let _ = host_events.try_recv();
    let _ = relay.shutdown_tx.send(true);
}

#[test]
fn preview_crypto_roundtrip_and_tamper_rejection() {
    let host_id = IdentityKeypair::generate();
    let other_host = IdentityKeypair::generate();
    let upload = core_client::HostPreviewUpload {
        screen_state: core_client::HostScreenState::Locked,
        locked: true,
        width: 576,
        height: 360,
        captured_at_ms: 123_456,
        jpeg_bytes: Some(vec![0xFF, 0xD8, 0xFF, 0xE0, 0x01, 0x02, 0xFF, 0xD9]),
    };
    let b64 = core_client::encrypt_host_preview(
        "tok-preview-test",
        &host_id.public_bytes(),
        "room-prev-1",
        &upload,
    )
    .expect("encrypt")
    .expect("some b64");

    let pt = core_client::decrypt_host_preview(
        "tok-preview-test",
        &host_id.public_bytes(),
        "room-prev-1",
        core_client::HostScreenState::Locked,
        true,
        576,
        360,
        123_456,
        &b64,
    )
    .expect("decrypt");
    assert_eq!(pt, upload.jpeg_bytes.unwrap());

    assert!(core_client::decrypt_host_preview(
        "wrong-token",
        &host_id.public_bytes(),
        "room-prev-1",
        core_client::HostScreenState::Locked,
        true,
        576,
        360,
        123_456,
        &b64,
    )
    .is_err());

    assert!(core_client::decrypt_host_preview(
        "tok-preview-test",
        &other_host.public_bytes(),
        "room-prev-1",
        core_client::HostScreenState::Locked,
        true,
        576,
        360,
        123_456,
        &b64,
    )
    .is_err());

    assert!(core_client::decrypt_host_preview(
        "tok-preview-test",
        &host_id.public_bytes(),
        "room-prev-1",
        core_client::HostScreenState::Active,
        false,
        576,
        360,
        123_456,
        &b64,
    )
    .is_err());
}

#[tokio::test]
async fn directory_watcher_drives_host_preview_toggle_and_delivers_e2ee_jpeg() {
    let relay = start_test_relay("tok-watch-preview-0123456789abcdef").await;
    let host_id = IdentityKeypair::generate();
    let (_st_tx, st_rx) = watch::channel(HostAnnounceStatus {
        room_id: "room-watch-1".to_string(),
        host_name: "Preview-PC".to_string(),
        host_id_pub: host_id.public_bytes(),
        width: 1920,
        height: 1080,
        fps: 60,
        in_session: false,
        active_client_name: None,
        locked: false,
        screen_state: core_client::HostScreenState::Active,
        platform: core_proto::HostPlatform::Windows,
    });
    let (pw_tx, mut pw_rx) = watch::channel(false);
    let (upload_tx, upload_rx) = watch::channel::<Option<core_client::HostPreviewUpload>>(None);
    let (ann_stop_tx, ann_stop_rx) = watch::channel(false);
    let ann_ep = relay.endpoint.clone();
    let ann_task = tokio::spawn(async move {
        core_client::run_host_directory_announcer_with_preview(
            ann_ep,
            st_rx,
            pw_tx,
            upload_rx,
            ann_stop_rx,
        )
        .await;
    });

    // Wait for host announcement
    loop {
        if let Ok(hosts) = discover_online_hosts(&relay.endpoint, Duration::from_secs(3)).await {
            if !hosts.is_empty() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    assert!(!*pw_rx.borrow(), "preview_watch must start false with 0 watchers");

    // Start directory watcher
    let (watch_stop_tx, watch_stop_rx) = watch::channel(false);
    let (hosts_tx, mut hosts_rx) = tokio::sync::mpsc::channel(8);
    let (prev_tx, mut prev_rx) = tokio::sync::mpsc::channel(8);
    let watch_ep = relay.endpoint.clone();
    let watch_task = tokio::spawn(async move {
        core_client::run_directory_watcher(
            watch_ep,
            watch_stop_rx,
            move |h| {
                let _ = hosts_tx.try_send(h);
            },
            move |p| {
                let _ = prev_tx.try_send(p);
            },
        )
        .await;
    });

    let initial_hosts = tokio::time::timeout(Duration::from_secs(3), hosts_rx.recv())
        .await
        .expect("hosts timeout")
        .expect("hosts closed");
    assert_eq!(initial_hosts.len(), 1);
    assert_eq!(initial_hosts[0].room_id, "room-watch-1");

    // Host must see preview_watch flip true
    tokio::time::timeout(Duration::from_secs(3), async {
        while !*pw_rx.borrow() {
            pw_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("host preview_watch did not turn true");

    // Host pushes encrypted preview frame
    let sample_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x11, 0x22, 0x33, 0xFF, 0xD9];
    upload_tx
        .send(Some(core_client::HostPreviewUpload {
            screen_state: core_client::HostScreenState::Locked,
            locked: true,
            width: 640,
            height: 360,
            captured_at_ms: 999_001,
            jpeg_bytes: Some(sample_jpeg.clone()),
        }))
        .unwrap();

    let got_prev = tokio::time::timeout(Duration::from_secs(3), prev_rx.recv())
        .await
        .expect("preview timeout")
        .expect("preview closed");
    assert_eq!(got_prev.room_id, "room-watch-1");
    assert_eq!(got_prev.screen_state, core_client::HostScreenState::Locked);
    assert!(got_prev.locked);
    assert_eq!(got_prev.jpeg_bytes, sample_jpeg);

    // Stopping watcher flips host preview_watch back to false
    let _ = watch_stop_tx.send(true);
    let _ = watch_task.await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while *pw_rx.borrow() {
            pw_rx.changed().await.unwrap();
        }
    })
    .await
    .expect("host preview_watch did not turn false");

    let _ = ann_stop_tx.send(true);
    let _ = ann_task.await;
    let _ = relay.shutdown_tx.send(true);
}

#[tokio::test]
async fn fetch_and_set_relay_geo_policy_over_directory() {
    let relay = start_test_relay("geo-client-token-0123456789abcdef").await;

    let mut bad_ep = relay.endpoint.clone();
    bad_ep.relay_token = "invalid-tok".to_string();
    let err = fetch_relay_geo_policy(&bad_ep, Duration::from_secs(3))
        .await
        .expect_err("wrong token must fail");
    assert!(matches!(err, ClientError::RelayAuthRejected(_)));

    let initial = fetch_relay_geo_policy(&relay.endpoint, Duration::from_secs(3))
        .await
        .expect("fetch_relay_geo_policy");
    assert_eq!(initial.configured, GeoPolicyMode::Auto);
    assert_eq!(initial.effective, GeoPolicyMode::AllowAll);
    assert_eq!(initial.vps_region, VpsRegion::Local);
    assert!(initial.cn_v4_ranges > 3_000);
    assert!(initial.cn_v6_ranges > 1_000);

    let updated = set_relay_geo_policy(
        &relay.endpoint,
        GeoPolicyMode::BlockCn,
        Duration::from_secs(3),
    )
    .await
    .expect("set_relay_geo_policy");
    assert_eq!(updated.configured, GeoPolicyMode::BlockCn);
    assert_eq!(updated.effective, GeoPolicyMode::BlockCn);

    let fetched_after = fetch_relay_geo_policy(&relay.endpoint, Duration::from_secs(3))
        .await
        .expect("fetch_relay_geo_policy after toggle");
    assert_eq!(fetched_after.configured, GeoPolicyMode::BlockCn);
    assert_eq!(fetched_after.effective, GeoPolicyMode::BlockCn);

    let _ = relay.shutdown_tx.send(true);
}

#[tokio::test]
async fn dropped_preview_and_quality_senders_do_not_starve_directory_loops() {
    let relay = start_test_relay("tok-dropped-senders-0123456789abcdef").await;
    let host_id = IdentityKeypair::generate();
    let (st_tx, st_rx) = watch::channel(HostAnnounceStatus {
        room_id: "room-drop-1".to_string(),
        host_name: "Initial-PC".to_string(),
        host_id_pub: host_id.public_bytes(),
        width: 1920,
        height: 1080,
        fps: 60,
        in_session: false,
        active_client_name: None,
        locked: false,
        screen_state: core_client::HostScreenState::Active,
        platform: core_proto::HostPlatform::Windows,
    });
    let (pw_tx, _pw_rx) = watch::channel(false);
    let (upload_tx, upload_rx) = watch::channel::<Option<core_client::HostPreviewUpload>>(None);
    let (ann_stop_tx, ann_stop_rx) = watch::channel(false);
    let ann_ep = relay.endpoint.clone();
    let ann_task = tokio::spawn(async move {
        core_client::run_host_directory_announcer_with_preview(
            ann_ep,
            st_rx,
            pw_tx,
            upload_rx,
            ann_stop_rx,
        )
        .await;
    });

    // Wait for initial announce before dropping preview sender.
    loop {
        if let Ok(hosts) = discover_online_hosts(&relay.endpoint, Duration::from_secs(3)).await {
            if hosts.iter().any(|h| h.room_id == "room-drop-1") {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    // Start directory watcher and immediately drop both preview_tx and quality_tx!
    let (quality_tx, quality_rx) = watch::channel(core_client::PreviewQualityPreset::Hd);
    let (watch_stop_tx, watch_stop_rx) = watch::channel(false);
    let (hosts_tx, mut hosts_rx) = tokio::sync::mpsc::channel(16);
    let watch_ep = relay.endpoint.clone();
    let watch_task = tokio::spawn(async move {
        core_client::run_directory_watcher_with_quality(
            watch_ep,
            quality_rx,
            watch_stop_rx,
            move |h| {
                let _ = hosts_tx.try_send(h);
            },
            |_| {},
        )
        .await;
    });

    let first = tokio::time::timeout(Duration::from_secs(3), hosts_rx.recv())
        .await
        .expect("initial hosts timeout")
        .expect("initial hosts closed");
    assert_eq!(first[0].host_name, "Initial-PC");

    drop(upload_tx);
    drop(quality_tx);
    tokio::time::sleep(Duration::from_millis(60)).await;

    // If either loop spun on Err(RecvError) inside biased select!, status/recv_text would starve.
    st_tx.send_modify(|s| {
        s.host_name = "Updated-After-Drop".to_string();
        s.locked = true;
    });

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let list = hosts_rx.recv().await.expect("hosts stream closed");
            if list
                .iter()
                .any(|h| h.room_id == "room-drop-1" && h.host_name == "Updated-After-Drop" && h.locked)
            {
                break;
            }
        }
    })
    .await
    .expect("directory update starved after dropping preview_rx/quality_rx senders");

    let _ = watch_stop_tx.send(true);
    let _ = ann_stop_tx.send(true);
    tokio::time::timeout(Duration::from_secs(3), watch_task)
        .await
        .expect("watcher did not exit")
        .expect("watcher panicked");
    tokio::time::timeout(Duration::from_secs(3), ann_task)
        .await
        .expect("announcer did not exit")
        .expect("announcer panicked");
    let _ = relay.shutdown_tx.send(true);
}
