use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use core_client::{
    pair_from_bundle_uri, ClientSession, CredentialStore, InMemoryCredentialStore, SessionConfig,
    SessionEvent, SessionState,
};
use core_proto::{
    AuthRejectCode, ClipboardSync, DisplayConfig, IdrReason, KeyEvent, MediaAck, MouseButton,
    MouseButtonEvent, MouseMoveAbs, MouseMoveRel, MouseWheel, QualityConfig, RelayEndpointConfig,
    TouchEvent, TouchPhase, TouchPoint, VideoCodec,
};
use core_transport::{DefaultTransportConnector, NetworkRouteCache, TransportMode};
use host_windows::config::{CaptureMode, EncoderPreference, HostConfig, InputMode};
use host_windows::HostRuntime;
use relay_server::cert::{
    build_quinn_server_config, build_rustls_server_config, generate_self_signed_cert,
};
use relay_server::hub::RelayHub;
use relay_server::quic::run_quic_listener;
use relay_server::wss::run_wss_listener;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{json, Value};
use sim_net::config::{HopConfig, LegConfig, SimNetConfig};
use sim_net::{start_sim_net, RunningSimNet};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

struct RunningTestRelay {
    wss_addr: SocketAddr,
    quic_addr: SocketAddr,
    token: String,
    tls_sha256: [u8; 32],
    shutdown_tx: watch::Sender<bool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl RunningTestRelay {
    async fn start() -> Self {
        let cert = generate_self_signed_cert(&[]).expect("cert");
        let certs = vec![CertificateDer::from(cert.cert_der.clone())];
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_der.clone()));
        let tls_cfg = build_rustls_server_config(certs.clone(), key.clone_key(), vec![])
            .expect("rustls server cfg");
        let quic_cfg =
            build_quinn_server_config(certs, key).expect("quinn server cfg");

        let token = "test-relay-token-0123456789abcdef".to_string();
        let hub = RelayHub::new(token.clone());

        let wss_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let wss_addr = wss_listener.local_addr().unwrap();
        let quic_ep =
            quinn::Endpoint::server(quic_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        let quic_addr = quic_ep.local_addr().unwrap();

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let t1 = tokio::spawn({
            let hub = Arc::clone(&hub);
            let rx = shutdown_rx.clone();
            async move {
                let _ = run_wss_listener(
                    wss_listener,
                    tls_cfg,
                    hub,
                    "/v1/connect".into(),
                    rx,
                )
                .await;
            }
        });
        let t2 = tokio::spawn({
            let hub = Arc::clone(&hub);
            let rx = shutdown_rx;
            async move {
                let _ = run_quic_listener(quic_ep, hub, rx).await;
            }
        });

        Self {
            wss_addr,
            quic_addr,
            token,
            tls_sha256: cert.tls_sha256,
            shutdown_tx,
            tasks: vec![t1, t2],
        }
    }

    fn endpoint_config(&self) -> RelayEndpointConfig {
        RelayEndpointConfig {
            wss_url: format!("wss://{}/v1/connect", self.wss_addr),
            quic_addr: Some(self.quic_addr.to_string()),
            relay_token: self.token.clone(),
            tls_sha256: Some(self.tls_sha256),
            allow_insecure_local: false,
            noise_pub: None,
        }
    }

    async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        for t in self.tasks {
            t.abort();
            let _ = t.await;
        }
    }
}

async fn http_req_raw(
    addr: SocketAddr,
    method: &str,
    path: &str,
    host_header: Option<&str>,
    extra_headers: &[(&str, &str)],
    content_type: Option<&str>,
    body: Option<&[u8]>,
) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\n");
    if let Some(h) = host_header {
        req.push_str(&format!("Host: {h}\r\n"));
    }
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(ct) = content_type {
        req.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    if let Some(b) = body {
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    if let Some(b) = body {
        stream.write_all(b).await.unwrap();
    }
    stream.flush().await.unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let hdr_end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let mut hdrs = [httparse::EMPTY_HEADER; 32];
    let mut resp = httparse::Response::new(&mut hdrs);
    resp.parse(&raw[..hdr_end]).unwrap();
    let code = resp.code.unwrap();
    let ct = resp
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("content-type"))
        .map(|h| String::from_utf8_lossy(h.value).to_string())
        .unwrap_or_default();
    (code, ct, raw[hdr_end..].to_vec())
}

async fn http_req(
    addr: SocketAddr,
    token: Option<&str>,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> (u16, String, Vec<u8>) {
    let host_str = addr.to_string();
    let mut hdrs = Vec::new();
    if let Some(tok) = token {
        hdrs.push(("X-Relay-Token", tok));
    }
    let ct = if body.is_some() || method.eq_ignore_ascii_case("POST") {
        Some("application/json")
    } else {
        None
    };
    http_req_raw(addr, method, path, Some(&host_str), &hdrs, ct, body).await
}

async fn http_json(
    addr: SocketAddr,
    token: &str,
    method: &str,
    path: &str,
    val: Option<&Value>,
) -> (u16, Value) {
    let bytes = val.map(|v| serde_json::to_vec(v).unwrap());
    let (code, _, body) = http_req(addr, Some(token), method, path, bytes.as_deref()).await;
    let parsed = serde_json::from_slice(&body).unwrap_or(json!(null));
    (code, parsed)
}

#[tokio::test]
async fn ipc_routes_webui_400_404_and_duplicate_bind_guard() {
    let tmp = TempDir::new().unwrap();
    let cfg = HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: None,
        data_dir: tmp.path().to_path_buf(),
        mock_capture: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        width: 640,
        height: 360,
        fps: 30,
        ..HostConfig::default()
    };
    let host = HostRuntime::start(cfg).await.unwrap();
    let ipc = host.ipc_addr();

    // Duplicate port bind must fail cleanly while existing host stays alive
    let tmp2 = TempDir::new().unwrap();
    let dup_cfg = HostConfig {
        ipc_listen: ipc,
        data_dir: tmp2.path().to_path_buf(),
        mock_capture: true,
        ..HostConfig::default()
    };
    assert!(HostRuntime::start(dup_cfg).await.is_err());

    // GET / WebUI
    let (code, ct, html) = http_req(ipc, None, "GET", "/", None).await;
    assert_eq!(code, 200);
    assert!(ct.contains("text/html"));
    assert!(String::from_utf8_lossy(&html).contains("Windows Host Daemon"));

    // GET /health
    let (code, health) = http_json(ipc, host.ipc_token(), "GET", "/health", None).await;
    assert_eq!(code, 200);
    assert_eq!(health["ok"], json!(true));

    // GET /host/state exact schema
    let (code, st) = http_json(ipc, host.ipc_token(), "GET", "/host/state", None).await;
    assert_eq!(code, 200);
    assert_eq!(st["room_id"], json!(host.room_id()));
    assert_eq!(st["ui_shell_alive"], json!(true));
    assert_eq!(st["active_sessions"], json!(0));
    assert_eq!(st["flow_state"], json!("Green"));
    assert_eq!(st["display_config"]["target_width"], json!(640));
    assert_eq!(st["quality_config"]["prefer_codec"], json!(0));

    // Empty/unknown revoke -> 200 OK { revoked: false }
    let (code, rev) = http_json(ipc, host.ipc_token(),
        "POST",
        "/host/devices/revoke",
        Some(&json!({"device_id": ""})),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(rev["revoked"], json!(false));

    // Malformed JSON -> 400
    let (code, _, _) = http_req(ipc, Some(host.ipc_token()), "POST", "/host/display", Some(b"{bad_json")).await;
    assert_eq!(code, 400);

    // Unknown route -> 404
    let (code, _) = http_json(ipc, host.ipc_token(), "GET", "/host/does_not_exist", None).await;
    assert_eq!(code, 404);

    host.shutdown().await;
}

#[tokio::test]
async fn live_end_to_end_pairing_h264_input_privacy_ui_kill_and_revocation() {
    let relay = RunningTestRelay::start().await;
    let ep = relay.endpoint_config();
    let tmp = TempDir::new().unwrap();

    let host_cfg = HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: Some(ep.to_uri().unwrap()),
        data_dir: tmp.path().to_path_buf(),
        mock_capture: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        transport_mode: TransportMode::ForceWss,
        lan_probe: false,
        width: 640,
        height: 360,
        fps: 30,
        ..HostConfig::default()
    };
    let host = HostRuntime::start(host_cfg).await.unwrap();
    let ipc = host.ipc_addr();

    // 1. Create one-time pairing via HTTP IPC
    let (code, pair_resp) = http_json(ipc, host.ipc_token(),
        "POST",
        "/host/pairing/create",
        Some(&json!({ "ttl_s": 300.0 })),
    )
    .await;
    assert_eq!(code, 200);
    let pair_uri = pair_resp["pair_uri"].as_str().unwrap().to_string();
    assert!(pair_uri.starts_with("rp-pair://v1/"));

    // 2. Pair Client via core_client::pair_from_bundle_uri
    let cred_store = Arc::new(InMemoryCredentialStore::new());
    let client_id = cred_store.load_or_create_identity().unwrap();
    let client_device_id = client_id.device_id();
    let connector = Arc::new(DefaultTransportConnector::new(Arc::new(
        NetworkRouteCache::default(),
    )));
    let client_sess_cfg = SessionConfig {
        transport_mode: TransportMode::ForceWss,
        enable_lan_probe: false,
        ..SessionConfig::default()
    };

    let cred = pair_from_bundle_uri(
        &pair_uri,
        &client_id,
        "IntegrationAndroid",
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        cred_store.as_ref(),
        &client_sess_cfg,
    )
    .await
    .unwrap();
    assert_eq!(cred.room_id, host.room_id());

    // Verify paired device appears in /host/devices
    let (_, devs_resp) = http_json(ipc, host.ipc_token(), "GET", "/host/devices", None).await;
    let devs = devs_resp["devices"].as_array().unwrap();
    assert_eq!(devs.len(), 1);
    assert_eq!(devs[0]["device_id"], json!(client_device_id));
    assert_eq!(devs[0]["revoked"], json!(false));

    // 3. Connect ClientSession -> verify VideoConfig (SPS+PPS) + IDR (00 00 00 01 65) + P-frame
    let (client_handle, mut client_events, client_task) = ClientSession::connect(
        cred.clone(),
        client_id.clone(),
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        client_sess_cfg.clone(),
    )
    .unwrap();

    let mut got_vcfg = false;
    let mut got_idr = false;
    let mut got_pframe = false;

    tokio::time::timeout(Duration::from_secs(10), async {
        while !(got_vcfg && got_idr && got_pframe) {
            if let Some(ev) = client_events.recv().await {
                match ev {
                    SessionEvent::VideoConfig(vcfg) => {
                        assert_eq!(vcfg.codec, VideoCodec::H264);
                        assert!(vcfg.extradata.windows(5).any(|w| w == [0, 0, 0, 1, 0x67]));
                        assert!(vcfg.extradata.windows(5).any(|w| w == [0, 0, 0, 1, 0x68]));
                        got_vcfg = true;
                    }
                    SessionEvent::VideoFrame { seq_id, frame, .. } => {
                        if frame.is_idr {
                            assert!(frame.data.starts_with(&[0, 0, 0, 1, 0x65]));
                            got_idr = true;
                        } else if got_idr {
                            assert!(frame.data.starts_with(&[0, 0, 0, 1]));
                            got_pframe = true;
                        }
                        let _ = client_handle
                            .send_media_ack(MediaAck {
                                last_decoded_seq: seq_id,
                                decode_ms: 2,
                                recv_queue_depth: 0,
                            })
                            .await;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("timed out waiting for VideoConfig + IDR + P-frame");

    // 4. Control inputs, CursorState feedback, Unicode, Clipboard anti-loop, Display + Privacy
    client_handle
        .send_mouse_move_rel(MouseMoveRel { dx: 12, dy: -8 })
        .await
        .unwrap();
    client_handle
        .send_mouse_move_abs(MouseMoveAbs { x: 16384, y: 32768 })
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
        .send_mouse_wheel(MouseWheel { dx: 0, dy: 120 })
        .await
        .unwrap();
    client_handle
        .send_touch_event(TouchEvent {
            points: vec![TouchPoint {
                id: 0,
                phase: TouchPhase::Down,
                x: 5000,
                y: 6000,
            }],
        })
        .await
        .unwrap();
    client_handle
        .send_key_event(KeyEvent {
            scancode: 0xE048,
            vk: 0x26,
            pressed: true,
            modifiers: 0,
        })
        .await
        .unwrap();
    client_handle
        .send_unicode_text("你好，远程桌面".into())
        .await
        .unwrap();
    client_handle
        .send_clipboard(ClipboardSync {
            seq_hash: 0x1122,
            text: "sync-clip".into(),
        })
        .await
        .unwrap();
    // Duplicate clipboard seq_hash must be suppressed
    client_handle
        .send_clipboard(ClipboardSync {
            seq_hash: 0x1122,
            text: "sync-clip".into(),
        })
        .await
        .unwrap();
    client_handle
        .send_display_config(DisplayConfig {
            target_width: 640,
            target_height: 360,
            fps: 30,
            privacy_screen: true,
            virtual_display: true,
        })
        .await
        .unwrap();
    client_handle
        .send_quality_config(QualityConfig {
            max_bitrate_kbps: 10_000,
            min_bitrate_kbps: 1_500,
            prefer_codec: VideoCodec::H264,
        })
        .await
        .unwrap();
    client_handle
        .request_idr(IdrReason::Recovery)
        .await
        .unwrap();

    // Wait for CursorState feedback and forced IDR
    let mut got_abs_cursor = false;
    let mut got_recovery_idr = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while !(got_abs_cursor && got_recovery_idr) {
            if let Some(ev) = client_events.recv().await {
                match ev {
                    SessionEvent::CursorState(cs) if cs.x == 16384 && cs.y == 32768 => {
                        got_abs_cursor = true;
                    }
                    SessionEvent::VideoFrame { frame, .. } if frame.is_idr => {
                        got_recovery_idr = true;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("timed out waiting for CursorState + recovery IDR");

    // 5. Kill UI shell mid-stream -> ui_shell_alive=false while active stream continues!
    let (code, kill_resp) = http_json(ipc, host.ipc_token(), "POST", "/host/ui/kill", Some(&json!({}))).await;
    assert_eq!(code, 200);
    assert_eq!(kill_resp["ui_shell_alive"], json!(false));

    // Verify telemetry & non-interrupted media after UI kill
    let (_, st) = http_json(ipc, host.ipc_token(), "GET", "/host/state", None).await;
    assert_eq!(st["ui_shell_alive"], json!(false));
    assert_eq!(st["active_sessions"], json!(1));
    assert!(st["forced_idr_count"].as_u64().unwrap() >= 1);
    assert_eq!(st["display_config"]["privacy_screen"], json!(true));
    assert_eq!(st["quality_config"]["max_bitrate_kbps"], json!(10_000));
    assert_eq!(st["clipboard_text"], json!("sync-clip"));
    let inputs = st["received_inputs"].as_array().unwrap();
    assert!(inputs.iter().any(|r| r["type"] == "unicode_text" && r["text"] == "你好，远程桌面"));
    let clip_count = inputs.iter().filter(|r| r["type"] == "clipboard_sync").count();
    assert_eq!(clip_count, 1, "duplicate seq_hash must be suppressed");

    // Confirm media continues flowing after /host/ui/kill
    let mut post_kill_frame = false;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !post_kill_frame {
            if let Some(SessionEvent::VideoFrame { .. }) = client_events.recv().await {
                post_kill_frame = true;
            }
        }
    })
    .await
    .expect("stream stopped after ui/kill");

    // 6. Disconnect while privacy_screen=true -> Host auto-restores privacy_screen=false
    client_handle.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(3), client_task).await;

    let mut restored = false;
    for _ in 0..40 {
        let (_, s) = http_json(ipc, host.ipc_token(), "GET", "/host/state", None).await;
        if s["active_sessions"] == 0 && s["display_config"]["privacy_screen"] == false {
            restored = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(restored, "disconnect must auto-restore privacy_screen=false");

    // 7. Reconnect -> succeeds, then Revoke mid-session -> immediate kick & future reject
    let (client2, mut ev2, task2) = ClientSession::connect(
        cred.clone(),
        client_id.clone(),
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        client_sess_cfg.clone(),
    )
    .unwrap();

    tokio::time::timeout(Duration::from_secs(8), async {
        while let Some(ev) = ev2.recv().await {
            if matches!(ev, SessionEvent::StateChanged(SessionState::Connected { .. })) {
                break;
            }
        }
    })
    .await
    .expect("reconnect timed out");

    let (code, rev_ok) = http_json(ipc, host.ipc_token(),
        "POST",
        "/host/devices/revoke",
        Some(&json!({ "device_id": client_device_id })),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(rev_ok["revoked"], json!(true));

    let mut kicked_revoked = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = ev2.recv().await {
            if let SessionEvent::AuthRejected {
                code: AuthRejectCode::DeviceRevoked,
                ..
            } = ev
            {
                kicked_revoked = true;
                break;
            }
        }
    })
    .await
    .expect("active client should receive DeviceRevoked");
    assert!(kicked_revoked);
    client2.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), task2).await;

    // Future handshake with revoked device must be rejected immediately
    let (client3, mut ev3, task3) = ClientSession::connect(
        cred,
        client_id,
        connector,
        client_sess_cfg,
    )
    .unwrap();
    let mut rejected_reconnect = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = ev3.recv().await {
            if let SessionEvent::AuthRejected {
                code: AuthRejectCode::DeviceRevoked,
                ..
            } = ev
            {
                rejected_reconnect = true;
                break;
            }
        }
    })
    .await
    .expect("revoked device reconnect should receive DeviceRevoked");
    assert!(rejected_reconnect);
    client3.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), task3).await;

    host.shutdown().await;
    relay.shutdown().await;
}

#[tokio::test]
async fn live_sim_net_weak_network_streaming_and_flow_control() {
    let relay = RunningTestRelay::start().await;
    let mut legs = BTreeMap::new();
    legs.insert(
        "leg_a".to_string(),
        LegConfig {
            tcp_listen: "127.0.0.1:0".parse().unwrap(),
            udp_listen: "127.0.0.1:0".parse().unwrap(),
            tcp_upstream: relay.wss_addr,
            udp_upstream: relay.quic_addr,
            hops: vec![HopConfig {
                name: "jp-a".into(),
                rtt_ms: 35.0,
                jitter_ms: 8.0,
                ..HopConfig::default()
            }],
        },
    );
    legs.insert(
        "leg_b".to_string(),
        LegConfig {
            tcp_listen: "127.0.0.1:0".parse().unwrap(),
            udp_listen: "127.0.0.1:0".parse().unwrap(),
            tcp_upstream: relay.wss_addr,
            udp_upstream: relay.quic_addr,
            hops: vec![HopConfig {
                name: "jp-b".into(),
                rtt_ms: 35.0,
                jitter_ms: 8.0,
                ..HopConfig::default()
            }],
        },
    );
    let sim: RunningSimNet = start_sim_net(SimNetConfig {
        ctrl_listen: "127.0.0.1:0".parse().unwrap(),
        legs,
    })
    .await
    .unwrap();

    let leg_a = sim.leg_addrs.get("leg_a").unwrap().clone();
    let leg_b = sim.leg_addrs.get("leg_b").unwrap().clone();

    let host_ep = RelayEndpointConfig {
        wss_url: format!("wss://{}/v1/connect", leg_a.tcp_listen),
        quic_addr: Some(leg_a.udp_listen.to_string()),
        relay_token: relay.token.clone(),
        tls_sha256: Some(relay.tls_sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let client_ep = RelayEndpointConfig {
        wss_url: format!("wss://{}/v1/connect", leg_b.tcp_listen),
        quic_addr: Some(leg_b.udp_listen.to_string()),
        relay_token: relay.token.clone(),
        tls_sha256: Some(relay.tls_sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };

    let tmp = TempDir::new().unwrap();
    let host = HostRuntime::start(HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: Some(host_ep.to_uri().unwrap()),
        data_dir: tmp.path().to_path_buf(),
        mock_capture: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        transport_mode: TransportMode::Auto,
        lan_probe: false,
        width: 320,
        height: 180,
        fps: 30,
        ..HostConfig::default()
    })
    .await
    .unwrap();

    let (_, pair_resp) = http_json(
        host.ipc_addr(),
        host.ipc_token(),
        "POST",
        "/host/pairing/create",
        Some(&json!({})),
    )
    .await;
    let mut bundle = core_proto::PairingBundle::from_uri(pair_resp["pair_uri"].as_str().unwrap()).unwrap();
    bundle.relay_config = client_ep;
    let client_pair_uri = bundle.to_uri().unwrap();

    let cred_store = Arc::new(InMemoryCredentialStore::new());
    let client_id = cred_store.load_or_create_identity().unwrap();
    let connector = Arc::new(DefaultTransportConnector::new(Arc::new(
        NetworkRouteCache::default(),
    )));
    let client_cfg = SessionConfig {
        transport_mode: TransportMode::Auto,
        enable_lan_probe: false,
        ..SessionConfig::default()
    };

    let cred = pair_from_bundle_uri(
        &client_pair_uri,
        &client_id,
        "SimNetClient",
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        cred_store.as_ref(),
        &client_cfg,
    )
    .await
    .unwrap();

    let (client_handle, mut ev, client_task) = ClientSession::connect(
        cred,
        client_id,
        connector,
        client_cfg,
    )
    .unwrap();

    let mut video_frames = 0u32;
    tokio::time::timeout(Duration::from_secs(10), async {
        while video_frames < 5 {
            if let Some(SessionEvent::VideoFrame { seq_id, .. }) = ev.recv().await {
                video_frames += 1;
                let _ = client_handle
                    .send_media_ack(MediaAck {
                        last_decoded_seq: seq_id,
                        decode_ms: 4,
                        recv_queue_depth: 0,
                    })
                    .await;
            }
        }
    })
    .await
    .expect("expected >=5 video frames over sim-net JP hairpin");

    // Dynamically switch sim-net to cellular_weak (2Mbps + 3% loss) and verify continued delivery
    sim.state.apply_preset("cellular_weak").unwrap();
    let mut weak_frames = 0u32;
    tokio::time::timeout(Duration::from_secs(10), async {
        while weak_frames < 3 {
            if let Some(SessionEvent::VideoFrame { seq_id, .. }) = ev.recv().await {
                weak_frames += 1;
                let _ = client_handle
                    .send_media_ack(MediaAck {
                        last_decoded_seq: seq_id,
                        decode_ms: 8,
                        recv_queue_depth: 1,
                    })
                    .await;
            }
        }
    })
    .await
    .expect("expected continued video frames under sim-net cellular_weak");

    client_handle.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), client_task).await;

    host.shutdown().await;
    let _ = sim.shutdown_tx.send(true);
    sim.join_handle.abort();
    let _ = sim.join_handle.await;
    relay.shutdown().await;
}

#[tokio::test]
async fn pairing_ttl_s_enforces_short_expiration() {
    let relay = RunningTestRelay::start().await;
    let ep = relay.endpoint_config();
    let tmp = TempDir::new().unwrap();

    let host = HostRuntime::start(HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: Some(ep.to_uri().unwrap()),
        data_dir: tmp.path().to_path_buf(),
        mock_capture: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        transport_mode: TransportMode::ForceWss,
        lan_probe: false,
        width: 320,
        height: 180,
        fps: 30,
        ..HostConfig::default()
    })
    .await
    .unwrap();
    let ipc = host.ipc_addr();

    // Short TTL (50ms) must reject pairing after 150ms
    let (code, short_resp) = http_json(ipc, host.ipc_token(),
        "POST",
        "/host/pairing/create",
        Some(&json!({ "ttl_s": 0.05 })),
    )
    .await;
    assert_eq!(code, 200);
    let short_uri = short_resp["pair_uri"].as_str().unwrap().to_string();

    tokio::time::sleep(Duration::from_millis(150)).await;

    let cred_store = Arc::new(InMemoryCredentialStore::new());
    let client_id = cred_store.load_or_create_identity().unwrap();
    let connector = Arc::new(DefaultTransportConnector::new(Arc::new(
        NetworkRouteCache::default(),
    )));
    let client_cfg = SessionConfig {
        transport_mode: TransportMode::ForceWss,
        enable_lan_probe: false,
        ..SessionConfig::default()
    };

    let expired_res = pair_from_bundle_uri(
        &short_uri,
        &client_id,
        "ExpiredClient",
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        cred_store.as_ref(),
        &client_cfg,
    )
    .await;
    assert!(
        expired_res.is_err(),
        "pairing with ttl_s=0.05 must expire after 150ms"
    );

    // Default / 300s TTL must succeed
    let (code, ok_resp) = http_json(ipc, host.ipc_token(),
        "POST",
        "/host/pairing/create",
        Some(&json!({ "ttl_s": 300.0 })),
    )
    .await;
    assert_eq!(code, 200);
    let ok_uri = ok_resp["pair_uri"].as_str().unwrap().to_string();
    let ok_res = pair_from_bundle_uri(
        &ok_uri,
        &client_id,
        "ValidClient",
        connector,
        cred_store.as_ref(),
        &client_cfg,
    )
    .await;
    assert!(ok_res.is_ok(), "pairing with ttl_s=300 must succeed");

    host.shutdown().await;
    relay.shutdown().await;
}

#[tokio::test]
async fn display_config_resolution_and_fps_switch_emits_updated_video_config() {
    let relay = RunningTestRelay::start().await;
    let ep = relay.endpoint_config();
    let tmp = TempDir::new().unwrap();

    let host = HostRuntime::start(HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: Some(ep.to_uri().unwrap()),
        data_dir: tmp.path().to_path_buf(),
        mock_capture: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        transport_mode: TransportMode::ForceWss,
        lan_probe: false,
        width: 640,
        height: 360,
        fps: 30,
        ..HostConfig::default()
    })
    .await
    .unwrap();

    let (_, pair_resp) = http_json(
        host.ipc_addr(),
        host.ipc_token(),
        "POST",
        "/host/pairing/create",
        Some(&json!({})),
    )
    .await;
    let pair_uri = pair_resp["pair_uri"].as_str().unwrap().to_string();

    let cred_store = Arc::new(InMemoryCredentialStore::new());
    let client_id = cred_store.load_or_create_identity().unwrap();
    let connector = Arc::new(DefaultTransportConnector::new(Arc::new(
        NetworkRouteCache::default(),
    )));
    let client_cfg = SessionConfig {
        transport_mode: TransportMode::ForceWss,
        enable_lan_probe: false,
        ..SessionConfig::default()
    };
    let cred = pair_from_bundle_uri(
        &pair_uri,
        &client_id,
        "DisplaySwitchClient",
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        cred_store.as_ref(),
        &client_cfg,
    )
    .await
    .unwrap();

    let (client_handle, mut ev, client_task) =
        ClientSession::connect(cred, client_id, connector, client_cfg).unwrap();

    // 1. Wait for initial 640x360@30 VideoConfig + IDR
    let mut got_init = false;
    tokio::time::timeout(Duration::from_secs(8), async {
        while !got_init {
            if let Some(e) = ev.recv().await {
                match e {
                    SessionEvent::VideoConfig(v) if v.width == 640 && v.height == 360 && v.fps == 30 => {
                        got_init = true;
                    }
                    SessionEvent::VideoFrame { seq_id, .. } => {
                        let _ = client_handle
                            .send_media_ack(MediaAck {
                                last_decoded_seq: seq_id,
                                decode_ms: 2,
                                recv_queue_depth: 0,
                            })
                            .await;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("timed out waiting for initial 640x360@30 VideoConfig");

    // 2. Switch resolution 640x360 -> 320x180@30
    client_handle
        .send_display_config(DisplayConfig {
            target_width: 320,
            target_height: 180,
            fps: 30,
            privacy_screen: false,
            virtual_display: false,
        })
        .await
        .unwrap();

    let mut got_320_cfg = false;
    let mut got_320_idr = false;
    tokio::time::timeout(Duration::from_secs(8), async {
        while !(got_320_cfg && got_320_idr) {
            if let Some(e) = ev.recv().await {
                match e {
                    SessionEvent::VideoConfig(v) if v.width == 320 && v.height == 180 && v.fps == 30 => {
                        assert!(v.extradata.windows(5).any(|w| w == [0, 0, 0, 1, 0x67]));
                        assert!(v.extradata.windows(5).any(|w| w == [0, 0, 0, 1, 0x68]));
                        got_320_cfg = true;
                    }
                    SessionEvent::VideoFrame { seq_id, frame, .. } => {
                        if got_320_cfg && frame.is_idr {
                            got_320_idr = true;
                        }
                        let _ = client_handle
                            .send_media_ack(MediaAck {
                                last_decoded_seq: seq_id,
                                decode_ms: 2,
                                recv_queue_depth: 0,
                            })
                            .await;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("timed out waiting for 320x180@30 VideoConfig + IDR");

    // 3. FPS-only switch 320x180@30 -> 320x180@60
    client_handle
        .send_display_config(DisplayConfig {
            target_width: 320,
            target_height: 180,
            fps: 60,
            privacy_screen: false,
            virtual_display: false,
        })
        .await
        .unwrap();

    let mut got_60_cfg = false;
    let mut got_60_idr = false;
    tokio::time::timeout(Duration::from_secs(8), async {
        while !(got_60_cfg && got_60_idr) {
            if let Some(e) = ev.recv().await {
                match e {
                    SessionEvent::VideoConfig(v) if v.width == 320 && v.height == 180 && v.fps == 60 => {
                        assert!(!v.extradata.is_empty());
                        got_60_cfg = true;
                    }
                    SessionEvent::VideoFrame { seq_id, frame, .. } => {
                        if got_60_cfg && frame.is_idr {
                            got_60_idr = true;
                        }
                        let _ = client_handle
                            .send_media_ack(MediaAck {
                                last_decoded_seq: seq_id,
                                decode_ms: 2,
                                recv_queue_depth: 0,
                            })
                            .await;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("timed out waiting for FPS-only 320x180@60 VideoConfig + IDR");

    // 4. Follow-native (`0x0` "跟随被控端") must restore native 640x360@60 cleanly (never stay trapped at 320x180)!
    client_handle
        .send_display_config(DisplayConfig {
            target_width: 0,
            target_height: 0,
            fps: 60,
            privacy_screen: false,
            virtual_display: false,
        })
        .await
        .unwrap();

    let mut got_native_cfg = false;
    let mut got_native_idr = false;
    tokio::time::timeout(Duration::from_secs(8), async {
        while !(got_native_cfg && got_native_idr) {
            if let Some(e) = ev.recv().await {
                match e {
                    SessionEvent::VideoConfig(v) if v.width == 640 && v.height == 360 && v.fps == 60 => {
                        assert!(!v.extradata.is_empty());
                        got_native_cfg = true;
                    }
                    SessionEvent::VideoFrame { seq_id, frame, .. } => {
                        if got_native_cfg && frame.is_idr {
                            got_native_idr = true;
                        }
                        let _ = client_handle
                            .send_media_ack(MediaAck {
                                last_decoded_seq: seq_id,
                                decode_ms: 2,
                                recv_queue_depth: 0,
                            })
                            .await;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("timed out waiting for 0x0 follow-native 640x360@60 VideoConfig + IDR");

    client_handle.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), client_task).await;
    host.shutdown().await;
    relay.shutdown().await;
}

#[tokio::test]
async fn session_replaced_and_rapid_reconnect_emit_video_config_and_idr_first() {
    let relay = RunningTestRelay::start().await;
    let ep = relay.endpoint_config();
    let tmp = TempDir::new().unwrap();

    let host = HostRuntime::start(HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: Some(ep.to_uri().unwrap()),
        data_dir: tmp.path().to_path_buf(),
        mock_capture: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        transport_mode: TransportMode::ForceWss,
        lan_probe: false,
        width: 320,
        height: 180,
        fps: 30,
        ..HostConfig::default()
    })
    .await
    .unwrap();
    let ipc = host.ipc_addr();

    let connector = Arc::new(DefaultTransportConnector::new(Arc::new(
        NetworkRouteCache::default(),
    )));
    let client_cfg = SessionConfig {
        transport_mode: TransportMode::ForceWss,
        enable_lan_probe: false,
        ..SessionConfig::default()
    };

    // Pair Client A
    let (_, p1) = http_json(ipc, host.ipc_token(), "POST", "/host/pairing/create", Some(&json!({}))).await;
    let store_a = Arc::new(InMemoryCredentialStore::new());
    let id_a = store_a.load_or_create_identity().unwrap();
    let cred_a = pair_from_bundle_uri(
        p1["pair_uri"].as_str().unwrap(),
        &id_a,
        "ClientA",
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        store_a.as_ref(),
        &client_cfg,
    )
    .await
    .unwrap();

    // Pair Client B
    let (_, p2) = http_json(ipc, host.ipc_token(), "POST", "/host/pairing/create", Some(&json!({}))).await;
    let store_b = Arc::new(InMemoryCredentialStore::new());
    let id_b = store_b.load_or_create_identity().unwrap();
    let cred_b = pair_from_bundle_uri(
        p2["pair_uri"].as_str().unwrap(),
        &id_b,
        "ClientB",
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        store_b.as_ref(),
        &client_cfg,
    )
    .await
    .unwrap();

    // Connect Client A and stream several P-frames
    let (h_a, mut ev_a, task_a) = ClientSession::connect(
        cred_a,
        id_a,
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        client_cfg.clone(),
    )
    .unwrap();

    let mut pframes_a = 0u32;
    tokio::time::timeout(Duration::from_secs(8), async {
        while pframes_a < 4 {
            if let Some(SessionEvent::VideoFrame { seq_id, frame, .. }) = ev_a.recv().await {
                if !frame.is_idr {
                    pframes_a += 1;
                }
                let _ = h_a
                    .send_media_ack(MediaAck {
                        last_decoded_seq: seq_id,
                        decode_ms: 2,
                        recv_queue_depth: 0,
                    })
                    .await;
            }
        }
    })
    .await
    .expect("Client A should receive initial P-frames");

    // Connect Client B while Client A is actively streaming -> triggers SessionReplaced
    let (h_b, mut ev_b, task_b) = ClientSession::connect(
        cred_b.clone(),
        id_b.clone(),
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        client_cfg.clone(),
    )
    .unwrap();

    // Verify Client B's VERY FIRST media events are VideoConfig followed by IDR (zero stale P-frames)
    let mut b_vcfg_first = false;
    let mut b_idr_first = false;
    tokio::time::timeout(Duration::from_secs(8), async {
        while !b_idr_first {
            if let Some(ev) = ev_b.recv().await {
                match ev {
                    SessionEvent::VideoConfig(_) => {
                        b_vcfg_first = true;
                    }
                    SessionEvent::VideoFrame { frame, .. } => {
                        assert!(
                            b_vcfg_first,
                            "replaced client must receive VideoConfig before any VideoFrame"
                        );
                        assert!(
                            frame.is_idr,
                            "replaced client's first VideoFrame must be IDR (no stale P-frames)"
                        );
                        b_idr_first = true;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("Client B must receive VideoConfig + IDR first after SessionReplaced");

    let _ = h_a.disconnect().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), task_a).await;

    // Rapid disconnect + reconnect Client B -> verify VideoConfig + IDR first again
    h_b.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), task_b).await;

    let (h_b2, mut ev_b2, task_b2) =
        ClientSession::connect(cred_b, id_b, connector, client_cfg).unwrap();
    let mut b2_vcfg_first = false;
    let mut b2_idr_first = false;
    tokio::time::timeout(Duration::from_secs(8), async {
        while !b2_idr_first {
            if let Some(ev) = ev_b2.recv().await {
                match ev {
                    SessionEvent::VideoConfig(_) => {
                        b2_vcfg_first = true;
                    }
                    SessionEvent::VideoFrame { frame, .. } => {
                        assert!(
                            b2_vcfg_first,
                            "reconnected client must receive VideoConfig before any VideoFrame"
                        );
                        assert!(
                            frame.is_idr,
                            "reconnected client's first VideoFrame must be IDR"
                        );
                        b2_idr_first = true;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("rapid reconnect must receive VideoConfig + IDR first");

    h_b2.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), task_b2).await;
    host.shutdown().await;
    relay.shutdown().await;
}

#[tokio::test]
async fn flow_red_recovers_to_yellow_and_idr_on_drain_timeout_without_media_acks() {
    let relay = RunningTestRelay::start().await;
    let ep = relay.endpoint_config();
    let tmp = TempDir::new().unwrap();

    let host = HostRuntime::start(HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: Some(ep.to_uri().unwrap()),
        data_dir: tmp.path().to_path_buf(),
        mock_capture: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        transport_mode: TransportMode::ForceWss,
        lan_probe: false,
        width: 320,
        height: 180,
        fps: 30,
        ..HostConfig::default()
    })
    .await
    .unwrap();
    let ipc = host.ipc_addr();

    let (_, pair_resp) = http_json(ipc, host.ipc_token(), "POST", "/host/pairing/create", Some(&json!({}))).await;
    let cred_store = Arc::new(InMemoryCredentialStore::new());
    let client_id = cred_store.load_or_create_identity().unwrap();
    let connector = Arc::new(DefaultTransportConnector::new(Arc::new(
        NetworkRouteCache::default(),
    )));
    let client_cfg = SessionConfig {
        transport_mode: TransportMode::ForceWss,
        enable_lan_probe: false,
        ..SessionConfig::default()
    };
    let cred = pair_from_bundle_uri(
        pair_resp["pair_uri"].as_str().unwrap(),
        &client_id,
        "NoAckClient",
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        cred_store.as_ref(),
        &client_cfg,
    )
    .await
    .unwrap();

    let (client_handle, mut ev, client_task) =
        ClientSession::connect(cred, client_id, connector, client_cfg).unwrap();

    // Withhold ALL MediaAcks until Host's >2s unacked-probe FPS brake enters Red
    let mut entered_red = false;
    let mut initial_frames = 0u32;
    let mut latest_seq = 0u32;
    let mut red_idr_count = 0u64;
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            while let Ok(e) = ev.try_recv() {
                if let SessionEvent::VideoFrame { seq_id, .. } = e {
                    initial_frames += 1;
                    latest_seq = latest_seq.max(seq_id);
                }
            }
            let (_, st) = http_json(ipc, host.ipc_token(), "GET", "/host/state", None).await;
            if st["flow_state"] == "Red" && initial_frames >= 8 {
                entered_red = true;
                red_idr_count = st["forced_idr_count"].as_u64().unwrap();
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("Host should enter Red when MediaAcks are withheld");
    assert!(entered_red);

    // Drain any already-buffered frames on client while keeping MediaAcks withheld.
    while let Ok(e) = ev.try_recv() {
        if let SessionEvent::VideoFrame { seq_id, .. } = e {
            latest_seq = latest_seq.max(seq_id);
        }
    }

    // Over reliable streams, withholding MediaAcks must NOT trigger spurious congestion-forced
    // IDRs (which amplify queue bloat); Host applies progressive FPS braking and stays alive.
    let mut extra_frames_while_red = 0u32;
    let hold_deadline = tokio::time::Instant::now() + Duration::from_millis(1200);
    while tokio::time::Instant::now() < hold_deadline {
        while let Ok(e) = ev.try_recv() {
            if let SessionEvent::VideoFrame { seq_id, .. } = e {
                latest_seq = latest_seq.max(seq_id);
                extra_frames_while_red += 1;
            }
        }
        let (_, st) = http_json(ipc, host.ipc_token(), "GET", "/host/state", None).await;
        assert_eq!(
            st["forced_idr_count"].as_u64().unwrap(),
            red_idr_count,
            "Host must not force spurious congestion IDRs on reliable stream while MediaAcks are withheld"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        extra_frames_while_red >= 1,
        "Host must keep pacing frames alive (no permanent pause deadlock) during Red brake"
    );

    // Once fresh MediaAcks resume for current frames, Host must recover out of Red cleanly
    // without incrementing forced_idr_count.
    let mut recovered = false;
    let recovery_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < recovery_deadline {
        while let Ok(e) = ev.try_recv() {
            if let SessionEvent::VideoFrame { seq_id, .. } = e {
                latest_seq = latest_seq.max(seq_id);
            }
        }
        if latest_seq > 0 {
            let _ = client_handle
                .send_media_ack(MediaAck {
                    last_decoded_seq: latest_seq,
                    decode_ms: 2,
                    recv_queue_depth: 0,
                })
                .await;
        }
        let (_, st) = http_json(ipc, host.ipc_token(), "GET", "/host/state", None).await;
        assert_eq!(
            st["forced_idr_count"].as_u64().unwrap(),
            red_idr_count,
            "Recovering from Red via clean MediaAck must not emit an unnecessary forced IDR"
        );
        if st["flow_state"] == "Green" || st["flow_state"] == "Yellow" {
            recovered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    assert!(
        recovered,
        "Host must recover out of Red back to Green/Yellow once fresh MediaAcks resume"
    );

    client_handle.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), client_task).await;
    host.shutdown().await;
    relay.shutdown().await;
}

async fn assert_video_config_then_idr_and_stream(
    handle: &core_client::SessionHandle,
    ev: &mut tokio::sync::mpsc::Receiver<SessionEvent>,
    min_frames: u32,
    label: &str,
) {
    let mut got_vcfg = false;
    let mut got_first_frame = false;
    let mut frames = 0u32;

    tokio::time::timeout(Duration::from_secs(10), async {
        while frames < min_frames {
            let Some(e) = ev.recv().await else {
                panic!("{label}: client event channel closed before receiving {min_frames} frames");
            };
            match e {
                SessionEvent::VideoConfig(vcfg) => {
                    assert_eq!(vcfg.codec, VideoCodec::H264, "{label}: unexpected codec");
                    assert!(
                        vcfg.extradata.windows(5).any(|w| w == [0, 0, 0, 1, 0x67]),
                        "{label}: VideoConfig missing SPS (0x67)"
                    );
                    assert!(
                        vcfg.extradata.windows(5).any(|w| w == [0, 0, 0, 1, 0x68]),
                        "{label}: VideoConfig missing PPS (0x68)"
                    );
                    got_vcfg = true;
                }
                SessionEvent::VideoFrame { seq_id, frame, .. } => {
                    assert!(
                        got_vcfg,
                        "{label}: received VideoFrame(seq={seq_id}, is_idr={}) BEFORE VideoConfig!",
                        frame.is_idr
                    );
                    if !got_first_frame {
                        assert!(
                            frame.is_idr,
                            "{label}: first VideoFrame(seq={seq_id}) had is_idr=false!"
                        );
                        got_first_frame = true;
                    }
                    frames += 1;
                    let _ = handle
                        .send_media_ack(MediaAck {
                            last_decoded_seq: seq_id,
                            decode_ms: 2,
                            recv_queue_depth: 0,
                        })
                        .await;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{label}: timed out waiting for VideoConfig -> IDR -> {min_frames} frames"));
}

#[tokio::test]
async fn high_fps_session_replaced_and_rapid_reconnect_stress_ordering() {
    let relay = RunningTestRelay::start().await;
    let ep = relay.endpoint_config();
    let tmp = TempDir::new().unwrap();

    let host = HostRuntime::start(HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: Some(ep.to_uri().unwrap()),
        data_dir: tmp.path().to_path_buf(),
        mock_capture: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        transport_mode: TransportMode::ForceWss,
        lan_probe: false,
        width: 320,
        height: 180,
        fps: 120,
        ..HostConfig::default()
    })
    .await
    .unwrap();
    let ipc = host.ipc_addr();

    let connector = Arc::new(DefaultTransportConnector::new(Arc::new(
        NetworkRouteCache::default(),
    )));
    let client_cfg = SessionConfig {
        transport_mode: TransportMode::ForceWss,
        enable_lan_probe: false,
        ..SessionConfig::default()
    };

    // Pair Client A and Client B
    let (_, p1) = http_json(ipc, host.ipc_token(), "POST", "/host/pairing/create", Some(&json!({}))).await;
    let store_a = Arc::new(InMemoryCredentialStore::new());
    let id_a = store_a.load_or_create_identity().unwrap();
    let cred_a = pair_from_bundle_uri(
        p1["pair_uri"].as_str().unwrap(),
        &id_a,
        "StressClientA",
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        store_a.as_ref(),
        &client_cfg,
    )
    .await
    .unwrap();

    let (_, p2) = http_json(ipc, host.ipc_token(), "POST", "/host/pairing/create", Some(&json!({}))).await;
    let store_b = Arc::new(InMemoryCredentialStore::new());
    let id_b = store_b.load_or_create_identity().unwrap();
    let cred_b = pair_from_bundle_uri(
        p2["pair_uri"].as_str().unwrap(),
        &id_b,
        "StressClientB",
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        store_b.as_ref(),
        &client_cfg,
    )
    .await
    .unwrap();

    // Part A: 22 rounds of 120Hz SessionReplaced (Client A <-> Client B)
    let (mut cur_h, mut init_ev, mut cur_task) = ClientSession::connect(
        cred_a.clone(),
        id_a.clone(),
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        client_cfg.clone(),
    )
    .unwrap();
    assert_video_config_then_idr_and_stream(&cur_h, &mut init_ev, 3, "SessionReplaced-init-A").await;
    drop(init_ev);

    for round in 1..=22u32 {
        let (cred, id) = if round % 2 == 1 {
            (cred_b.clone(), id_b.clone())
        } else {
            (cred_a.clone(), id_a.clone())
        };
        let (next_h, mut next_ev, next_task) = ClientSession::connect(
            cred,
            id,
            Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
            client_cfg.clone(),
        )
        .unwrap();
        let label = format!("120Hz-SessionReplaced-round-{round}");
        assert_video_config_then_idr_and_stream(&next_h, &mut next_ev, 3, &label).await;

        let _ = cur_h.disconnect().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), cur_task).await;
        cur_h = next_h;
        cur_task = next_task;
    }

    let _ = cur_h.disconnect().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), cur_task).await;

    // Part B: 22 rounds of 120Hz rapid disconnect + reconnect
    for round in 1..=22u32 {
        let (h, mut ev, task) = ClientSession::connect(
            cred_b.clone(),
            id_b.clone(),
            Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
            client_cfg.clone(),
        )
        .unwrap();
        let label = format!("120Hz-RapidReconnect-round-{round}");
        assert_video_config_then_idr_and_stream(&h, &mut ev, 2, &label).await;
        h.disconnect().await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    host.shutdown().await;
    relay.shutdown().await;
}

#[tokio::test]
async fn sim_net_50ms_rtt_session_replaced_emits_video_config_and_idr_first() {
    let relay = RunningTestRelay::start().await;
    let mut legs = BTreeMap::new();
    legs.insert(
        "leg_host".to_string(),
        LegConfig {
            tcp_listen: "127.0.0.1:0".parse().unwrap(),
            udp_listen: "127.0.0.1:0".parse().unwrap(),
            tcp_upstream: relay.wss_addr,
            udp_upstream: relay.quic_addr,
            hops: vec![HopConfig {
                name: "host-hop".into(),
                rtt_ms: 25.0,
                jitter_ms: 2.0,
                ..HopConfig::default()
            }],
        },
    );
    legs.insert(
        "leg_client".to_string(),
        LegConfig {
            tcp_listen: "127.0.0.1:0".parse().unwrap(),
            udp_listen: "127.0.0.1:0".parse().unwrap(),
            tcp_upstream: relay.wss_addr,
            udp_upstream: relay.quic_addr,
            hops: vec![HopConfig {
                name: "client-hop".into(),
                rtt_ms: 25.0,
                jitter_ms: 2.0,
                ..HopConfig::default()
            }],
        },
    );
    let sim: RunningSimNet = start_sim_net(SimNetConfig {
        ctrl_listen: "127.0.0.1:0".parse().unwrap(),
        legs,
    })
    .await
    .unwrap();

    let leg_host = sim.leg_addrs.get("leg_host").unwrap().clone();
    let leg_client = sim.leg_addrs.get("leg_client").unwrap().clone();
    let host_ep = RelayEndpointConfig {
        wss_url: format!("wss://{}/v1/connect", leg_host.tcp_listen),
        quic_addr: Some(leg_host.udp_listen.to_string()),
        relay_token: relay.token.clone(),
        tls_sha256: Some(relay.tls_sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let client_ep = RelayEndpointConfig {
        wss_url: format!("wss://{}/v1/connect", leg_client.tcp_listen),
        quic_addr: Some(leg_client.udp_listen.to_string()),
        relay_token: relay.token.clone(),
        tls_sha256: Some(relay.tls_sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };

    let tmp = TempDir::new().unwrap();
    let host = HostRuntime::start(HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: Some(host_ep.to_uri().unwrap()),
        data_dir: tmp.path().to_path_buf(),
        mock_capture: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        transport_mode: TransportMode::ForceWss,
        lan_probe: false,
        width: 320,
        height: 180,
        fps: 120,
        ..HostConfig::default()
    })
    .await
    .unwrap();
    let ipc = host.ipc_addr();

    let connector = Arc::new(DefaultTransportConnector::new(Arc::new(
        NetworkRouteCache::default(),
    )));
    let client_cfg = SessionConfig {
        transport_mode: TransportMode::ForceWss,
        enable_lan_probe: false,
        ..SessionConfig::default()
    };

    // Pair Client A and Client B over sim-net 50ms RTT
    let (_, p1) = http_json(ipc, host.ipc_token(), "POST", "/host/pairing/create", Some(&json!({}))).await;
    let mut b1 = core_proto::PairingBundle::from_uri(p1["pair_uri"].as_str().unwrap()).unwrap();
    b1.relay_config = client_ep.clone();
    let store_a = Arc::new(InMemoryCredentialStore::new());
    let id_a = store_a.load_or_create_identity().unwrap();
    let cred_a = pair_from_bundle_uri(
        &b1.to_uri().unwrap(),
        &id_a,
        "SimNetClientA",
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        store_a.as_ref(),
        &client_cfg,
    )
    .await
    .unwrap();

    let (_, p2) = http_json(ipc, host.ipc_token(), "POST", "/host/pairing/create", Some(&json!({}))).await;
    let mut b2 = core_proto::PairingBundle::from_uri(p2["pair_uri"].as_str().unwrap()).unwrap();
    b2.relay_config = client_ep;
    let store_b = Arc::new(InMemoryCredentialStore::new());
    let id_b = store_b.load_or_create_identity().unwrap();
    let cred_b = pair_from_bundle_uri(
        &b2.to_uri().unwrap(),
        &id_b,
        "SimNetClientB",
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        store_b.as_ref(),
        &client_cfg,
    )
    .await
    .unwrap();

    let (h_a, mut ev_a, task_a) = ClientSession::connect(
        cred_a,
        id_a,
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        client_cfg.clone(),
    )
    .unwrap();
    assert_video_config_then_idr_and_stream(&h_a, &mut ev_a, 4, "sim-net-50ms-ClientA").await;

    // Trigger SessionReplaced over 50ms-RTT sim-net while 120Hz media is actively streaming
    let (h_b, mut ev_b, task_b) = ClientSession::connect(
        cred_b.clone(),
        id_b.clone(),
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        client_cfg.clone(),
    )
    .unwrap();
    assert_video_config_then_idr_and_stream(
        &h_b,
        &mut ev_b,
        4,
        "sim-net-50ms-SessionReplaced-ClientB",
    )
    .await;

    let _ = h_a.disconnect().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), task_a).await;

    // Also verify rapid reconnect over 50ms-RTT sim-net
    h_b.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), task_b).await;

    let (h_b2, mut ev_b2, task_b2) =
        ClientSession::connect(cred_b, id_b, connector, client_cfg).unwrap();
    assert_video_config_then_idr_and_stream(
        &h_b2,
        &mut ev_b2,
        4,
        "sim-net-50ms-Reconnect-ClientB2",
    )
    .await;

    h_b2.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), task_b2).await;
    host.shutdown().await;
    let _ = sim.shutdown_tx.send(true);
    sim.join_handle.abort();
    let _ = sim.join_handle.await;
    relay.shutdown().await;
}

#[tokio::test]
async fn static_desktop_dxgi_timeout_delivers_video_config_and_idr_on_connect_request_and_reconnect()
{
    let relay = RunningTestRelay::start().await;
    let ep = relay.endpoint_config();
    let tmp = TempDir::new().unwrap();

    let host = HostRuntime::start(HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: Some(ep.to_uri().unwrap()),
        data_dir: tmp.path().to_path_buf(),
        mock_capture: true,
        static_capture: true,
        mock_timeout_after_first: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        transport_mode: TransportMode::ForceWss,
        lan_probe: false,
        width: 320,
        height: 180,
        fps: 30,
        ..HostConfig::default()
    })
    .await
    .unwrap();
    let ipc = host.ipc_addr();

    let (_, pair_resp) = http_json(ipc, host.ipc_token(), "POST", "/host/pairing/create", Some(&json!({}))).await;
    let store = Arc::new(InMemoryCredentialStore::new());
    let cid = store.load_or_create_identity().unwrap();
    let connector = Arc::new(DefaultTransportConnector::new(Arc::new(
        NetworkRouteCache::default(),
    )));
    let client_cfg = SessionConfig {
        transport_mode: TransportMode::ForceWss,
        enable_lan_probe: false,
        ..SessionConfig::default()
    };
    let cred = pair_from_bundle_uri(
        pair_resp["pair_uri"].as_str().unwrap(),
        &cid,
        "StaticTimeoutClient",
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        store.as_ref(),
        &client_cfg,
    )
    .await
    .unwrap();

    // 1. Initial connect when MockCapturer returns 1 frame then Ok(None) forever.
    let (h1, mut ev1, t1) = ClientSession::connect(
        cred.clone(),
        cid.clone(),
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        client_cfg.clone(),
    )
    .unwrap();

    async fn wait_vcfg_idr(rx: &mut tokio::sync::mpsc::Receiver<SessionEvent>, label: &'static str) {
        let mut saw_cfg = false;
        tokio::time::timeout(Duration::from_secs(8), async {
            while let Some(ev) = rx.recv().await {
                match ev {
                    SessionEvent::VideoConfig(vc) => {
                        assert!(!vc.extradata.is_empty(), "{label}: VideoConfig extradata empty");
                        saw_cfg = true;
                    }
                    SessionEvent::VideoFrame { frame, .. } if frame.is_idr && saw_cfg => {
                        return;
                    }
                    _ => {}
                }
            }
            panic!("{label}: event channel closed before VideoConfig + IDR");
        })
        .await
        .unwrap_or_else(|_| panic!("{label}: timed out waiting for VideoConfig + IDR"));
    }

    wait_vcfg_idr(&mut ev1, "initial-static-timeout").await;

    // Drain any queued initial frames, wait 120ms so MockCapturer is definitely in WAIT_TIMEOUT.
    tokio::time::sleep(Duration::from_millis(120)).await;
    while ev1.try_recv().is_ok() {}

    // 2. Explicit RequestIdr on a totally still desktop must re-encode last_frame into IDR.
    h1.request_idr(IdrReason::Recovery).await.unwrap();
    tokio::time::timeout(Duration::from_secs(6), async {
        while let Some(ev) = ev1.recv().await {
            if let SessionEvent::VideoFrame { frame, .. } = ev {
                if frame.is_idr {
                    return;
                }
            }
        }
        panic!("channel closed before forced IDR on static desktop");
    })
    .await
    .expect("forced IDR must arrive even while DXGI returns WAIT_TIMEOUT");

    h1.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), t1).await;

    // 3. Reconnect to the same still desktop (capturer still returning Ok(None)!) -> must immediately
    //    re-emit cached last_frame as fresh VideoConfig + IDR (zero black screen!).
    let (h2, mut ev2, t2) = ClientSession::connect(
        cred,
        cid,
        connector as Arc<dyn core_transport::TransportConnector>,
        client_cfg,
    )
    .unwrap();
    wait_vcfg_idr(&mut ev2, "reconnect-static-timeout").await;

    h2.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), t2).await;
    host.shutdown().await;
    relay.shutdown().await;
}

#[tokio::test]
async fn rapid_five_cycle_reconnect_and_lan_upgrade_emits_fresh_video_config_and_idr() {
    let relay = RunningTestRelay::start().await;
    let mut ep = relay.endpoint_config();
    // Force initial relay link onto WSS while keeping TransportMode::Auto so LAN probing is active.
    ep.quic_addr = None;
    let tmp = TempDir::new().unwrap();

    let host = HostRuntime::start(HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: Some(ep.to_uri().unwrap()),
        data_dir: tmp.path().to_path_buf(),
        mock_capture: true,
        static_capture: true,
        mock_timeout_after_first: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        transport_mode: TransportMode::Auto,
        lan_probe: true,
        lan_listen: Some("127.0.0.1:0".parse().unwrap()),
        lan_include_loopback: true,
        width: 320,
        height: 180,
        fps: 30,
        ..HostConfig::default()
    })
    .await
    .unwrap();
    let ipc = host.ipc_addr();

    let (_, pair_resp) = http_json(ipc, host.ipc_token(), "POST", "/host/pairing/create", Some(&json!({}))).await;
    let store = Arc::new(InMemoryCredentialStore::new());
    let cid = store.load_or_create_identity().unwrap();
    let connector = Arc::new(DefaultTransportConnector::new(Arc::new(
        NetworkRouteCache::default(),
    )));
    let client_cfg = SessionConfig {
        transport_mode: TransportMode::Auto,
        enable_lan_probe: true,
        ..SessionConfig::default()
    };
    let cred = pair_from_bundle_uri(
        pair_resp["pair_uri"].as_str().unwrap(),
        &cid,
        "RapidLanClient",
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        store.as_ref(),
        &client_cfg,
    )
    .await
    .unwrap();

    // 5 rapid reconnect cycles, with cycles 0 & 2 disconnecting early before receiving first frame.
    for cycle in 0..5usize {
        let (h, mut ev, task) = ClientSession::connect(
            cred.clone(),
            cid.clone(),
            Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
            client_cfg.clone(),
        )
        .unwrap();

        if cycle == 0 || cycle == 2 {
            tokio::time::sleep(Duration::from_millis(35)).await;
        } else {
            let mut got_cfg = false;
            tokio::time::timeout(Duration::from_secs(8), async {
                while let Some(e) = ev.recv().await {
                    match e {
                        SessionEvent::VideoConfig(vc) if !vc.extradata.is_empty() => {
                            got_cfg = true;
                        }
                        SessionEvent::VideoFrame { frame, .. } if frame.is_idr && got_cfg => {
                            return;
                        }
                        _ => {}
                    }
                }
                panic!("cycle {cycle}: event stream ended before VideoConfig+IDR");
            })
            .await
            .unwrap_or_else(|_| panic!("cycle {cycle}: timed out waiting for VideoConfig+IDR"));
        }

        h.disconnect().await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
    }

    // Final cycle: observe WSS -> WssLanDirect upgrade and confirm fresh VideoConfig + IDR arrives!
    let (hf, mut evf, taskf) = ClientSession::connect(
        cred,
        cid,
        connector as Arc<dyn core_transport::TransportConnector>,
        client_cfg,
    )
    .unwrap();
    let mut upgraded_to_lan = false;
    let mut post_upgrade_vcfg = false;
    let mut post_upgrade_idr = false;
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(e) = evf.recv().await {
            match e {
                SessionEvent::StateChanged(SessionState::Connected {
                    transport: core_transport::TransportKind::WssLanDirect,
                }) => {
                    upgraded_to_lan = true;
                    post_upgrade_vcfg = false;
                    post_upgrade_idr = false;
                }
                SessionEvent::VideoConfig(vc) if upgraded_to_lan && !vc.extradata.is_empty() => {
                    post_upgrade_vcfg = true;
                }
                SessionEvent::VideoFrame { frame, .. }
                    if upgraded_to_lan && post_upgrade_vcfg && frame.is_idr =>
                {
                    post_upgrade_idr = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for LAN direct upgrade + fresh VideoConfig + IDR");
    assert!(upgraded_to_lan && post_upgrade_vcfg && post_upgrade_idr);

    hf.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), taskf).await;
    host.shutdown().await;
    relay.shutdown().await;
}

#[tokio::test]
async fn multi_monitor_enumeration_hot_switch_and_ipc_roundtrip() {
    use core_proto::MonitorInfo;

    let relay = RunningTestRelay::start().await;
    let ep = relay.endpoint_config();
    let tmp = TempDir::new().unwrap();

    let mock_monitors = vec![
        MonitorInfo {
            index: 0,
            name: "显示器 1".into(),
            left: 0,
            top: 0,
            width: 320,
            height: 180,
            is_primary: true,
        },
        MonitorInfo {
            index: 1,
            name: "副屏 2".into(),
            left: -1920,
            top: 0,
            width: 480,
            height: 270,
            is_primary: false,
        },
    ];

    let host = HostRuntime::start(HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: Some(ep.to_uri().unwrap()),
        data_dir: tmp.path().to_path_buf(),
        mock_capture: true,
        static_capture: true,
        mock_timeout_after_first: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        transport_mode: TransportMode::ForceWss,
        lan_probe: false,
        width: 320,
        height: 180,
        fps: 30,
        mock_monitors,
        ..HostConfig::default()
    })
    .await
    .unwrap();
    let ipc = host.ipc_addr();

    // 1. /host/state exposes monitor list & active_monitor_index == 0.
    let (code, st0) = http_json(ipc, host.ipc_token(), "GET", "/host/state", None).await;
    assert_eq!(code, 200);
    assert_eq!(st0["active_monitor_index"], 0);
    assert_eq!(st0["monitors"].as_array().unwrap().len(), 2);
    assert_eq!(st0["monitors"][1]["left"], -1920);

    let (_, pair_resp) = http_json(ipc, host.ipc_token(), "POST", "/host/pairing/create", Some(&json!({}))).await;
    let store = Arc::new(InMemoryCredentialStore::new());
    let cid = store.load_or_create_identity().unwrap();
    let connector = Arc::new(DefaultTransportConnector::new(Arc::new(
        NetworkRouteCache::default(),
    )));
    let client_cfg = SessionConfig {
        transport_mode: TransportMode::ForceWss,
        enable_lan_probe: false,
        ..SessionConfig::default()
    };
    let cred = pair_from_bundle_uri(
        pair_resp["pair_uri"].as_str().unwrap(),
        &cid,
        "MultiMonClient",
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        store.as_ref(),
        &client_cfg,
    )
    .await
    .unwrap();

    let (client_handle, mut ev, client_task) = ClientSession::connect(
        cred,
        cid,
        connector as Arc<dyn core_transport::TransportConnector>,
        client_cfg,
    )
    .unwrap();

    // Expect initial MonitorList (active_index=0) + 320x180 VideoConfig + IDR.
    let mut got_mon0 = false;
    let mut got_cfg0 = false;
    let mut got_idr0 = false;
    tokio::time::timeout(Duration::from_secs(8), async {
        while !(got_mon0 && got_cfg0 && got_idr0) {
            if let Some(e) = ev.recv().await {
                match e {
                    SessionEvent::MonitorList(ml)
                        if ml.active_index == 0 && ml.monitors.len() == 2 =>
                    {
                        assert_eq!(ml.monitors[1].left, -1920);
                        got_mon0 = true;
                    }
                    SessionEvent::VideoConfig(vc) if vc.width == 320 && vc.height == 180 => {
                        got_cfg0 = true;
                    }
                    SessionEvent::VideoFrame { frame, .. } if got_cfg0 && frame.is_idr => {
                        got_idr0 = true;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("expected initial MonitorList + 320x180 VideoConfig + IDR");

    // 2. Live switch 0 -> 1 via E2EE SwitchMonitor (0x43).
    client_handle.switch_monitor(1).await.unwrap();
    let mut got_mon1 = false;
    let mut got_cfg1 = false;
    let mut got_idr1 = false;
    tokio::time::timeout(Duration::from_secs(8), async {
        while !(got_mon1 && got_cfg1 && got_idr1) {
            if let Some(e) = ev.recv().await {
                match e {
                    SessionEvent::MonitorList(ml) if ml.active_index == 1 => {
                        got_mon1 = true;
                    }
                    SessionEvent::VideoConfig(vc) if vc.width == 480 && vc.height == 270 => {
                        assert!(!vc.extradata.is_empty());
                        got_cfg1 = true;
                    }
                    SessionEvent::VideoFrame { frame, .. } if got_cfg1 && frame.is_idr => {
                        got_idr1 = true;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("expected Monitor 1 (480x270) MonitorList + VideoConfig + IDR after switch_monitor(1)");

    let (_, st1) = http_json(ipc, host.ipc_token(), "GET", "/host/state", None).await;
    assert_eq!(st1["active_monitor_index"], 1);

    // 3. Live switch 1 -> 0 via localhost IPC POST /host/display.
    let (dcode, _) = http_json(ipc, host.ipc_token(),
        "POST",
        "/host/display",
        Some(&json!({ "monitor_index": 0 })),
    )
    .await;
    assert_eq!(dcode, 200);

    let mut back_mon0 = false;
    let mut back_cfg0 = false;
    let mut back_idr0 = false;
    tokio::time::timeout(Duration::from_secs(8), async {
        while !(back_mon0 && back_cfg0 && back_idr0) {
            if let Some(e) = ev.recv().await {
                match e {
                    SessionEvent::MonitorList(ml) if ml.active_index == 0 => {
                        back_mon0 = true;
                    }
                    SessionEvent::VideoConfig(vc) if vc.width == 320 && vc.height == 180 => {
                        back_cfg0 = true;
                    }
                    SessionEvent::VideoFrame { frame, .. } if back_cfg0 && frame.is_idr => {
                        back_idr0 = true;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("expected Monitor 0 (320x180) update after POST /host/display");

    let (_, st2) = http_json(ipc, host.ipc_token(), "GET", "/host/state", None).await;
    assert_eq!(st2["active_monitor_index"], 0);

    client_handle.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), client_task).await;
    host.shutdown().await;
    relay.shutdown().await;
}

#[test]
fn adaptive_idr_cooldown_and_60fps_pre_encode_pacing_math() {
    use host_windows::flow::HostFlowBridge;
    use host_windows::{recovery_idr_cooldown_ms, static_idr_resend_cooldown_ms};
    use core_proto::FlowConfig;

    // 1. Adaptive IDR cooldown bounds: max(500ms, clamp(ewma_rtt_ms, 200..=1500)ms)
    assert_eq!(recovery_idr_cooldown_ms(0), 500);
    assert_eq!(recovery_idr_cooldown_ms(160), 500);
    assert_eq!(recovery_idr_cooldown_ms(520), 520);
    assert_eq!(recovery_idr_cooldown_ms(1500), 1500);
    assert_eq!(recovery_idr_cooldown_ms(3000), 1500);

    // 1b. PacketLoss-specific IDR cooldown bounds: max(250ms, clamp(ewma_rtt_ms, 200..=800)ms)
    use host_windows::packet_loss_idr_cooldown_ms;
    assert_eq!(packet_loss_idr_cooldown_ms(0), 250);
    assert_eq!(packet_loss_idr_cooldown_ms(160), 250);
    assert_eq!(packet_loss_idr_cooldown_ms(400), 400);
    assert_eq!(packet_loss_idr_cooldown_ms(1500), 800);

    // 2. Adaptive static-frame IDR resend cooldown: >= max(350ms, ewma_rtt_ms + 100ms)
    assert_eq!(static_idr_resend_cooldown_ms(0), 350);
    assert_eq!(static_idr_resend_cooldown_ms(160), 350);
    assert_eq!(static_idr_resend_cooldown_ms(500), 600);

    // 3. WAN defaults to smooth 30fps startup (33.33ms - 4ms jitter margin = 29.33ms -> 29ms),
    //    while LAN direct immediately allows 60fps capture-encode pacing with bounded jitter margin
    //    min(interval/6, 4ms) (16.67ms - 2.78ms = 13.89ms -> 13ms) so 6ms encode duration + ±3ms
    //    capture jitter must NOT halve 60->30fps.
    let mut bridge = HostFlowBridge::new(FlowConfig::default()).unwrap();
    assert_eq!(bridge.pre_encode_pacing(60, false).effective_min_interval_ms(60), 29);
    bridge.apply_transport_profile(true);
    let pacing = bridge.pre_encode_pacing(60, true);
    let min_iv = pacing.effective_min_interval_ms(60);
    assert_eq!(min_iv, 13);

    let mut last_encode_start_ms: Option<u64> = None;
    let mut encoded_count = 0u32;
    let mut sim_now_ms = 0u64;
    let jitter_pattern = [17u64, 14, 19, 15, 18, 16]; // ~16.5ms mean with ±3ms jitter
    for idx in 0..60 {
        let should_drop = last_encode_start_ms
            .is_some_and(|start| sim_now_ms.saturating_sub(start) < min_iv);
        if !should_drop {
            last_encode_start_ms = Some(sim_now_ms);
            encoded_count += 1;
        }
        sim_now_ms += jitter_pattern[idx % jitter_pattern.len()];
    }
    assert_eq!(
        encoded_count, 60,
        "60fps capture with 6ms encode + ±3ms jitter must not drop/halve frames"
    );
}

#[tokio::test]
async fn live_idr_storm_coalescing_for_recovery_vs_immediate_surface_recreated() {
    let relay = RunningTestRelay::start().await;
    let ep = relay.endpoint_config();
    let tmp = TempDir::new().unwrap();

    let host_cfg = HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: Some(ep.to_uri().unwrap()),
        data_dir: tmp.path().to_path_buf(),
        mock_capture: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        transport_mode: TransportMode::ForceWss,
        lan_probe: false,
        width: 320,
        height: 180,
        fps: 30,
        ..HostConfig::default()
    };
    let host = HostRuntime::start(host_cfg).await.unwrap();
    let ipc = host.ipc_addr();

    let (_, pair_resp) = http_json(ipc, host.ipc_token(), "POST", "/host/pairing/create", Some(&json!({}))).await;
    let pair_uri = pair_resp["pair_uri"].as_str().unwrap().to_string();

    let cred_store = Arc::new(InMemoryCredentialStore::new());
    let client_id = cred_store.load_or_create_identity().unwrap();
    let connector = Arc::new(DefaultTransportConnector::new(Arc::new(
        NetworkRouteCache::default(),
    )));
    let client_cfg = SessionConfig {
        transport_mode: TransportMode::ForceWss,
        enable_lan_probe: false,
        ..SessionConfig::default()
    };
    let cred = pair_from_bundle_uri(
        &pair_uri,
        &client_id,
        "IdrStormTestClient",
        Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
        cred_store.as_ref(),
        &client_cfg,
    )
    .await
    .unwrap();

    let (client_handle, mut ev, client_task) =
        ClientSession::connect(cred, client_id, connector, client_cfg).unwrap();

    // Wait for initial IDR + at least 1 P-frame so initial session state settles.
    let mut got_initial_idr = false;
    tokio::time::timeout(Duration::from_secs(8), async {
        while let Some(e) = ev.recv().await {
            if let SessionEvent::VideoFrame { frame, .. } = e {
                if frame.is_idr {
                    got_initial_idr = true;
                    break;
                }
            }
        }
    })
    .await
    .expect("expected initial IDR");
    assert!(got_initial_idr);

    let (_, st_before) = http_json(ipc, host.ipc_token(), "GET", "/host/state", None).await;
    let base_forced = st_before["forced_idr_count"].as_u64().unwrap();

    // Burst 5 rapid Recovery / DecodeError IDR requests inside 50ms -> must coalesce to 1!
    for _ in 0..3 {
        client_handle.request_idr(IdrReason::Recovery).await.unwrap();
    }
    for _ in 0..2 {
        client_handle
            .request_idr(IdrReason::DecodeError)
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
    let (_, st_after_burst) = http_json(ipc, host.ipc_token(), "GET", "/host/state", None).await;
    let delta_burst = st_after_burst["forced_idr_count"].as_u64().unwrap() - base_forced;
    assert_eq!(
        delta_burst, 1,
        "5 rapid Recovery/DecodeError requests inside cooldown must coalesce to 1, got {delta_burst}"
    );

    // SurfaceRecreated MUST bypass cooldown immediately!
    client_handle
        .request_idr(IdrReason::SurfaceRecreated)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (_, st_after_surface) = http_json(ipc, host.ipc_token(), "GET", "/host/state", None).await;
    let delta_surface = st_after_surface["forced_idr_count"].as_u64().unwrap() - base_forced;
    assert!(
        delta_surface >= 2,
        "SurfaceRecreated must bypass cooldown immediately, delta_surface={delta_surface}"
    );

    client_handle.disconnect().await.unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), client_task).await;
    host.shutdown().await;
    relay.shutdown().await;
}


#[tokio::test]
async fn sec03_ipc_auth_csrf_dns_rebinding_non_loopback_and_ttl_cap() {
    // 1. Non-loopback ipc_listen must be rejected at HostRuntime::start
    let tmp_bad = TempDir::new().unwrap();
    let bad_cfg = HostConfig {
        ipc_listen: "0.0.0.0:19855".parse().unwrap(),
        data_dir: tmp_bad.path().to_path_buf(),
        mock_capture: true,
        ..HostConfig::default()
    };
    assert!(
        HostRuntime::start(bad_cfg).await.is_err(),
        "non-loopback ipc_listen must be rejected"
    );

    let tmp = TempDir::new().unwrap();
    let host = HostRuntime::start(HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: None,
        data_dir: tmp.path().to_path_buf(),
        mock_capture: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        ..HostConfig::default()
    })
    .await
    .unwrap();
    let ipc = host.ipc_addr();
    let host_str = ipc.to_string();
    let tok = host.ipc_token().to_owned();

    // Token file must exist on disk and match runtime token
    assert_eq!(
        host_windows::config::read_ipc_token(tmp.path()).as_deref(),
        Some(tok.as_str())
    );

    // 2. Missing or wrong X-Relay-Token on /host/* -> 401
    let (code, _, _) = http_req(ipc, None, "GET", "/host/state", None).await;
    assert_eq!(code, 401);
    let (code, _, _) = http_req(ipc, Some("deadbeef"), "GET", "/host/state", None).await;
    assert_eq!(code, 401);

    // 3. DNS rebinding bad Host header -> 403
    let (code, _, _) = http_req_raw(
        ipc,
        "GET",
        "/host/state",
        Some("evil.example.com:19850"),
        &[("X-Relay-Token", tok.as_str())],
        None,
        None,
    )
    .await;
    assert_eq!(code, 403);

    // 4. Cross-site Origin / Sec-Fetch-Site -> 403
    let (code, _, _) = http_req_raw(
        ipc,
        "POST",
        "/host/shutdown",
        Some(&host_str),
        &[
            ("Origin", "https://attacker.example"),
            ("X-Relay-Token", tok.as_str()),
        ],
        Some("application/json"),
        Some(b"{}"),
    )
    .await;
    assert_eq!(code, 403);

    let (code, _, _) = http_req_raw(
        ipc,
        "GET",
        "/host/state",
        Some(&host_str),
        &[
            ("Sec-Fetch-Site", "cross-site"),
            ("X-Relay-Token", tok.as_str()),
        ],
        None,
        None,
    )
    .await;
    assert_eq!(code, 403);

    // 5. POST without application/json Content-Type -> 415
    let (code, _, _) = http_req_raw(
        ipc,
        "POST",
        "/host/config",
        Some(&host_str),
        &[("X-Relay-Token", tok.as_str())],
        Some("text/plain"),
        Some(b"{}"),
    )
    .await;
    assert_eq!(code, 415);

    // 6. /host/ui/register + /host/ui/kill never terminates an arbitrary PID (e.g. our own PID)
    let my_pid = std::process::id();
    let (code, _) = http_json(ipc, &tok, "POST", "/host/ui/register", Some(&json!({"pid": my_pid}))).await;
    assert_eq!(code, 200);
    let (code, kill_v) = http_json(ipc, &tok, "POST", "/host/ui/kill", Some(&json!({}))).await;
    assert_eq!(code, 200);
    assert_eq!(kill_v["ui_shell_alive"], json!(false));

    // 7. Clean shutdown removes matching ipc_token file
    host.shutdown().await;
    assert!(host_windows::config::read_ipc_token(tmp.path()).is_none());
}

#[tokio::test]
async fn win04_invalid_persisted_relay_cfg_does_not_brick_ipc_and_post_config_rejects_bad_uri() {
    let tmp = TempDir::new().unwrap();
    // Seed a broken local file path into host_settings.json (simulating old broken persistence)
    let mut settings = host_windows::config::HostSettings::load(tmp.path());
    settings.relay_cfg_uri = Some("C:\\nonexistent\\deleted_relay.toml".to_string());
    settings.save(tmp.path()).unwrap();

    // HostRuntime must still boot cleanly and expose IPC instead of bricking in a retry loop
    let host = HostRuntime::start(HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: settings.relay_cfg_uri.clone(),
        data_dir: tmp.path().to_path_buf(),
        mock_capture: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        ..HostConfig::default()
    })
    .await
    .unwrap();
    let ipc = host.ipc_addr();
    let tok = host.ipc_token().to_owned();

    let (code, st) = http_json(ipc, &tok, "GET", "/host/state", None).await;
    assert_eq!(code, 200);
    assert_eq!(st["relay_configured"], json!(false));
    assert!(st["relay_config_error"].as_str().is_some_and(|s| !s.is_empty()));

    // POST /host/config rejects unauthenticated/invalid relay URI with 400
    let (code, err_v) = http_json(
        ipc,
        &tok,
        "POST",
        "/host/config",
        Some(&json!({"relay_cfg_uri": "ws://public.example.com:9443/v1/connect"})),
    )
    .await;
    assert_eq!(code, 400);
    assert_eq!(err_v["ok"], json!(false));

    host.shutdown().await;
}

#[test]
fn audit_win_unit_regressions_inp01_inp07_inp08_win02_win06_win07_net07() {
    // WIN-02: split_http_response must never panic on 0..3 byte or headerless responses
    for sample in [b"".as_slice(), b"A", b"HTT", b"HTTP/1.1 200 OK\r\n"] {
        assert!(host_windows::ipc::split_http_response(sample).is_err());
    }
    let (code, body) = host_windows::ipc::split_http_response(b"HTTP/1.1 200 OK\r\n\r\n{\"ok\":true}").unwrap();
    assert_eq!(code, 200);
    assert_eq!(body, b"{\"ok\":true}");

    // INP-01: ControlDispatcher tracks held keys and releases them on reset_session_caches
    let disp = host_windows::control::ControlDispatcher::new(true);
    disp.dispatch_input(&core_client::InputEvent::KeyEvent(KeyEvent {
        scancode: 0x001D,
        vk: 0x11,
        pressed: true,
        modifiers: 0,
    }))
    .unwrap();
    disp.dispatch_input(&core_client::InputEvent::KeyEvent(KeyEvent {
        scancode: 0xE05B,
        vk: 0x5B,
        pressed: true,
        modifiers: 0,
    }))
    .unwrap();
    assert_eq!(disp.pressed_keys_count(), 2);
    disp.reset_session_caches();
    assert_eq!(disp.pressed_keys_count(), 0);

    // INP-07: all-zero alpha color cursor gets opaque pixels restored from 1bpp AND mask
    let mut rgba = vec![
        10, 20, 30, 0, // pixel 0: AND=0 -> opaque -> alpha becomes 255
        40, 50, 60, 0, // pixel 1: AND=1 -> transparent -> stays 0
    ];
    let and_mask = [0b0100_0000u8, 0, 0, 0]; // bit 7 = 0 (opaque), bit 6 = 1 (transparent)
    assert!(host_windows::control::cursor::apply_and_mask_1bpp_to_rgba(
        &mut rgba,
        &and_mask,
        2,
        1,
        false,
    ));
    assert_eq!(rgba[3], 255);
    assert_eq!(rgba[7], 0);

    // INP-08: Host clipboard A -> B -> A repeat cycle is never silently dropped
    let mut clip = host_windows::control::clipboard::ClipboardHandler::new(true);
    let sync_a = ClipboardSync {
        text: "alpha".into(),
        seq_hash: host_windows::control::clipboard::ClipboardHandler::compute_seq_hash("alpha"),
    };
    assert!(clip.apply_remote(&sync_a).unwrap());
    // Same text echoed locally is suppressed
    assert!(clip.on_local_clipboard_text("alpha").is_none());
    // Local copies "beta" -> emitted
    let sync_b = clip.on_local_clipboard_text("beta").expect("beta emitted");
    assert_eq!(sync_b.text, "beta");
    // Remote sends "alpha" again -> MUST be accepted (not blocked by stale hash!)
    assert!(clip.apply_remote(&sync_a).unwrap());
    // Local later copies "beta" again -> MUST be emitted!
    let sync_b2 = clip.on_local_clipboard_text("beta").expect("beta repeat emitted");
    assert_eq!(sync_b2.text, "beta");

    // WIN-06: stream resolution scaling happens in GPU encoder without physical desktop modeset
    assert!(!host_windows::display::win32::should_change_physical_mode(
        false, 0, 0, 2560, 1600
    ));
    assert!(!host_windows::display::win32::should_change_physical_mode(
        false, 2560, 1600, 2560, 1600
    ));
    assert!(!host_windows::display::win32::should_change_physical_mode(
        true, 1920, 1080, 2560, 1600
    ));
    assert!(!host_windows::display::win32::should_change_physical_mode(
        false, 1920, 1080, 2560, 1600
    ));

    // Aspect-ratio-preserving stream scaling on 16:10 (2560x1600) monitors -> 1728x1080 / 1152x720
    assert_eq!(
        host_windows::resolve_encode_dimensions(2560, 1600, 1920, 1080, 60, true, true, true),
        (1728, 1080, 60)
    );
    assert_eq!(
        host_windows::resolve_encode_dimensions(2560, 1600, 1280, 720, 60, true, true, true),
        (1152, 720, 60)
    );
    assert_eq!(
        host_windows::resolve_encode_dimensions(2560, 1600, 2560, 1600, 60, true, true, false),
        (2560, 1600, 60)
    );
    assert_eq!(
        host_windows::resolve_encode_dimensions(1920, 1080, 1920, 1080, 60, true, true, true),
        (1920, 1080, 60)
    );

    // WIN-07: decode_with_code_page decodes GBK (CP936) Chinese text accurately on Windows
    #[cfg(windows)]
    {
        // "拒绝访问" in GBK (CP936): BE DC BE F8 B7 C3 CE CA
        let gbk = [0xBEu8, 0xDC, 0xBE, 0xF8, 0xB7, 0xC3, 0xCE, 0xCA];
        let decoded = host_windows::autostart::decode_with_code_page(&gbk, 936).unwrap();
        assert_eq!(decoded, "拒绝访问");
    }

    // NET-07: LAN -> WAN transition resets baseline RTT so WAN doesn't collapse to 5 fps
    let mut flow = host_windows::flow::HostFlowBridge::new(core_proto::FlowConfig::default()).unwrap();
    flow.apply_transport_profile(true);
    flow.on_control_rtt_sample(5, 1_000);
    assert_eq!(flow.baseline_rtt_ms(), 5);
    flow.apply_transport_profile(false);
    flow.on_control_rtt_sample(300, 2_000);
    assert_eq!(flow.baseline_rtt_ms(), 300);
    assert_eq!(flow.excess_rtt_ms(), 0);
}

#[tokio::test]
async fn ipc_relay_geo_policy_routes_and_config_compat() {
    // 1. Unconfigured host returns HTTP 200 { ok: false, supported: false, error: ... }
    let tmp_uncfg = TempDir::new().unwrap();
    let host_uncfg = HostRuntime::start(HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: None,
        data_dir: tmp_uncfg.path().to_path_buf(),
        mock_capture: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        ..HostConfig::default()
    })
    .await
    .unwrap();
    let (code, body) = http_json(
        host_uncfg.ipc_addr(),
        host_uncfg.ipc_token(),
        "GET",
        "/host/relay/geo-policy",
        None,
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(body["ok"], json!(false));
    assert_eq!(body["supported"], json!(false));
    assert_eq!(body["error"], json!("尚未配置个人 VPS 中继"));

    // Invalid POST mode -> 400 Bad Request
    let (code, bad_body) = http_json(
        host_uncfg.ipc_addr(),
        host_uncfg.ipc_token(),
        "POST",
        "/host/relay/geo-policy",
        Some(&json!({"mode": "invalid_mode"})),
    )
    .await;
    assert_eq!(code, 400);
    assert_eq!(bad_body["ok"], json!(false));
    host_uncfg.shutdown().await;

    // 2. Configured host talking to a real RunningTestRelay
    let relay = RunningTestRelay::start().await;
    let relay_uri = relay.endpoint_config().to_uri().unwrap();
    let tmp = TempDir::new().unwrap();
    let host = HostRuntime::start(HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: Some(relay_uri),
        data_dir: tmp.path().to_path_buf(),
        mock_capture: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        ..HostConfig::default()
    })
    .await
    .unwrap();

    let (code, st) = http_json(
        host.ipc_addr(),
        host.ipc_token(),
        "GET",
        "/host/relay/geo-policy",
        None,
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(st["ok"], json!(true));
    assert_eq!(st["supported"], json!(true));
    assert_eq!(st["configured"], json!("auto"));
    assert_eq!(st["vps_region"], json!("local"));
    assert_eq!(st["effective"], json!("allow_all"));
    assert!(st["cn_v4_ranges"].as_u64().unwrap_or(0) > 0);
    assert!(st["cn_v6_ranges"].as_u64().unwrap_or(0) > 0);

    let (code, updated) = http_json(
        host.ipc_addr(),
        host.ipc_token(),
        "POST",
        "/host/relay/geo-policy",
        Some(&json!({"mode": "block_cn"})),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(updated["ok"], json!(true));
    assert_eq!(updated["supported"], json!(true));
    assert_eq!(updated["configured"], json!("block_cn"));
    assert_eq!(updated["effective"], json!("block_cn"));

    // Backwards-compatible /host/config accepts lan_probe + optional transport_mode
    let (code, cfg_resp) = http_json(
        host.ipc_addr(),
        host.ipc_token(),
        "POST",
        "/host/config",
        Some(&json!({"lan_probe": false, "transport_mode": "tcp_relay"})),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(cfg_resp["ok"], json!(true));
    assert_eq!(cfg_resp["restarting"], json!(false));

    let (code, state_json) =
        http_json(host.ipc_addr(), host.ipc_token(), "GET", "/host/state?lite=1", None).await;
    assert_eq!(code, 200);
    assert!(state_json["direct_path"].is_null());
    assert_eq!(state_json["direct_control_active"], json!(false));

    // Re-enabling lan_probe when listener was already bound stays live without restart
    let (code, cfg_live) = http_json(
        host.ipc_addr(),
        host.ipc_token(),
        "POST",
        "/host/config",
        Some(&json!({"lan_probe": true})),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(cfg_live["ok"], json!(true));
    assert_eq!(cfg_live["restarting"], json!(false));

    host.shutdown().await;

    // 3. Host booted relay-only (lan_probe = false -> lan_listener_bound = false) must restart
    // when enabling P2P so LanDirectListener binds properly.
    let tmp_relay_only = TempDir::new().unwrap();
    let host_relay_only = HostRuntime::start(HostConfig {
        ipc_listen: "127.0.0.1:0".parse().unwrap(),
        relay_cfg: Some(relay.endpoint_config().to_uri().unwrap()),
        data_dir: tmp_relay_only.path().to_path_buf(),
        mock_capture: true,
        capture_mode: CaptureMode::Mock,
        encoder_preference: EncoderPreference::Software,
        input_mode: InputMode::DryRun,
        lan_probe: false,
        ..HostConfig::default()
    })
    .await
    .unwrap();
    let (code, cfg_restart) = http_json(
        host_relay_only.ipc_addr(),
        host_relay_only.ipc_token(),
        "POST",
        "/host/config",
        Some(&json!({"lan_probe": true})),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(cfg_restart["ok"], json!(true));
    assert_eq!(cfg_restart["restarting"], json!(true));

    host_relay_only.shutdown().await;
    relay.shutdown().await;
}
