use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use quinn::crypto::rustls::QuicServerConfig;
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
use rustls::client::danger::ServerCertVerifier;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpSocket, UdpSocket};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;

use core_proto::{
    encode_quic_record, Channel, LanProbeAck, RelayEndpointConfig, RelayRegisterPacket,
    RelayReply, RelayStatus, Role, MAX_RELAY_REGISTER_LEN, MAX_WIRE_RECORD_LEN,
    RELAY_REGISTER_HEADER_LEN,
};
use core_transport::{
    build_rustls_client_config, enumerate_lan_candidates, is_local_ip, leaf_cert_sha256,
    normalize_and_validate_ws_url, AutoTransport, LanDirectListener, LanProber, LanTransport,
    NetworkRouteCache, PinnedOrLocalVerifier, QuicDirectMedia, QuicTransport, RouteCacheKey,
    Transport, TransportConnectConfig, TransportError, TransportKind, TransportMessage,
    TransportMode, WssTransport, RP_QUIC_ALPN,
};

struct TestCert {
    cert_der: CertificateDer<'static>,
    key_der: Vec<u8>,
    sha256: [u8; 32],
    key_pair: KeyPair,
}

impl TestCert {
    fn clone_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone()))
    }
}

fn generate_test_cert() -> TestCert {
    let sans = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "10.0.2.2".to_string(),
        "::1".to_string(),
    ];
    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let mut params = CertificateParams::new(sans).unwrap();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "rp-test-relay");
    params.distinguished_name = dn;
    let cert = params.self_signed(&key_pair).unwrap();
    let cert_der = CertificateDer::from(cert.der().to_vec());
    let sha256: [u8; 32] = Sha256::digest(cert_der.as_ref()).into();
    let key_der = key_pair.serialize_der();
    TestCert {
        cert_der,
        key_der,
        sha256,
        key_pair,
    }
}

fn build_server_tls(cert: &TestCert, alpn: Vec<Vec<u8>>) -> Arc<rustls::ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.cert_der.clone()], cert.clone_key())
        .unwrap();
    cfg.alpn_protocols = alpn;
    Arc::new(cfg)
}

fn build_quinn_server(
    cert: &TestCert,
    stream_recv_window: Option<u32>,
) -> (quinn::Endpoint, SocketAddr) {
    let tls_cfg = build_server_tls(cert, vec![RP_QUIC_ALPN.to_vec()]);
    let quic_crypto = QuicServerConfig::try_from(tls_cfg).unwrap();
    let mut server_cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
    if let Some(win) = stream_recv_window {
        let mut tcfg = quinn::TransportConfig::default();
        tcfg.stream_receive_window(win.into());
        tcfg.receive_window((win * 2).into());
        server_cfg.transport_config(Arc::new(tcfg));
    }
    let ep = quinn::Endpoint::server(
        server_cfg,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
    )
    .unwrap();
    let addr = ep.local_addr().unwrap();
    (ep, addr)
}

#[test]
fn tls_pinning_and_local_verifier() {
    let cert = generate_test_cert();
    assert_eq!(leaf_cert_sha256(cert.cert_der.as_ref()), cert.sha256);

    let now = UnixTime::now();
    let intermediates: [CertificateDer<'_>; 0] = [];
    let ocsp: &[u8] = &[];

    // 1. Pinned tls_sha256 succeeds on match and fails on mismatch.
    let pinned = PinnedOrLocalVerifier::new(Some(cert.sha256), false).unwrap();
    let remote_name = ServerName::try_from("relay.example.com").unwrap();
    assert!(pinned
        .verify_server_cert(&cert.cert_der, &intermediates, &remote_name, ocsp, now)
        .is_ok());

    let wrong_pin = PinnedOrLocalVerifier::new(Some([0xFF; 32]), false).unwrap();
    assert!(wrong_pin
        .verify_server_cert(&cert.cert_der, &intermediates, &remote_name, ocsp, now)
        .is_err());

    // 2. allow_insecure_local allows strictly 127.0.0.0/8, ::1, localhost, 10.0.2.2; rejects others.
    let local_verifier = PinnedOrLocalVerifier::new(None, true).unwrap();
    for ok_host in ["127.0.0.1", "127.0.1.5", "::1", "localhost", "10.0.2.2"] {
        let sn = ServerName::try_from(ok_host).unwrap();
        assert!(
            local_verifier
                .verify_server_cert(&cert.cert_der, &intermediates, &sn, ocsp, now)
                .is_ok(),
            "expected local host {ok_host} to be accepted"
        );
    }
    for bad_host in ["8.8.8.8", "10.0.2.3", "192.168.1.10", "relay.example.com"] {
        let sn = ServerName::try_from(bad_host).unwrap();
        assert!(
            local_verifier
                .verify_server_cert(&cert.cert_der, &intermediates, &sn, ocsp, now)
                .is_err(),
            "expected non-local host {bad_host} to be rejected"
        );
    }

    // 3. WebPKI verifier rejects self-signed cert when neither pin nor allow_insecure_local is set.
    let strict = PinnedOrLocalVerifier::new(None, false).unwrap();
    let localhost_sn = ServerName::try_from("localhost").unwrap();
    assert!(strict
        .verify_server_cert(&cert.cert_der, &intermediates, &localhost_sn, ocsp, now)
        .is_err());

    // 4. Even when tls_sha256 matches, a mismatched signing key / invalid TLS1.3 signature
    // is rejected during a real TLS handshake.
    let _ = &cert.key_pair;
    #[derive(Debug)]
    struct MismatchedKeyResolver(Arc<CertifiedKey>);
    impl ResolvesServerCert for MismatchedKeyResolver {
        fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            Some(Arc::clone(&self.0))
        }
    }
    let wrong_cert = generate_test_cert();
    let wrong_signing_key =
        rustls::crypto::ring::sign::any_supported_type(&wrong_cert.clone_key()).unwrap();
    let mismatch_ck = Arc::new(CertifiedKey::new(
        vec![cert.cert_der.clone()],
        wrong_signing_key,
    ));
    let mismatch_srv_cfg = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(MismatchedKeyResolver(mismatch_ck))),
    );
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acc = TlsAcceptor::from(mismatch_srv_cfg);
        let srv = tokio::spawn(async move {
            if let Ok((tcp, _)) = listener.accept().await {
                if let Ok(mut s) = acc.accept(tcp).await {
                    let _ = s.write_all(b"hi").await;
                }
            }
        });
        let client_tls =
            core_transport::build_rustls_client_config(Some(cert.sha256), false, None).unwrap();
        let connector = tokio_rustls::TlsConnector::from(client_tls);
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let sn = ServerName::try_from("127.0.0.1").unwrap();
        let res = connector.connect(sn, tcp).await;
        assert!(
            res.is_err(),
            "expected TLS handshake to fail on mismatched CertificateVerify signature"
        );
        srv.abort();
    });

    // 5. URL validation preserves explicit path, defaults empty/"/" to /v1/connect, and rejects ws:// non-local.
    let mut cfg_default = RelayEndpointConfig {
        wss_url: "wss://127.0.0.1:8443".into(),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let (u1, _) = normalize_and_validate_ws_url(&cfg_default).unwrap();
    assert_eq!(u1.path(), "/v1/connect");

    cfg_default.wss_url = "wss://127.0.0.1:8443/custom/ws".into();
    let (u2, _) = normalize_and_validate_ws_url(&cfg_default).unwrap();
    assert_eq!(u2.path(), "/custom/ws");

    let ws_non_local = RelayEndpointConfig {
        wss_url: "ws://relay.example.com:8080/v1/connect".into(),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };
    assert!(matches!(
        normalize_and_validate_ws_url(&ws_non_local),
        Err(TransportError::InsecureNonLocalRejected(_))
    ));

    // 6. IPv4-mapped IPv6 local/non-local classification + Challenger High #1 QUIC local-IP checks.
    assert!(is_local_ip("127.0.0.1".parse().unwrap()));
    assert!(is_local_ip("::1".parse().unwrap()));
    assert!(is_local_ip("10.0.2.2".parse().unwrap()));
    assert!(is_local_ip("::ffff:127.0.0.1".parse().unwrap()));
    assert!(is_local_ip("::ffff:10.0.2.2".parse().unwrap()));
    for bad_ip in [
        "192.168.1.93",
        "10.0.2.3",
        "::ffff:192.168.1.93",
        "::ffff:10.0.2.3",
        "::",
    ] {
        assert!(
            !is_local_ip(bad_ip.parse().unwrap()),
            "expected {bad_ip} to be rejected by is_local_ip"
        );
    }

    let mapped_bad_ws = RelayEndpointConfig {
        wss_url: "wss://[::ffff:192.168.1.93]:8443/v1/connect".into(),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };
    assert!(matches!(
        normalize_and_validate_ws_url(&mapped_bad_ws),
        Err(TransportError::InsecureNonLocalRejected(_))
    ));

    rt.block_on(async {
        // QuicTransport & AutoTransport MUST reject allow_insecure_local=true when quic_addr is
        // non-local even if wss_url claims 'localhost'.
        let spoof_ep = RelayEndpointConfig {
            wss_url: "wss://localhost:8443/v1/connect".into(),
            quic_addr: Some("192.168.1.93:8443".into()),
            relay_token: "tok".into(),
            tls_sha256: None,
            allow_insecure_local: true,
            noise_pub: None,
        };
        assert!(matches!(
            QuicTransport::connect_control(TransportConnectConfig::new(
                Role::Client,
                "r-spoof",
                1,
                spoof_ep.clone()
            ))
            .await,
            Err(TransportError::InsecureNonLocalRejected(_))
        ));
        let mut fq_cfg = TransportConnectConfig::new(Role::Client, "r-spoof", 2, spoof_ep);
        fq_cfg.mode = TransportMode::ForceQuic;
        assert!(matches!(
            AutoTransport::connect(fq_cfg, &NetworkRouteCache::default()).await,
            Err(TransportError::InsecureNonLocalRejected(_))
        ));

        // QuicDirectMedia MUST reject non-local IPv4 and IPv4-mapped IPv6 even with server_name='localhost'.
        assert!(matches!(
            QuicDirectMedia::connect("8.8.8.8:4433".parse().unwrap(), "localhost", None, true).await,
            Err(TransportError::InsecureNonLocalRejected(_))
        ));
        assert!(matches!(
            QuicDirectMedia::connect(
                "[::ffff:192.168.1.93]:4433".parse().unwrap(),
                "localhost",
                None,
                true
            )
            .await,
            Err(TransportError::InsecureNonLocalRejected(_))
        ));

        // If the host has a non-loopback LAN IP, bind a real quinn server on it and verify rejection.
        let lan_ips = enumerate_lan_candidates(4433, &[], false);
        if let Some(first_lan) = lan_ips.first().and_then(|s| s.parse::<SocketAddr>().ok()) {
            let tls_cfg = build_server_tls(&cert, vec![RP_QUIC_ALPN.to_vec()]);
            let quic_crypto = QuicServerConfig::try_from(tls_cfg).unwrap();
            let server_cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
            if let Ok(lan_ep) =
                quinn::Endpoint::server(server_cfg, SocketAddr::new(first_lan.ip(), 0))
            {
                let real_addr = lan_ep.local_addr().unwrap();
                let real_spoof_ep = RelayEndpointConfig {
                    wss_url: "wss://localhost:8443/v1/connect".into(),
                    quic_addr: Some(real_addr.to_string()),
                    relay_token: "tok".into(),
                    tls_sha256: None,
                    allow_insecure_local: true,
                    noise_pub: None,
                };
                assert!(matches!(
                    QuicTransport::connect_control(TransportConnectConfig::new(
                        Role::Client,
                        "r-lan-spoof",
                        3,
                        real_spoof_ep
                    ))
                    .await,
                    Err(TransportError::InsecureNonLocalRejected(_))
                ));
                assert!(matches!(
                    QuicDirectMedia::connect(real_addr, "localhost", None, true).await,
                    Err(TransportError::InsecureNonLocalRejected(_))
                ));
                lan_ep.close(0u32.into(), b"done");
            }
        }
    });
}

#[derive(Clone)]
struct MockWssConfig {
    expected_token: String,
    expected_path: String,
    emit_notice_on_ctrl: Option<RelayReply>,
    ctrl_echo: bool,
    media_echo: bool,
}

async fn spawn_mock_wss_server(
    tls: Option<Arc<rustls::ServerConfig>>,
    cfg: MockWssConfig,
) -> (SocketAddr, watch::Sender<bool>, mpsc::Receiver<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let (obs_tx, obs_rx) = mpsc::channel(64);

    tokio::spawn(async move {
        let acceptor = tls.map(TlsAcceptor::from);
        loop {
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() { break; }
                }
                accepted = listener.accept() => {
                    let Ok((tcp, _)) = accepted else { break; };
                    let acceptor = acceptor.clone();
                    let cfg = cfg.clone();
                    let obs_tx = obs_tx.clone();
                    tokio::spawn(async move {
                        let mut ws_cfg = WebSocketConfig::default();
                        ws_cfg.max_message_size = Some(MAX_WIRE_RECORD_LEN);
                        ws_cfg.max_frame_size = Some(MAX_WIRE_RECORD_LEN);
                        let expected_path = cfg.expected_path.clone();
                        let hdr_cb = move |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                            if req.uri().path() != expected_path {
                                let err = http::Response::builder().status(404).body(Some("Not Found".into())).unwrap();
                                return Err(err);
                            }
                            Ok(resp)
                        };

                        let mut ws = if let Some(acc) = acceptor {
                            let tls_s = acc.accept(tcp).await.unwrap();
                            let s = tokio_tungstenite::accept_hdr_async_with_config(tls_s, hdr_cb, Some(ws_cfg)).await.unwrap();
                            enum_stream::EitherWs::Tls(Box::new(s))
                        } else {
                            let s = tokio_tungstenite::accept_hdr_async_with_config(tcp, hdr_cb, Some(ws_cfg)).await.unwrap();
                            enum_stream::EitherWs::Plain(Box::new(s))
                        };

                        let Some(Ok(Message::Binary(first))) = ws.next().await else { return; };
                        let pkt = RelayRegisterPacket::decode(&first).unwrap();
                        if pkt.payload.relay_token != cfg.expected_token {
                            let rr = RelayReply { status: RelayStatus::AuthRejected, reason: "bad token".into() }.encode().unwrap();
                            let _ = ws.send(Message::Binary(rr.into())).await;
                            let _ = ws.close().await;
                            return;
                        }

                        match pkt.channel {
                            Channel::Control => {
                                let rr1 = RelayReply { status: RelayStatus::RegisteredWaiting, reason: "wait".into() }.encode().unwrap();
                                ws.send(Message::Binary(rr1.into())).await;
                                let rr2 = RelayReply { status: RelayStatus::PeerPaired, reason: "paired".into() }.encode().unwrap();
                                ws.send(Message::Binary(rr2.into())).await;
                                if let Some(notice) = &cfg.emit_notice_on_ctrl {
                                    let rrn = notice.encode().unwrap();
                                    ws.send(Message::Binary(rrn.into())).await;
                                }
                                while let Some(Ok(Message::Binary(b))) = ws.next().await {
                                    let _ = obs_tx.send(b.to_vec()).await;
                                    if cfg.ctrl_echo {
                                        let _ = ws.send(Message::Binary(b)).await;
                                    }
                                }
                            }
                            Channel::Media => {
                                let rr = RelayReply { status: RelayStatus::MediaBound, reason: "bound".into() }.encode().unwrap();
                                ws.send(Message::Binary(rr.into())).await;
                                while let Some(Ok(Message::Binary(b))) = ws.next().await {
                                    let _ = obs_tx.send(b.to_vec()).await;
                                    if cfg.media_echo {
                                        let _ = ws.send(Message::Binary(b)).await;
                                    }
                                }
                            }
                        }
                    });
                }
            }
        }
    });

    (addr, shutdown_tx, obs_rx)
}

mod enum_stream {
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpStream;
    use tokio_rustls::server::TlsStream;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::WebSocketStream;

    pub enum EitherWs {
        Tls(Box<WebSocketStream<TlsStream<TcpStream>>>),
        Plain(Box<WebSocketStream<TcpStream>>),
    }

    impl EitherWs {
        pub async fn next(
            &mut self,
        ) -> Option<Result<Message, tokio_tungstenite::tungstenite::Error>> {
            match self {
                Self::Tls(s) => s.next().await,
                Self::Plain(s) => s.next().await,
            }
        }

        pub async fn send(&mut self, msg: Message) {
            match self {
                Self::Tls(s) => {
                    let _ = s.send(msg).await;
                }
                Self::Plain(s) => {
                    let _ = s.send(msg).await;
                }
            }
        }

        pub async fn close(&mut self) {
            match self {
                Self::Tls(s) => {
                    let _ = s.close(None).await;
                }
                Self::Plain(s) => {
                    let _ = s.close(None).await;
                }
            }
        }
    }
}

#[tokio::test]
async fn wss_dual_channel_framing_and_bounds() {
    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let (addr, shutdown_tx, _obs) = spawn_mock_wss_server(
        Some(tls_cfg.clone()),
        MockWssConfig {
            expected_token: "good-token".into(),
            expected_path: "/v1/connect".into(),
            emit_notice_on_ctrl: None,
            ctrl_echo: true,
            media_echo: true,
        },
    )
    .await;

    // 1. Good WSS connect with default /v1/connect path + tls_sha256 pin.
    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}", addr.port()),
        quic_addr: None,
        relay_token: "good-token".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let cfg = TransportConnectConfig::new(Role::Client, "room-wss", 11, endpoint.clone());
    let wss = WssTransport::connect_control(cfg).await.unwrap();
    assert_eq!(wss.endpoint_url().path(), "/v1/connect");
    assert_eq!(wss.initial_control_status(), RelayStatus::RegisteredWaiting);
    match wss.recv(Channel::Control).await.unwrap() {
        TransportMessage::RelayNotice(rr) => assert_eq!(rr.status, RelayStatus::PeerPaired),
        other => panic!("expected PeerPaired notice, got {other:?}"),
    }

    assert!(!wss.is_media_open());
    wss.open_media().await.unwrap();
    assert!(wss.is_media_open());

    // Concurrent Control + Media full-duplex exchange.
    let ctrl_payload = b"control-hello";
    let media_payload = b"media-idr-frame";
    let (c_res, m_res) = tokio::join!(
        wss.send(Channel::Control, ctrl_payload),
        wss.send(Channel::Media, media_payload),
    );
    c_res.unwrap();
    m_res.unwrap();

    match wss.recv(Channel::Control).await.unwrap() {
        TransportMessage::WireRecord(b) => assert_eq!(b.as_ref(), ctrl_payload),
        other => panic!("unexpected ctrl msg: {other:?}"),
    }
    match wss.recv(Channel::Media).await.unwrap() {
        TransportMessage::WireRecord(b) => assert_eq!(b.as_ref(), media_payload),
        other => panic!("unexpected media msg: {other:?}"),
    }

    // Oversized record (> MAX_WIRE_RECORD_LEN) rejected before sending.
    let too_big = vec![0xAAu8; MAX_WIRE_RECORD_LEN + 1];
    assert!(wss.send(Channel::Media, &too_big).await.is_err());

    wss.close().await.unwrap();

    // 2. AuthRejected propagation.
    let mut bad_tok_ep = endpoint.clone();
    bad_tok_ep.relay_token = "wrong-token".into();
    let bad_cfg = TransportConnectConfig::new(Role::Client, "room-wss", 12, bad_tok_ep);
    assert!(matches!(
        WssTransport::connect_control(bad_cfg).await,
        Err(TransportError::RelayAuthRejected { .. })
    ));

    // 3. Mid-session PeerDisconnected notice surfaced cleanly as RelayNotice.
    let (n_addr, n_shutdown, _) = spawn_mock_wss_server(
        Some(tls_cfg),
        MockWssConfig {
            expected_token: "good-token".into(),
            expected_path: "/v1/connect".into(),
            emit_notice_on_ctrl: Some(RelayReply {
                status: RelayStatus::PeerDisconnected,
                reason: "host left".into(),
            }),
            ctrl_echo: false,
            media_echo: false,
        },
    )
    .await;
    let n_ep = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", n_addr.port()),
        quic_addr: None,
        relay_token: "good-token".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let n_wss =
        WssTransport::connect_control(TransportConnectConfig::new(Role::Client, "r2", 1, n_ep))
            .await
            .unwrap();
    assert_eq!(
        n_wss.recv(Channel::Control).await.unwrap(),
        TransportMessage::RelayNotice(RelayReply {
            status: RelayStatus::PeerPaired,
            reason: "paired".into()
        })
    );
    assert_eq!(
        n_wss.recv(Channel::Control).await.unwrap(),
        TransportMessage::RelayNotice(RelayReply {
            status: RelayStatus::PeerDisconnected,
            reason: "host left".into()
        })
    );
    n_wss.close().await.unwrap();
    let _ = n_shutdown.send(true);
    let _ = shutdown_tx.send(true);

    // 4. Plain ws:// accepted on 127.0.0.1 when allow_insecure_local == true, rejected when false.
    let (ws_addr, ws_shutdown, _) = spawn_mock_wss_server(
        None,
        MockWssConfig {
            expected_token: "tok".into(),
            expected_path: "/v1/connect".into(),
            emit_notice_on_ctrl: None,
            ctrl_echo: true,
            media_echo: false,
        },
    )
    .await;
    let ws_ep = RelayEndpointConfig {
        wss_url: format!("ws://127.0.0.1:{}/v1/connect", ws_addr.port()),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };
    let plain_wss =
        WssTransport::connect_control(TransportConnectConfig::new(Role::Client, "r3", 2, ws_ep))
            .await
            .unwrap();
    plain_wss.close().await.unwrap();
    let _ = ws_shutdown.send(true);
}

async fn read_rp_from_quic(recv: &mut quinn::RecvStream) -> RelayRegisterPacket {
    let mut hdr = [0u8; RELAY_REGISTER_HEADER_LEN];
    recv.read_exact(&mut hdr).await.unwrap();
    let plen = u16::from_be_bytes([hdr[5], hdr[6]]) as usize;
    assert!(plen <= MAX_RELAY_REGISTER_LEN);
    let mut full = Vec::with_capacity(RELAY_REGISTER_HEADER_LEN + plen);
    full.extend_from_slice(&hdr);
    if plen > 0 {
        let mut body = vec![0u8; plen];
        recv.read_exact(&mut body).await.unwrap();
        full.extend_from_slice(&body);
    }
    RelayRegisterPacket::decode(&full).unwrap()
}

async fn read_framed_from_quic(recv: &mut quinn::RecvStream) -> Vec<u8> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await.unwrap();
    let len = u32::from_be_bytes(len_buf) as usize;
    let mut body = vec![0u8; len];
    recv.read_exact(&mut body).await.unwrap();
    body
}

#[tokio::test]
async fn quic_dual_stream_and_record_framing() {
    let cert = generate_test_cert();
    let (ep, qaddr) = build_quinn_server(&cert, None);
    let (stop_tx, mut stop_rx) = watch::channel(false);

    let srv = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() { break; }
                }
                incoming = ep.accept() => {
                    let Some(inc) = incoming else { break; };
                    tokio::spawn(async move {
                        let Ok(conn) = inc.await else { return; };
                        // Verify negotiated ALPN is b"rp-quic-v1"
                        let alpn = conn
                            .handshake_data()
                            .and_then(|d| d.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
                            .and_then(|h| h.protocol);
                        assert_eq!(alpn.as_deref(), Some(RP_QUIC_ALPN));

                        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                            tokio::spawn(async move {
                                let pkt = read_rp_from_quic(&mut recv).await;
                                match pkt.channel {
                                    Channel::Control => {
                                        // Single raw RR preamble (RegisteredWaiting), then ALL subsequent
                                        // records (including PeerPaired) MUST use [u32 BE len][bytes] framing.
                                        let r1 = RelayReply { status: RelayStatus::RegisteredWaiting, reason: "wait".into() }.encode().unwrap();
                                        send.write_all(&r1).await.unwrap();
                                        let r2 = RelayReply { status: RelayStatus::PeerPaired, reason: "paired".into() }.encode().unwrap();
                                        let r2_framed = encode_quic_record(&r2).unwrap();
                                        send.write_all(&r2_framed).await.unwrap();

                                        // Echo one record then send framed RR notice
                                        let rec = read_framed_from_quic(&mut recv).await;
                                        let framed = encode_quic_record(&rec).unwrap();
                                        send.write_all(&framed).await.unwrap();

                                        let notice = RelayReply { status: RelayStatus::ReplacedByNewSession, reason: "replaced".into() }.encode().unwrap();
                                        let notice_framed = encode_quic_record(&notice).unwrap();
                                        send.write_all(&notice_framed).await.unwrap();

                                        // Send a fragmented record across pauses to exercise cancellation safety.
                                        let frag_framed = encode_quic_record(b"cancel-safe-ok").unwrap();
                                        send.write_all(&frag_framed[..2]).await.unwrap();
                                        tokio::time::sleep(Duration::from_millis(35)).await;
                                        send.write_all(&frag_framed[2..8]).await.unwrap();
                                        tokio::time::sleep(Duration::from_millis(35)).await;
                                        send.write_all(&frag_framed[8..]).await.unwrap();
                                    }
                                    Channel::Media => {
                                        let r = RelayReply { status: RelayStatus::MediaBound, reason: "bound".into() }.encode().unwrap();
                                        send.write_all(&r).await.unwrap();
                                        let rec = read_framed_from_quic(&mut recv).await;
                                        let framed = encode_quic_record(&rec).unwrap();
                                        send.write_all(&framed).await.unwrap();
                                    }
                                }
                            });
                        }
                    });
                }
            }
        }
    });

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}", qaddr.port()),
        quic_addr: Some(qaddr.to_string()),
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let qt = QuicTransport::connect_control(TransportConnectConfig::new(
        Role::Client,
        "room-q",
        99,
        endpoint,
    ))
    .await
    .unwrap();
    assert_eq!(qt.kind(), TransportKind::Quic);
    assert_eq!(qt.initial_control_status(), RelayStatus::RegisteredWaiting);

    // Raw PeerPaired transitions Control stream into [u32 BE len][bytes] framing.
    assert_eq!(
        qt.recv(Channel::Control).await.unwrap(),
        TransportMessage::RelayNotice(RelayReply {
            status: RelayStatus::PeerPaired,
            reason: "paired".into()
        })
    );

    qt.open_media().await.unwrap();
    assert!(qt.is_media_open());

    qt.send(Channel::Control, b"ctrl-quic").await.unwrap();
    qt.send(Channel::Media, b"media-quic").await.unwrap();

    assert_eq!(
        qt.recv(Channel::Control).await.unwrap(),
        TransportMessage::WireRecord(Bytes::from_static(b"ctrl-quic"))
    );
    assert_eq!(
        qt.recv(Channel::Control).await.unwrap(),
        TransportMessage::RelayNotice(RelayReply {
            status: RelayStatus::ReplacedByNewSession,
            reason: "replaced".into()
        })
    );
    assert_eq!(
        qt.recv(Channel::Media).await.unwrap(),
        TransportMessage::WireRecord(Bytes::from_static(b"media-quic"))
    );

    // Cancellation safety: repeatedly drop qt.recv(Control) via tokio::select! timeout
    // while the peer trickles length + body chunks, then read the intact record.
    let mut cancelled_once = false;
    let cancel_res = loop {
        tokio::select! {
            biased;
            res = qt.recv(Channel::Control) => break res.unwrap(),
            _ = tokio::time::sleep(Duration::from_millis(12)) => {
                cancelled_once = true;
            }
        }
    };
    assert!(cancelled_once);
    assert_eq!(
        cancel_res,
        TransportMessage::WireRecord(Bytes::from_static(b"cancel-safe-ok"))
    );

    // Oversized record rejected.
    let too_big = vec![0x55u8; MAX_WIRE_RECORD_LEN + 1];
    assert!(qt.send(Channel::Media, &too_big).await.is_err());

    qt.close().await.unwrap();
    let _ = stop_tx.send(true);
    srv.abort();
}

#[tokio::test]
async fn lan_probe_rtt_threshold_and_timeout() {
    let token = [0x42u8; 16];
    let cands = enumerate_lan_candidates(55000, &[IpAddr::V4(Ipv4Addr::LOCALHOST)], true);
    assert!(!cands.is_empty());

    // 1. Immediate loopback ACK (< 5ms) -> hit!
    let (addr_fast, h_fast) =
        LanProber::spawn_responder(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0), token)
            .await
            .unwrap();
    let hit = LanProber::probe_candidates(
        &[addr_fast.to_string()],
        token,
        Duration::from_millis(150),
        Duration::from_millis(5),
    )
    .await
    .unwrap()
    .expect("expected loopback LAN hit < 5ms");
    assert_eq!(hit.peer_addr, addr_fast);
    assert!(hit.rtt < Duration::from_millis(5));
    h_fast.shutdown();

    // 2. Wrong probe_token -> ignored -> 150ms timeout returns None.
    let (addr_wrong, h_wrong) = LanProber::spawn_responder(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        [0x99u8; 16],
    )
    .await
    .unwrap();
    let miss_token = LanProber::probe_candidates(
        &[addr_wrong.to_string()],
        token,
        Duration::from_millis(80),
        Duration::from_millis(5),
    )
    .await
    .unwrap();
    assert!(miss_token.is_none());
    h_wrong.shutdown();

    // 3. Artificial 15ms delay -> rtt >= 5ms -> rejected (None).
    let (addr_slow, h_slow) = LanProber::spawn_responder_with_delay(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        token,
        Duration::from_millis(15),
    )
    .await
    .unwrap();
    let miss_slow = LanProber::probe_candidates(
        &[addr_slow.to_string()],
        token,
        Duration::from_millis(150),
        Duration::from_millis(5),
    )
    .await
    .unwrap();
    assert!(miss_slow.is_none());
    h_slow.shutdown();

    // 4. Silent UDP blackhole finishes around 150ms (< 250ms) and returns None.
    let bh = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let bh_addr = bh.local_addr().unwrap();
    let t0 = Instant::now();
    let miss_bh = LanProber::probe_candidates(
        &[bh_addr.to_string()],
        token,
        Duration::from_millis(150),
        Duration::from_millis(5),
    )
    .await
    .unwrap();
    let elapsed = t0.elapsed();
    assert!(miss_bh.is_none());
    assert!(elapsed < Duration::from_millis(250), "elapsed={elapsed:?}");

    // 5. Also verify LanTransport upgrades Media to QuicDirectMedia and reverts cleanly if closed.
    let cert = generate_test_cert();
    let (qep, qaddr) = build_quinn_server(&cert, None);
    let qsrv = tokio::spawn(async move {
        if let Some(inc) = qep.accept().await {
            let conn = inc.await.unwrap();
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            let msg = read_framed_from_quic(&mut recv).await;
            let framed = encode_quic_record(&msg).unwrap();
            send.write_all(&framed).await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    });

    let (wss_addr, wss_shutdown, _) = spawn_mock_wss_server(
        Some(build_server_tls(&cert, vec![])),
        MockWssConfig {
            expected_token: "tok".into(),
            expected_path: "/v1/connect".into(),
            emit_notice_on_ctrl: None,
            ctrl_echo: true,
            media_echo: true,
        },
    )
    .await;
    let wss_ep = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let wss = Arc::new(
        WssTransport::connect_control(TransportConnectConfig::new(Role::Client, "r", 1, wss_ep))
            .await
            .unwrap(),
    );
    let overlay = LanTransport::new(wss);
    assert_eq!(overlay.kind(), TransportKind::Wss);
    let direct = QuicDirectMedia::connect(qaddr, "127.0.0.1", Some(cert.sha256), false)
        .await
        .unwrap();
    overlay.upgrade_media(direct).await;
    assert_eq!(overlay.kind(), TransportKind::WssLanDirect);
    overlay.send(Channel::Media, b"lan-direct-frame").await.unwrap();
    assert_eq!(
        overlay.recv(Channel::Media).await.unwrap(),
        TransportMessage::WireRecord(Bytes::from_static(b"lan-direct-frame"))
    );
    overlay.close().await.unwrap();
    let _ = wss_shutdown.send(true);
    qsrv.abort();

    // Ensure LanProbeAck frame type import isn't unused if tested indirectly
    let _ = std::mem::size_of::<LanProbeAck>();
}

#[tokio::test]
async fn auto_transport_udp_blackhole_500ms_fallback_and_cache() {
    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let (wss_addr, wss_shutdown, _) = spawn_mock_wss_server(
        Some(tls_cfg),
        MockWssConfig {
            expected_token: "tok".into(),
            expected_path: "/v1/connect".into(),
            emit_notice_on_ctrl: None,
            ctrl_echo: true,
            media_echo: false,
        },
    )
    .await;

    // UDP blackhole socket that counts received packets and never replies.
    let bh_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let bh_addr = bh_sock.local_addr().unwrap();
    let udp_rx_count = Arc::new(AtomicUsize::new(0));
    let bh_count = Arc::clone(&udp_rx_count);
    let bh_sock_task = Arc::clone(&bh_sock);
    let bh_task = tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        while bh_sock_task.recv_from(&mut buf).await.is_ok() {
            bh_count.fetch_add(1, Ordering::Relaxed);
        }
    });

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: Some(bh_addr.to_string()),
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let cache = NetworkRouteCache::new(Duration::from_secs(600));

    // 1. Auto mode falls back from UDP blackhole to WSS within the cross-ocean QUIC budget (<= 1600ms).
    let mut cfg1 = TransportConnectConfig::new(Role::Client, "r-auto", 1, endpoint.clone());
    cfg1.mode = TransportMode::Auto;
    let t0 = Instant::now();
    let tr1 = AutoTransport::connect(cfg1.clone(), &cache).await.unwrap();
    let elapsed1 = t0.elapsed();
    assert_eq!(tr1.kind(), TransportKind::Wss);
    assert!(
        elapsed1 <= Duration::from_millis(1600),
        "fallback took {elapsed1:?}, expected <= 1600ms"
    );
    assert!(udp_rx_count.load(Ordering::Relaxed) >= 1);
    tr1.close().await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    // 2. Second Auto connect hits 10-min cache -> skips UDP (0 new UDP packets) in < 100ms.
    let before = udp_rx_count.load(Ordering::Relaxed);
    let t1 = Instant::now();
    let tr2 = AutoTransport::connect(cfg1.clone(), &cache).await.unwrap();
    let elapsed2 = t1.elapsed();
    assert_eq!(tr2.kind(), TransportKind::Wss);
    assert_eq!(udp_rx_count.load(Ordering::Relaxed), before);
    assert!(elapsed2 < Duration::from_millis(150), "cached WSS took {elapsed2:?}");
    tr2.close().await.unwrap();

    // 3. Verify 10-minute cache expiry via injectable Instant.
    let key = RouteCacheKey::from_config(&cfg1);
    let t_base = Instant::now();
    cache.clear();
    cache.record_quic_blocked(&key, t_base);
    assert!(cache.should_skip_quic(&key, t_base + Duration::from_secs(599)));
    assert!(!cache.should_skip_quic(&key, t_base + Duration::from_secs(601)));

    // 4. ForceWss skips UDP completely.
    let before_fw = udp_rx_count.load(Ordering::Relaxed);
    let mut fw_cfg = cfg1.clone();
    fw_cfg.mode = TransportMode::ForceWss;
    let tr_fw = AutoTransport::connect(fw_cfg, &cache).await.unwrap();
    assert_eq!(tr_fw.kind(), TransportKind::Wss);
    assert_eq!(udp_rx_count.load(Ordering::Relaxed), before_fw);
    tr_fw.close().await.unwrap();

    // 5. ForceQuic on blackhole MUST fail without falling back to WSS.
    let mut fq_cfg = cfg1;
    fq_cfg.mode = TransportMode::ForceQuic;
    assert!(AutoTransport::connect(fq_cfg, &cache).await.is_err());

    // 6. Auto mode with healthy QUIC prefers QUIC.
    let (qep, qaddr) = build_quinn_server(&cert, None);
    let q_srv = tokio::spawn(async move {
        if let Some(inc) = qep.accept().await {
            let conn = inc.await.unwrap();
            if let Ok((mut send, mut recv)) = conn.accept_bi().await {
                let _ = read_rp_from_quic(&mut recv).await;
                let rr = RelayReply {
                    status: RelayStatus::PeerPaired,
                    reason: "ok".into(),
                }
                .encode()
                .unwrap();
                let _ = send.write_all(&rr).await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    });
    let healthy_ep = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: Some(qaddr.to_string()),
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let tr_q = AutoTransport::connect(
        TransportConnectConfig::new(Role::Client, "r-q", 7, healthy_ep),
        &NetworkRouteCache::default(),
    )
    .await
    .unwrap();
    assert_eq!(tr_q.kind(), TransportKind::Quic);
    tr_q.close().await.unwrap();

    q_srv.abort();
    bh_task.abort();
    let _ = wss_shutdown.send(true);
    let _ = (Ipv6Addr::LOCALHOST, TcpSocket::new_v4(), oneshot::channel::<()>());
}

#[tokio::test]
async fn send_stall_ms_measurement_under_backpressure() {
    let cert = generate_test_cert();
    // Tiny QUIC stream receive window (1 KiB) causes deterministic flow-control backpressure
    // when sending a 64 KiB payload while the server pauses reading for 60ms.
    let (qep, qaddr) = build_quinn_server(&cert, Some(1024));
    let (release_tx, release_rx) = oneshot::channel::<()>();

    let srv = tokio::spawn(async move {
        let inc = qep.accept().await.unwrap();
        let conn = inc.await.unwrap();
        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
            let pkt = read_rp_from_quic(&mut recv).await;
            match pkt.channel {
                Channel::Control => {
                    let rr = RelayReply {
                        status: RelayStatus::PeerPaired,
                        reason: "ok".into(),
                    }
                    .encode()
                    .unwrap();
                    send.write_all(&rr).await.unwrap();
                }
                Channel::Media => {
                    let rr = RelayReply {
                        status: RelayStatus::MediaBound,
                        reason: "bound".into(),
                    }
                    .encode()
                    .unwrap();
                    send.write_all(&rr).await.unwrap();
                    // Hold off reading media data until signaled so client write stalls >= 40ms.
                    let _ = release_rx.await;
                    let _ = read_framed_from_quic(&mut recv).await;
                    let _ = read_framed_from_quic(&mut recv).await;
                    break;
                }
            }
        }
    });

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}", qaddr.port()),
        quic_addr: Some(qaddr.to_string()),
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let qt = Arc::new(
        QuicTransport::connect_control(TransportConnectConfig::new(
            Role::Host,
            "r-stall",
            5,
            endpoint,
        ))
        .await
        .unwrap(),
    );
    qt.open_media().await.unwrap();

    // Release reader after 60ms so the 64 KiB send blocks on flow control first, then completes.
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        let _ = release_tx.send(());
    });

    let big_frame = vec![0x77u8; 64 * 1024];
    let _ = qt.send(Channel::Media, &big_frame).await.unwrap();
    let metrics2 = qt.send(Channel::Media, &big_frame).await.unwrap();
    let snap = qt.stall_metrics(Channel::Media);
    assert!(
        snap.peak_ms >= 20 || metrics2.send_stall_ms >= 20,
        "expected send_stall_ms >= 20 under flow-control backpressure, got snap={snap:?}, metrics2={metrics2:?}"
    );
    let taken = qt.take_media_peak_stall_ms();
    assert!(taken >= 20);
    assert_eq!(qt.take_media_peak_stall_ms(), 0);

    qt.close().await.unwrap();
    srv.abort();
}

#[tokio::test]
async fn auto_transport_high_rtt_wss_fallback_survives_500ms_quic_cutoff() {
    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);

    // Mock TLS WSS server that waits 450ms before sending PeerPaired, simulating ~180ms-RTT
    // cross-border handshake latency (> 500ms total once started at 250ms hedge delay).
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wss_addr = listener.local_addr().unwrap();
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        let acceptor = TlsAcceptor::from(tls_cfg);
        loop {
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() { break; }
                }
                accepted = listener.accept() => {
                    let Ok((tcp, _)) = accepted else { break; };
                    let acc = acceptor.clone();
                    tokio::spawn(async move {
                        use futures_util::{SinkExt, StreamExt};
                        let Ok(tls_s) = acc.accept(tcp).await else { return; };
                        let Ok(mut ws) = tokio_tungstenite::accept_async(tls_s).await else { return; };
                        let Some(Ok(Message::Binary(_))) = ws.next().await else { return; };
                        tokio::time::sleep(Duration::from_millis(450)).await;
                        let rr = RelayReply { status: RelayStatus::PeerPaired, reason: "high-rtt-ok".into() }
                            .encode()
                            .unwrap();
                        let _ = ws.send(Message::Binary(rr.into())).await;
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    });
                }
            }
        }
    });

    // UDP blackhole socket counting UDP probes.
    let bh_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let bh_addr = bh_sock.local_addr().unwrap();
    let udp_rx_count = Arc::new(AtomicUsize::new(0));
    let bh_count = Arc::clone(&udp_rx_count);
    let bh_sock_task = Arc::clone(&bh_sock);
    let bh_task = tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        while bh_sock_task.recv_from(&mut buf).await.is_ok() {
            bh_count.fetch_add(1, Ordering::Relaxed);
        }
    });

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: Some(bh_addr.to_string()),
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let cache = NetworkRouteCache::new(Duration::from_secs(600));
    let mut cfg = TransportConnectConfig::new(Role::Client, "r-high-rtt", 1, endpoint);
    cfg.mode = TransportMode::Auto;
    cfg.quic_fallback_budget_ms = 500;
    cfg.quic_hedge_delay_ms = 250;
    cfg.quic_hard_cutoff_ms = 400;
    cfg.wss_connect_timeout_ms = 5_000;

    let t0 = Instant::now();
    let tr = AutoTransport::connect(cfg.clone(), &cache)
        .await
        .expect("high-RTT WSS fallback must survive past 500ms QUIC cutoff");
    let elapsed = t0.elapsed();
    assert_eq!(tr.kind(), TransportKind::Wss);
    assert!(
        elapsed >= Duration::from_millis(500),
        "expected elapsed >= 500ms on high-RTT link, got {elapsed:?}"
    );
    let key = RouteCacheKey::from_config(&cfg);
    assert!(cache.should_skip_quic(&key, Instant::now()));
    tr.close().await.unwrap();

    // Subsequent connect hits PreferWss cache with 0 new UDP packets.
    let before = udp_rx_count.load(Ordering::Relaxed);
    let tr2 = AutoTransport::connect(cfg, &cache).await.unwrap();
    assert_eq!(tr2.kind(), TransportKind::Wss);
    assert_eq!(udp_rx_count.load(Ordering::Relaxed), before);
    tr2.close().await.unwrap();

    bh_task.abort();
    let _ = shutdown_tx.send(true);
}

#[tokio::test]
async fn lan_transport_end_to_end_try_lan_upgrade() {
    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let (wss_addr, wss_shutdown, _) = spawn_mock_wss_server(
        Some(tls_cfg),
        MockWssConfig {
            expected_token: "tok".into(),
            expected_path: "/v1/connect".into(),
            emit_notice_on_ctrl: None,
            ctrl_echo: true,
            media_echo: true,
        },
    )
    .await;

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: true,
        noise_pub: None,
    };

    let mut host_cfg = TransportConnectConfig::new(Role::Host, "r-lan", 1, endpoint.clone());
    host_cfg.lan_listen_addr = Some("127.0.0.1:0".parse().unwrap());
    host_cfg.lan_include_loopback = true;
    let host_wss = Arc::new(WssTransport::connect_control(host_cfg.clone()).await.unwrap());
    let host_lan = LanTransport::from_connect_config(host_wss, &host_cfg);

    let client_cfg = TransportConnectConfig::new(Role::Client, "r-lan", 1, endpoint);
    let client_wss = Arc::new(WssTransport::connect_control(client_cfg.clone()).await.unwrap());
    let client_lan = Arc::new(LanTransport::from_connect_config(client_wss, &client_cfg));

    host_lan.open_media().await.unwrap();
    client_lan.open_media().await.unwrap();

    let cands = host_lan
        .local_lan_candidates()
        .expect("Host LanTransport must advertise LanCandidates");
    assert!(!cands.addrs.is_empty());

    // Start recv(Channel::Media) BEFORE upgrade_media completes to verify media_notify wake-up!
    let reader_client = Arc::clone(&client_lan);
    let recv_handle = tokio::spawn(async move { reader_client.recv(Channel::Media).await.unwrap() });
    tokio::time::sleep(Duration::from_millis(20)).await;

    let upgraded = client_lan.try_lan_upgrade(cands).await.unwrap();
    assert_eq!(upgraded, Some(TransportKind::WssLanDirect));
    assert_eq!(client_lan.kind(), TransportKind::WssLanDirect);

    // Wait briefly for Host's background LanDirectListener accept_direct to install direct_media.
    for _ in 0..40 {
        if host_lan.kind() == TransportKind::WssLanDirect {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(host_lan.kind(), TransportKind::WssLanDirect);

    // Send Media from Host over direct QUIC; woken-up Client recv(Media) receives it immediately!
    host_lan.send(Channel::Media, b"direct-media-ok").await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(2), recv_handle)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        got,
        TransportMessage::WireRecord(Bytes::from_static(b"direct-media-ok"))
    );

    // Control remains on WSS (first message from mock WSS server is the PeerPaired notice).
    assert_eq!(
        host_lan.recv(Channel::Control).await.unwrap(),
        TransportMessage::RelayNotice(RelayReply {
            status: RelayStatus::PeerPaired,
            reason: "paired".into()
        })
    );
    host_lan.send(Channel::Control, b"ctrl-still-wss").await.unwrap();
    assert_eq!(
        host_lan.recv(Channel::Control).await.unwrap(),
        TransportMessage::WireRecord(Bytes::from_static(b"ctrl-still-wss"))
    );

    // Non-local candidate with tls_sha256 == None & allow_insecure_local == true safely refuses
    // direct upgrade (returns Ok(None)) rather than failing the session.
    let non_local_cands = core_proto::LanCandidates {
        addrs: vec!["192.168.1.93:4433".into()],
        probe_token: [0x11; 16],
    };
    let client_cfg_nl = TransportConnectConfig::new(
        Role::Client,
        "r-lan-nl",
        3,
        RelayEndpointConfig {
            wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
            quic_addr: None,
            relay_token: "tok".into(),
            tls_sha256: Some(cert.sha256),
            allow_insecure_local: true,
            noise_pub: None,
        },
    );
    let client_wss_nl = Arc::new(WssTransport::connect_control(client_cfg_nl.clone()).await.unwrap());
    let client_lan_nl = LanTransport::from_connect_config(client_wss_nl, &client_cfg_nl);
    assert_eq!(client_lan_nl.try_lan_upgrade(non_local_cands).await.unwrap(), None);
    assert_eq!(client_lan_nl.kind(), TransportKind::Wss);
    client_lan_nl.close().await.unwrap();

    client_lan.close().await.unwrap();
    host_lan.close().await.unwrap();
    let _ = wss_shutdown.send(true);
}

#[tokio::test]
async fn lan_direct_listener_stalled_handshake_does_not_block_accept_direct() {
    let listener = Arc::new(
        LanDirectListener::bind("127.0.0.1:0".parse().unwrap(), true, None).unwrap(),
    );
    let addr = listener.local_addr();
    let sha = listener.cert_sha256();
    let token = listener.probe_token();

    // Start accept_direct first so Quinn drives incoming handshakes.
    let listener_task = Arc::clone(&listener);
    let accept_task = tokio::spawn(async move { listener_task.accept_direct().await });

    // Attacker completes TLS QUIC handshake to LanDirectListener but NEVER calls open_bi().
    let rustls_cfg = build_rustls_client_config(Some(sha), false, Some(RP_QUIC_ALPN)).unwrap();
    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(rustls_cfg).unwrap();
    let mut attacker_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    attacker_ep.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic_crypto)));
    let _attacker_conn = attacker_ep
        .connect(addr, "127.0.0.1")
        .unwrap()
        .await
        .unwrap();

    // Legitimate peer dials and sends valid probe_token -> MUST NOT block behind stalled attacker!
    let t0 = Instant::now();
    let legit = QuicDirectMedia::connect(addr, "127.0.0.1", Some(sha), false)
        .await
        .unwrap();
    legit.send(&token).await.unwrap();

    let accepted = tokio::time::timeout(Duration::from_millis(1_000), accept_task)
        .await
        .expect("accept_direct blocked behind stalled peer")
        .unwrap()
        .unwrap();
    assert!(
        t0.elapsed() < Duration::from_millis(1_000),
        "legit connect should bypass stalled peer quickly, took {:?}",
        t0.elapsed()
    );

    accepted.send(b"hello-over-direct").await.unwrap();
    assert_eq!(
        legit.recv().await.unwrap(),
        TransportMessage::WireRecord(Bytes::from_static(b"hello-over-direct"))
    );

    accepted.close().await;
    legit.close().await;
    listener.close();

    // Also verify a stalled attacker connection is closed by accept_direct's 2s timeout
    // (NOT left open for Quinn's 30s idle timeout).
    let listener2 = Arc::new(
        LanDirectListener::bind("127.0.0.1:0".parse().unwrap(), true, None).unwrap(),
    );
    let addr2 = listener2.local_addr();
    let sha2 = listener2.cert_sha256();
    let listener2_task = Arc::clone(&listener2);
    let accept2_task = tokio::spawn(async move { listener2_task.accept_direct().await });

    let rustls_cfg2 = build_rustls_client_config(Some(sha2), false, Some(RP_QUIC_ALPN)).unwrap();
    let quic_crypto2 = quinn::crypto::rustls::QuicClientConfig::try_from(rustls_cfg2).unwrap();
    let mut attacker_ep2 = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    attacker_ep2.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic_crypto2)));
    let attacker_conn2 = attacker_ep2
        .connect(addr2, "127.0.0.1")
        .unwrap()
        .await
        .unwrap();

    let closed_err = tokio::time::timeout(Duration::from_secs(4), attacker_conn2.closed())
        .await
        .expect("stalled attacker connection should be closed after 2s timeout, not 30s");
    assert!(matches!(
        closed_err,
        quinn::ConnectionError::ApplicationClosed(_)
    ));

    listener2.close();
    let _ = accept2_task.await;
}

#[tokio::test]
async fn quic_close_flushes_final_control_record_before_connection_close() {
    let cert = generate_test_cert();
    let (qep, qaddr) = build_quinn_server(&cert, None);
    let (got_tx, got_rx) = oneshot::channel::<Result<Vec<u8>, String>>();

    let srv = tokio::spawn(async move {
        let Some(inc) = qep.accept().await else {
            let _ = got_tx.send(Err("no incoming connection".into()));
            return;
        };
        let conn = inc.await.unwrap();
        let (mut send, mut recv) = conn.accept_bi().await.unwrap();
        let _pkt = read_rp_from_quic(&mut recv).await;
        let rr = RelayReply {
            status: RelayStatus::PeerPaired,
            reason: "paired".into(),
        }
        .encode()
        .unwrap();
        send.write_all(&rr).await.unwrap();

        // Simulate a brief reader/scheduler delay while the peer sends its final Control
        // record (e.g. AuthReject) and immediately calls QuicTransport::close().
        tokio::time::sleep(Duration::from_millis(40)).await;

        let mut len_buf = [0u8; 4];
        if let Err(e) = recv.read_exact(&mut len_buf).await {
            let _ = got_tx.send(Err(format!("read_len failed before final record: {e}")));
            return;
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        let mut body = vec![0u8; len];
        if let Err(e) = recv.read_exact(&mut body).await {
            let _ = got_tx.send(Err(format!("read_body failed: {e}")));
            return;
        }
        let _ = got_tx.send(Ok(body));
    });

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}", qaddr.port()),
        quic_addr: Some(qaddr.to_string()),
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let qt = QuicTransport::connect_control(TransportConnectConfig::new(
        Role::Host,
        "r-flush",
        9,
        endpoint,
    ))
    .await
    .unwrap();

    let final_record = b"AUTH_REJECT_FINAL_RECORD";
    qt.send(Channel::Control, final_record).await.unwrap();
    // Immediately close without sleeping; QuicTransport::close() must flush ctrl_tx before CONNECTION_CLOSE.
    qt.close().await.unwrap();

    let received = tokio::time::timeout(Duration::from_secs(2), got_rx)
        .await
        .expect("timed out waiting for server read")
        .unwrap()
        .expect("server must receive final Control record before CONNECTION_CLOSE");
    assert_eq!(received.as_slice(), final_record);

    srv.abort();
}

#[tokio::test]
async fn lan_direct_listener_16_slowloris_flood_does_not_starve_legit_peer() {
    let listener = Arc::new(
        LanDirectListener::bind("127.0.0.1:0".parse().unwrap(), true, None).unwrap(),
    );
    let addr = listener.local_addr();
    let sha = listener.cert_sha256();
    let token = listener.probe_token();

    let listener_task = Arc::clone(&listener);
    let accept_task = tokio::spawn(async move { listener_task.accept_direct().await });

    // Launch 16 concurrent stalled QUIC connections that complete TLS without calling open_bi().
    let rustls_cfg = build_rustls_client_config(Some(sha), false, Some(RP_QUIC_ALPN)).unwrap();
    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(rustls_cfg).unwrap();
    let client_cfg = quinn::ClientConfig::new(Arc::new(quic_crypto));

    let mut attacker_tasks = Vec::with_capacity(16);
    for _ in 0..16 {
        let cfg = client_cfg.clone();
        attacker_tasks.push(tokio::spawn(async move {
            let mut ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            ep.set_default_client_config(cfg);
            let conn = ep.connect(addr, "127.0.0.1").unwrap().await.unwrap();
            (ep, conn)
        }));
    }
    let mut stalled_conns = Vec::with_capacity(16);
    for t in attacker_tasks {
        stalled_conns.push(t.await.unwrap());
    }
    // Give accept_direct a brief moment to ingest all 16 stalled connections into pending.
    tokio::time::sleep(Duration::from_millis(30)).await;

    // 17th legitimate peer must complete connect + send(token) + accept_direct in < 1s!
    let t0 = Instant::now();
    let accepted = tokio::time::timeout(Duration::from_secs(1), async {
        let legit = QuicDirectMedia::connect(addr, "127.0.0.1", Some(sha), false)
            .await
            .unwrap();
        legit.send(&token).await.unwrap();
        let direct = accept_task.await.unwrap().unwrap();
        (legit, direct)
    })
    .await
    .expect("17th legitimate peer starved > 1s behind 16 Slowloris connections");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "expected legitimate peer upgrade < 1s under 16-conn Slowloris flood, took {elapsed:?}"
    );

    let (legit, direct) = accepted;
    direct.send(b"hello-17th-legit").await.unwrap();
    assert_eq!(
        legit.recv().await.unwrap(),
        TransportMessage::WireRecord(Bytes::from_static(b"hello-17th-legit"))
    );

    direct.close().await;
    legit.close().await;
    listener.close();
    drop(stalled_conns);
}

#[tokio::test]
async fn auto_transport_hedged_client_uses_distinct_conn_id_without_poisoning_relay_pair() {
    use std::sync::Mutex as StdMutex;
    use futures_util::{SinkExt, StreamExt};

    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let (qep, qaddr) = build_quinn_server(&cert, None);

    let observed_quic_cids: Arc<StdMutex<Vec<u64>>> = Arc::new(StdMutex::new(Vec::new()));
    let observed_wss_cids: Arc<StdMutex<Vec<u64>>> = Arc::new(StdMutex::new(Vec::new()));
    let q_cids = Arc::clone(&observed_quic_cids);
    let (quic_dropped_tx, quic_dropped_rx) = oneshot::channel::<()>();
    let quic_dropped_tx = Arc::new(StdMutex::new(Some(quic_dropped_tx)));

    let q_srv = tokio::spawn(async move {
        while let Some(inc) = qep.accept().await {
            let q_cids = Arc::clone(&q_cids);
            let quic_dropped_tx = Arc::clone(&quic_dropped_tx);
            tokio::spawn(async move {
                let Ok(conn) = inc.await else { return; };
                if let Ok((mut send, mut recv)) = conn.accept_bi().await {
                    let pkt = read_rp_from_quic(&mut recv).await;
                    q_cids.lock().unwrap().push(pkt.payload.conn_id);
                    // Delay the initial "RR" reply past `quic_fallback_budget_ms` (200ms) so
                    // AutoTransport hedges WSS at 40ms and abandons QUIC at hard_cutoff (120ms).
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(450)) => {
                            let rr1 = RelayReply {
                                status: RelayStatus::RegisteredWaiting,
                                reason: "wait".into(),
                            }
                            .encode()
                            .unwrap();
                            let _ = send.write_all(&rr1).await;
                            let _ = conn.closed().await;
                        }
                        _ = conn.closed() => {}
                    }
                    if let Some(tx) = quic_dropped_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                }
            });
        }
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wss_addr = listener.local_addr().unwrap();
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let w_cids = Arc::clone(&observed_wss_cids);
    let q_cids_check = Arc::clone(&observed_quic_cids);
    tokio::spawn(async move {
        let acceptor = TlsAcceptor::from(tls_cfg);
        loop {
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() { break; }
                }
                accepted = listener.accept() => {
                    let Ok((tcp, _)) = accepted else { break; };
                    let acc = acceptor.clone();
                    let w_cids = Arc::clone(&w_cids);
                    let q_cids_check = Arc::clone(&q_cids_check);
                    tokio::spawn(async move {
                        let Ok(tls_s) = acc.accept(tcp).await else { return; };
                        let Ok(mut ws) = tokio_tungstenite::accept_async(tls_s).await else { return; };
                        let Some(Ok(Message::Binary(first))) = ws.next().await else { return; };
                        let pkt = RelayRegisterPacket::decode(&first).unwrap();
                        w_cids.lock().unwrap().push(pkt.payload.conn_id);

                        // Simulate RelayHub `owns_paired_conn`: if Role::Client collided with
                        // an active QUIC conn_id, poison the pair as RelayHub would.
                        let collided = pkt.role == Role::Client
                            && q_cids_check
                                .lock()
                                .unwrap()
                                .contains(&pkt.payload.conn_id);
                        if collided {
                            let rr_wait = RelayReply {
                                status: RelayStatus::RegisteredWaiting,
                                reason: "collided".into(),
                            }
                            .encode()
                            .unwrap();
                            let _ = ws.send(Message::Binary(rr_wait.into())).await;
                            let rr_disc = RelayReply {
                                status: RelayStatus::PeerDisconnected,
                                reason: "poisoned pair".into(),
                            }
                            .encode()
                            .unwrap();
                            let _ = ws.send(Message::Binary(rr_disc.into())).await;
                            return;
                        }

                        let rr_paired = RelayReply {
                            status: RelayStatus::PeerPaired,
                            reason: "paired-cleanly".into(),
                        }
                        .encode()
                        .unwrap();
                        let _ = ws.send(Message::Binary(rr_paired.into())).await;
                        while let Some(Ok(Message::Binary(b))) = ws.next().await {
                            let _ = ws.send(Message::Binary(b)).await;
                        }
                    });
                }
            }
        }
    });

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: Some(qaddr.to_string()),
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };

    // 1. Role::Client hedged fallback uses a fresh distinct non-zero conn_id != 4242.
    let cache = NetworkRouteCache::new(Duration::from_secs(600));
    let mut cfg = TransportConnectConfig::new(Role::Client, "r-hedge-cid", 4242, endpoint.clone());
    cfg.mode = TransportMode::Auto;
    cfg.quic_hedge_delay_ms = 40;
    cfg.quic_hard_cutoff_ms = 120;
    cfg.quic_fallback_budget_ms = 200;

    let tr = AutoTransport::connect(cfg, &cache).await.unwrap();
    assert_eq!(tr.kind(), TransportKind::Wss);
    let _ = tokio::time::timeout(Duration::from_secs(2), quic_dropped_rx)
        .await
        .expect("expected abandoned QUIC connection to close");

    let q_seen = observed_quic_cids.lock().unwrap().clone();
    let w_seen = observed_wss_cids.lock().unwrap().clone();
    assert_eq!(q_seen, vec![4242]);
    assert_eq!(w_seen.len(), 1);
    assert_ne!(w_seen[0], 0);
    assert_ne!(w_seen[0], 4242);
    assert_eq!(tr.conn_id(), w_seen[0]);

    // Verify WSS relay pair remains completely healthy (not poisoned by QUIC drop).
    tr.send(Channel::Control, b"still-healthy-after-quic-drop")
        .await
        .unwrap();
    assert_eq!(
        tr.recv(Channel::Control).await.unwrap(),
        TransportMessage::WireRecord(Bytes::from_static(b"still-healthy-after-quic-drop"))
    );
    tr.close().await.unwrap();

    // 2. Role::Host with standby conn_id = 0 preserves conn_id = 0 on hedged WSS fallback.
    let bh_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let bh_addr = bh_sock.local_addr().unwrap();
    let host_ep = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: Some(bh_addr.to_string()),
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let mut host_cfg = TransportConnectConfig::new(Role::Host, "r-hedge-host", 0, host_ep);
    host_cfg.mode = TransportMode::Auto;
    host_cfg.quic_hedge_delay_ms = 40;
    host_cfg.quic_hard_cutoff_ms = 120;
    host_cfg.quic_fallback_budget_ms = 200;
    let host_tr = AutoTransport::connect(host_cfg, &NetworkRouteCache::default())
        .await
        .unwrap();
    assert_eq!(host_tr.kind(), TransportKind::Wss);
    assert_eq!(host_tr.conn_id(), 0);
    assert_eq!(observed_wss_cids.lock().unwrap().last().copied(), Some(0));
    host_tr.close().await.unwrap();

    drop(bh_sock);
    q_srv.abort();
    let _ = shutdown_tx.send(true);
}

#[tokio::test]
async fn quic_close_does_not_deadlock_under_stalled_media_send() {
    let cert = generate_test_cert();
    let (qep, qaddr) = build_quinn_server(&cert, Some(1024));
    let (server_hold_tx, server_hold_rx) = oneshot::channel::<()>();

    let srv = tokio::spawn(async move {
        let Some(inc) = qep.accept().await else {
            return;
        };
        let conn = inc.await.unwrap();
        let mut holds = Vec::new();
        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
            let pkt = read_rp_from_quic(&mut recv).await;
            match pkt.channel {
                Channel::Control => {
                    let rr = RelayReply {
                        status: RelayStatus::PeerPaired,
                        reason: "paired".into(),
                    }
                    .encode()
                    .unwrap();
                    let _ = send.write_all(&rr).await;
                    holds.push((send, recv));
                }
                Channel::Media => {
                    let rr = RelayReply {
                        status: RelayStatus::MediaBound,
                        reason: "bound".into(),
                    }
                    .encode()
                    .unwrap();
                    let _ = send.write_all(&rr).await;
                    // Deliberately never read from Media recv so stream flow-control window saturates.
                    holds.push((send, recv));
                    break;
                }
            }
        }
        let _ = server_hold_rx.await;
        drop(holds);
    });

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}", qaddr.port()),
        quic_addr: Some(qaddr.to_string()),
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let qt = Arc::new(
        QuicTransport::connect_control(TransportConnectConfig::new(
            Role::Host,
            "r-quic-close-deadlock",
            1,
            endpoint,
        ))
        .await
        .unwrap(),
    );
    qt.open_media().await.unwrap();

    let qt_send = Arc::clone(&qt);
    let (stalled_tx, stalled_rx) = oneshot::channel::<()>();
    let send_task = tokio::spawn(async move {
        let payload = vec![0x77u8; 64 * 1024];
        let mut stalled_tx = Some(stalled_tx);
        loop {
            let fut = qt_send.send(Channel::Media, &payload);
            tokio::pin!(fut);
            let res = tokio::select! {
                r = &mut fut => r,
                _ = tokio::time::sleep(Duration::from_millis(80)) => {
                    if let Some(tx) = stalled_tx.take() {
                        let _ = tx.send(());
                    }
                    fut.await
                }
            };
            if res.is_err() {
                break;
            }
        }
    });

    tokio::time::timeout(Duration::from_secs(3), stalled_rx)
        .await
        .expect("Media send should hit flow-control backpressure")
        .unwrap();

    let t0 = Instant::now();
    tokio::time::timeout(Duration::from_secs(1), qt.close())
        .await
        .expect("QuicTransport::close() must complete < 1s under stalled Media send")
        .unwrap();
    assert!(t0.elapsed() < Duration::from_secs(1));

    tokio::time::timeout(Duration::from_secs(1), send_task)
        .await
        .expect("stalled send task must exit promptly on close")
        .unwrap();

    let _ = server_hold_tx.send(());
    srv.abort();
}

#[tokio::test]
async fn wss_close_does_not_deadlock_under_stalled_media_send() {
    use futures_util::{SinkExt, StreamExt};

    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wss_addr = listener.local_addr().unwrap();
    let (release_tx, release_rx) = oneshot::channel::<()>();

    let srv = tokio::spawn(async move {
        let acceptor = TlsAcceptor::from(tls_cfg);
        let mut held = Vec::new();
        let release_rx = release_rx;
        tokio::pin!(release_rx);
        for _ in 0..2 {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let tls = acceptor.accept(tcp).await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tls).await.unwrap();
            let Some(Ok(Message::Binary(first))) = ws.next().await else {
                return;
            };
            let pkt = RelayRegisterPacket::decode(&first).unwrap();
            match pkt.channel {
                Channel::Control => {
                    let rr = RelayReply {
                        status: RelayStatus::PeerPaired,
                        reason: "paired".into(),
                    }
                    .encode()
                    .unwrap();
                    ws.send(Message::Binary(rr.into())).await.unwrap();
                }
                Channel::Media => {
                    let rr = RelayReply {
                        status: RelayStatus::MediaBound,
                        reason: "bound".into(),
                    }
                    .encode()
                    .unwrap();
                    ws.send(Message::Binary(rr.into())).await.unwrap();
                }
            }
            // Never poll ws.next() again so TCP receive window fills completely on Media writes.
            held.push(ws);
        }
        let _ = release_rx.await;
        drop(held);
    });

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let wss = Arc::new(
        WssTransport::connect_control(TransportConnectConfig::new(
            Role::Host,
            "r-wss-close-deadlock",
            1,
            endpoint,
        ))
        .await
        .unwrap(),
    );
    wss.open_media().await.unwrap();

    let wss_send = Arc::clone(&wss);
    let (stalled_tx, stalled_rx) = oneshot::channel::<()>();
    let send_task = tokio::spawn(async move {
        let payload = vec![0x88u8; 256 * 1024];
        let mut stalled_tx = Some(stalled_tx);
        loop {
            let fut = wss_send.send(Channel::Media, &payload);
            tokio::pin!(fut);
            let res = tokio::select! {
                r = &mut fut => r,
                _ = tokio::time::sleep(Duration::from_millis(80)) => {
                    if let Some(tx) = stalled_tx.take() {
                        let _ = tx.send(());
                    }
                    fut.await
                }
            };
            if res.is_err() {
                break;
            }
        }
    });

    tokio::time::timeout(Duration::from_secs(5), stalled_rx)
        .await
        .expect("WSS Media send should saturate loopback TCP send buffer")
        .unwrap();

    let t0 = Instant::now();
    tokio::time::timeout(Duration::from_secs(1), wss.close())
        .await
        .expect("WssTransport::close() must complete < 1s under stalled Media send")
        .unwrap();
    assert!(t0.elapsed() < Duration::from_secs(1));

    tokio::time::timeout(Duration::from_secs(1), send_task)
        .await
        .expect("stalled WSS send task must exit promptly on close")
        .unwrap();

    let _ = release_tx.send(());
    srv.abort();
}

#[tokio::test]
async fn core_transport_rejects_relay_notice_on_media_channel() {
    use futures_util::{SinkExt, StreamExt};

    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let forged_rr = RelayReply {
        status: RelayStatus::ReplacedByNewSession,
        reason: "forged-on-media".into(),
    }
    .encode()
    .unwrap();

    // 1. WSS Media channel rejects RR-prefixed frame.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wss_addr = listener.local_addr().unwrap();
    let forged_wss = forged_rr.clone();
    let wss_srv = tokio::spawn(async move {
        let acc = TlsAcceptor::from(tls_cfg);
        for _ in 0..2 {
            let Ok((tcp, _)) = listener.accept().await else {
                break;
            };
            let acc = acc.clone();
            let forged_wss = forged_wss.clone();
            tokio::spawn(async move {
                let tls = acc.accept(tcp).await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(tls).await.unwrap();
                let Some(Ok(Message::Binary(first))) = ws.next().await else {
                    return;
                };
                let pkt = RelayRegisterPacket::decode(&first).unwrap();
                match pkt.channel {
                    Channel::Control => {
                        let rr = RelayReply {
                            status: RelayStatus::PeerPaired,
                            reason: "ok".into(),
                        }
                        .encode()
                        .unwrap();
                        let _ = ws.send(Message::Binary(rr.into())).await;
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    Channel::Media => {
                        let rr = RelayReply {
                            status: RelayStatus::MediaBound,
                            reason: "bound".into(),
                        }
                        .encode()
                        .unwrap();
                        let _ = ws.send(Message::Binary(rr.into())).await;
                        let _ = ws.send(Message::Binary(forged_wss.into())).await;
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            });
        }
    });

    let wss_ep = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let wss = WssTransport::connect_control(TransportConnectConfig::new(
        Role::Client,
        "r-rr-media-wss",
        1,
        wss_ep,
    ))
    .await
    .unwrap();
    wss.open_media().await.unwrap();
    let wss_err = wss.recv(Channel::Media).await.unwrap_err();
    assert!(
        matches!(wss_err, TransportError::Proto(_)),
        "expected Proto InvalidMagic on Media RR notice, got {wss_err:?}"
    );
    wss.close().await.unwrap();
    wss_srv.abort();

    // 2. QUIC Media channel rejects RR-prefixed frame.
    let (qep, qaddr) = build_quinn_server(&cert, None);
    let forged_quic = forged_rr;
    let q_srv = tokio::spawn(async move {
        let Some(inc) = qep.accept().await else {
            return;
        };
        let conn = inc.await.unwrap();
        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
            let forged_quic = forged_quic.clone();
            tokio::spawn(async move {
                let pkt = read_rp_from_quic(&mut recv).await;
                match pkt.channel {
                    Channel::Control => {
                        let rr = RelayReply {
                            status: RelayStatus::PeerPaired,
                            reason: "ok".into(),
                        }
                        .encode()
                        .unwrap();
                        let _ = send.write_all(&rr).await;
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    Channel::Media => {
                        let rr = RelayReply {
                            status: RelayStatus::MediaBound,
                            reason: "bound".into(),
                        }
                        .encode()
                        .unwrap();
                        let _ = send.write_all(&rr).await;
                        let framed = encode_quic_record(&forged_quic).unwrap();
                        let _ = send.write_all(&framed).await;
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            });
        }
    });

    let quic_ep = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}", qaddr.port()),
        quic_addr: Some(qaddr.to_string()),
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let qt = QuicTransport::connect_control(TransportConnectConfig::new(
        Role::Client,
        "r-rr-media-quic",
        2,
        quic_ep,
    ))
    .await
    .unwrap();
    qt.open_media().await.unwrap();
    let quic_err = qt.recv(Channel::Media).await.unwrap_err();
    assert!(
        matches!(quic_err, TransportError::Proto(_)),
        "expected Proto InvalidMagic on QUIC Media RR notice, got {quic_err:?}"
    );
    qt.close().await.unwrap();
    q_srv.abort();
}

async fn spawn_udp_delay_proxy(
    target: SocketAddr,
    one_way_delay: Duration,
) -> (SocketAddr, watch::Sender<bool>) {
    let front = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let front_addr = front.local_addr().unwrap();
    let (stop_tx, mut stop_rx) = watch::channel(false);

    tokio::spawn(async move {
        let client_addr: Arc<std::sync::Mutex<Option<SocketAddr>>> =
            Arc::new(std::sync::Mutex::new(None));
        let back = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        back.connect(target).await.unwrap();

        let mut f_buf = [0u8; 4096];
        let mut b_buf = [0u8; 4096];
        loop {
            tokio::select! {
                biased;
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() { break; }
                }
                res = front.recv_from(&mut f_buf) => {
                    let Ok((n, src)) = res else { break; };
                    *client_addr.lock().unwrap() = Some(src);
                    let pkt = f_buf[..n].to_vec();
                    let back_c = Arc::clone(&back);
                    tokio::spawn(async move {
                        tokio::time::sleep(one_way_delay).await;
                        let _ = back_c.send(&pkt).await;
                    });
                }
                res = back.recv(&mut b_buf) => {
                    let Ok(n) = res else { break; };
                    let maybe_dst = *client_addr.lock().unwrap();
                    if let Some(dst) = maybe_dst {
                        let pkt = b_buf[..n].to_vec();
                        let front_c = Arc::clone(&front);
                        tokio::spawn(async move {
                            tokio::time::sleep(one_way_delay).await;
                            let _ = front_c.send_to(&pkt, dst).await;
                        });
                    }
                }
            }
        }
    });

    (front_addr, stop_tx)
}

#[tokio::test]
async fn auto_transport_host_hedging_never_prematurely_pairs_and_kicks_pending_client() {
    use relay_server::hub::RelayHub;
    use relay_server::quic::run_quic_listener;
    use relay_server::wss::run_wss_listener;

    let cert = generate_test_cert();
    let mut wss_tls = (*build_server_tls(&cert, vec![b"http/1.1".to_vec()])).clone();
    wss_tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let quic_tls = build_server_tls(&cert, vec![RP_QUIC_ALPN.to_vec()]);
    let quic_crypto = QuicServerConfig::try_from(quic_tls).unwrap();
    let q_ep = quinn::Endpoint::server(
        quinn::ServerConfig::with_crypto(Arc::new(quic_crypto)),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
    )
    .unwrap();
    let real_quic_addr = q_ep.local_addr().unwrap();
    let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wss_addr = tcp_listener.local_addr().unwrap();

    let hub = RelayHub::new("tok-hedge-host".into());
    let (relay_stop_tx, relay_stop_rx) = watch::channel(false);
    let wss_task = tokio::spawn(run_wss_listener(
        tcp_listener,
        Arc::new(wss_tls),
        Arc::clone(&hub),
        "/v1/connect".into(),
        relay_stop_rx.clone(),
    ));
    let quic_task = tokio::spawn(run_quic_listener(
        q_ep,
        Arc::clone(&hub),
        relay_stop_rx,
    ));

    // Part A: 80ms UDP one-way delay (160ms RTT) -> WSS finishes pre-dial first, QUIC finishes
    // before hard_cutoff (350ms), so Host picks QUIC and waiting pending_client MUST NOT get
    // paired-and-kicked by the discarded WSS leg!
    let (proxy_a, proxy_a_stop) =
        spawn_udp_delay_proxy(real_quic_addr, Duration::from_millis(80)).await;
    let ep_a = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: Some(proxy_a.to_string()),
        relay_token: "tok-hedge-host".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };

    let pending_client = WssTransport::connect_control(TransportConnectConfig::new(
        Role::Client,
        "room-host-hedge-a",
        1001,
        ep_a.clone(),
    ))
    .await
    .unwrap();
    assert_eq!(
        pending_client.initial_control_status(),
        RelayStatus::RegisteredWaiting
    );

    let mut host_cfg_a =
        TransportConnectConfig::new(Role::Host, "room-host-hedge-a", 0, ep_a.clone());
    host_cfg_a.mode = TransportMode::Auto;
    host_cfg_a.quic_hedge_delay_ms = 20;
    host_cfg_a.quic_hard_cutoff_ms = 350;
    host_cfg_a.quic_fallback_budget_ms = 450;

    let host_a = AutoTransport::connect(host_cfg_a, &NetworkRouteCache::default())
        .await
        .unwrap();
    assert_eq!(host_a.kind(), TransportKind::Quic);
    assert_eq!(host_a.initial_control_status(), RelayStatus::PeerPaired);

    // pending_client must see exactly ONE PeerPaired and must NOT receive PeerDisconnected!
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), pending_client.recv(Channel::Control))
            .await
            .unwrap()
            .unwrap(),
        TransportMessage::RelayNotice(RelayReply {
            status: RelayStatus::PeerPaired,
            reason: "peer paired".into(),
        })
    );
    host_a.send(Channel::Control, b"hello-from-host-a").await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), pending_client.recv(Channel::Control))
            .await
            .unwrap()
            .unwrap(),
        TransportMessage::WireRecord(Bytes::from_static(b"hello-from-host-a"))
    );
    host_a.close().await.unwrap();
    pending_client.close().await.unwrap();
    let _ = proxy_a_stop.send(true);

    // Part B: 180ms UDP one-way delay (360ms RTT) > hard_cutoff (120ms) -> Host picks WSS at
    // hard_cutoff; late QUIC leg MUST NOT have sent an RP packet to overwrite host_standby or
    // kick pending_client!
    let (proxy_b, proxy_b_stop) =
        spawn_udp_delay_proxy(real_quic_addr, Duration::from_millis(180)).await;
    let ep_b = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: Some(proxy_b.to_string()),
        relay_token: "tok-hedge-host".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };

    let pending_client_b = WssTransport::connect_control(TransportConnectConfig::new(
        Role::Client,
        "room-host-hedge-b",
        2002,
        ep_b.clone(),
    ))
    .await
    .unwrap();
    assert_eq!(
        pending_client_b.initial_control_status(),
        RelayStatus::RegisteredWaiting
    );

    let mut host_cfg_b =
        TransportConnectConfig::new(Role::Host, "room-host-hedge-b", 0, ep_b.clone());
    host_cfg_b.mode = TransportMode::Auto;
    host_cfg_b.quic_hedge_delay_ms = 20;
    host_cfg_b.quic_hard_cutoff_ms = 120;
    host_cfg_b.quic_fallback_budget_ms = 250;

    let host_b = AutoTransport::connect(host_cfg_b, &NetworkRouteCache::default())
        .await
        .unwrap();
    assert_eq!(host_b.kind(), TransportKind::Wss);
    assert_eq!(host_b.initial_control_status(), RelayStatus::PeerPaired);

    // Wait past 180ms*2 so any hypothetical ghost QUIC RP would have arrived, then confirm pair is intact.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(2),
            pending_client_b.recv(Channel::Control)
        )
        .await
        .unwrap()
        .unwrap(),
        TransportMessage::RelayNotice(RelayReply {
            status: RelayStatus::PeerPaired,
            reason: "peer paired".into(),
        })
    );
    host_b.send(Channel::Control, b"hello-from-host-b").await.unwrap();
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(2),
            pending_client_b.recv(Channel::Control)
        )
        .await
        .unwrap()
        .unwrap(),
        TransportMessage::WireRecord(Bytes::from_static(b"hello-from-host-b"))
    );

    host_b.close().await.unwrap();
    pending_client_b.close().await.unwrap();
    let _ = proxy_b_stop.send(true);
    let _ = relay_stop_tx.send(true);
    let _ = wss_task.await;
    let _ = quic_task.await;
}

#[tokio::test]
async fn lan_try_upgrade_fails_fast_and_close_completes_immediately_behind_quic_blackhole() {
    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let (wss_addr, wss_shutdown, _) = spawn_mock_wss_server(
        Some(tls_cfg),
        MockWssConfig {
            expected_token: "tok".into(),
            expected_path: "/v1/connect".into(),
            emit_notice_on_ctrl: None,
            ctrl_echo: true,
            media_echo: true,
        },
    )
    .await;

    // UDP responder answers LAN_PROBE with LAN_PROBE_ACK (<5ms), then ignores all QUIC Initial packets.
    let token = [0x5Au8; 16];
    let (probe_addr, probe_handle) =
        LanProber::spawn_responder("127.0.0.1:0".parse().unwrap(), token)
            .await
            .unwrap();
    let cands = core_proto::LanCandidates {
        addrs: vec![probe_addr.to_string()],
        probe_token: token,
    };

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: true,
        noise_pub: None,
    };

    // Part A: try_lan_upgrade fails fast (<= 2s) when QUIC is blackholed after LanProbeAck.
    let cfg1 = TransportConnectConfig::new(Role::Client, "r-lan-bh-1", 1, endpoint.clone());
    let wss1 = Arc::new(WssTransport::connect_control(cfg1.clone()).await.unwrap());
    let lan1 = LanTransport::from_connect_config(wss1, &cfg1);
    let t0 = Instant::now();
    let res = tokio::time::timeout(Duration::from_millis(2_500), lan1.try_lan_upgrade(cands.clone()))
        .await
        .expect("try_lan_upgrade must time out cleanly <= 2s")
        .unwrap();
    assert_eq!(res, None);
    assert!(
        t0.elapsed() <= Duration::from_secs(2),
        "expected try_lan_upgrade <= 2s, took {:?}",
        t0.elapsed()
    );
    lan1.close().await.unwrap();

    // Part B: Concurrent LanTransport::close() completes < 500ms while try_lan_upgrade is stalled in QUIC dial.
    let cfg2 = TransportConnectConfig::new(Role::Client, "r-lan-bh-2", 2, endpoint);
    let wss2 = Arc::new(WssTransport::connect_control(cfg2.clone()).await.unwrap());
    let lan2 = Arc::new(LanTransport::from_connect_config(wss2, &cfg2));
    let lan2_up = Arc::clone(&lan2);
    let upgrade_task = tokio::spawn(async move { lan2_up.try_lan_upgrade(cands).await });

    tokio::time::sleep(Duration::from_millis(50)).await;
    let t_close = Instant::now();
    tokio::time::timeout(Duration::from_millis(500), lan2.close())
        .await
        .expect("LanTransport::close() must complete < 500ms even during stalled try_lan_upgrade")
        .unwrap();
    assert!(
        t_close.elapsed() < Duration::from_millis(500),
        "close took {:?}",
        t_close.elapsed()
    );

    let up_res = tokio::time::timeout(Duration::from_millis(500), upgrade_task)
        .await
        .expect("in-flight try_lan_upgrade must abort promptly on close")
        .unwrap()
        .unwrap();
    assert_eq!(up_res, None);

    probe_handle.shutdown();
    let _ = wss_shutdown.send(true);
}

#[tokio::test]
async fn quic_connect_control_falls_back_across_addrs_and_times_out_stalled_open_bi() {
    let cert = generate_test_cert();

    // Part A: dead addrs[0] + live addrs[1] falls back cleanly.
    let bh_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let bh_addr = bh_sock.local_addr().unwrap();
    let (qep, qaddr) = build_quinn_server(&cert, None);
    let srv = tokio::spawn(async move {
        if let Some(inc) = qep.accept().await {
            let conn = inc.await.unwrap();
            if let Ok((mut send, mut recv)) = conn.accept_bi().await {
                let _ = read_rp_from_quic(&mut recv).await;
                let rr = RelayReply {
                    status: RelayStatus::PeerPaired,
                    reason: "ok".into(),
                }
                .encode()
                .unwrap();
                let _ = send.write_all(&rr).await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    });

    let ep = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}", qaddr.port()),
        quic_addr: Some(qaddr.to_string()),
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let qt = tokio::time::timeout(
        Duration::from_secs(2),
        QuicTransport::connect_control_with_addrs(
            TransportConnectConfig::new(Role::Client, "r-fallback-addrs", 1, ep),
            vec![bh_addr, qaddr],
        ),
    )
    .await
    .expect("dead addrs[0] + live addrs[1] must succeed quickly")
    .unwrap();
    assert_eq!(qt.kind(), TransportKind::Quic);
    qt.close().await.unwrap();
    srv.abort();
    drop(bh_sock);

    // Part B: Post-handshake stalled open_bi (server max_concurrent_bidi_streams = 0) times out cleanly.
    let tls_cfg = build_server_tls(&cert, vec![RP_QUIC_ALPN.to_vec()]);
    let quic_crypto = QuicServerConfig::try_from(tls_cfg).unwrap();
    let mut server_cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
    let mut tcfg = quinn::TransportConfig::default();
    tcfg.max_concurrent_bidi_streams(0u32.into());
    server_cfg.transport_config(Arc::new(tcfg));
    let stalled_ep = quinn::Endpoint::server(
        server_cfg,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
    )
    .unwrap();
    let stalled_addr = stalled_ep.local_addr().unwrap();
    let stalled_srv = tokio::spawn(async move {
        if let Some(inc) = stalled_ep.accept().await {
            let _conn = inc.await;
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    });

    let stalled_cfg = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}", stalled_addr.port()),
        quic_addr: Some(stalled_addr.to_string()),
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let res = tokio::time::timeout(
        Duration::from_secs(7),
        QuicTransport::connect_control(TransportConnectConfig::new(
            Role::Client,
            "r-stalled-open-bi",
            2,
            stalled_cfg,
        )),
    )
    .await
    .expect("connect_control must time out on stalled open_bi instead of hanging");
    let Err(err) = res else {
        panic!("expected connect_control to fail with quic_open_bi timeout");
    };
    assert!(
        matches!(
            err,
            TransportError::Timeout {
                stage: "quic_open_bi",
                ..
            }
        ),
        "expected quic_open_bi timeout, got {err:?}"
    );
    stalled_srv.abort();
}

#[tokio::test]
async fn auto_transport_host_falls_back_within_budget_on_quic_phase_b_stall() {
    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let (wss_addr, wss_shutdown, _) = spawn_mock_wss_server(
        Some(tls_cfg),
        MockWssConfig {
            expected_token: "tok".into(),
            expected_path: "/v1/connect".into(),
            emit_notice_on_ctrl: None,
            ctrl_echo: true,
            media_echo: false,
        },
    )
    .await;

    // Mock QUIC server accepts TLS handshake + open_bi + reads RP, then holds without replying RR.
    let (qep, qaddr) = build_quinn_server(&cert, None);
    let (q_stop_tx, mut q_stop_rx) = watch::channel(false);
    let q_srv = tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            tokio::select! {
                biased;
                _ = q_stop_rx.changed() => {
                    if *q_stop_rx.borrow() { break; }
                }
                inc = qep.accept() => {
                    let Some(inc) = inc else { break; };
                    if let Ok(conn) = inc.await {
                        if let Ok((send, mut recv)) = conn.accept_bi().await {
                            let _ = read_rp_from_quic(&mut recv).await;
                            // Hold stream open without sending RR to simulate Phase B stall.
                            held.push((conn, send, recv));
                        }
                    }
                }
            }
        }
    });

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: Some(qaddr.to_string()),
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };

    // Case A: Default hedge (350ms) -> QUIC dial_control finishes in Phase 1 (<350ms),
    // enters Phase B (finish_control_registration) and stalls; must still hedge WSS and
    // cut over within <= 1800ms.
    let mut cfg_a = TransportConnectConfig::new(Role::Host, "room-phaseb-a", 0, endpoint.clone());
    cfg_a.mode = TransportMode::Auto;
    let t0 = Instant::now();
    let tr_a = tokio::time::timeout(
        Duration::from_millis(1800),
        AutoTransport::connect(cfg_a, &NetworkRouteCache::default()),
    )
    .await
    .expect("Role::Host AutoTransport must fall back to WSS <= 1800ms on QUIC Phase B stall (Phase 1 entry)")
    .unwrap();
    assert_eq!(tr_a.kind(), TransportKind::Wss);
    assert!(
        t0.elapsed() <= Duration::from_millis(1800),
        "fallback took {:?}",
        t0.elapsed()
    );
    tr_a.close().await.unwrap();

    // Case B: Short hedge (10ms) + UDP delay -> QUIC dial_control finishes in Phase 2,
    // enters Phase B and stalls; must still cut over within <= 800ms.
    let mut cfg_b = TransportConnectConfig::new(Role::Host, "room-phaseb-b", 0, endpoint);
    cfg_b.mode = TransportMode::Auto;
    cfg_b.quic_hedge_delay_ms = 10;
    cfg_b.quic_hard_cutoff_ms = 250;
    cfg_b.quic_fallback_budget_ms = 450;
    let t1 = Instant::now();
    let tr_b = tokio::time::timeout(
        Duration::from_millis(800),
        AutoTransport::connect(cfg_b, &NetworkRouteCache::default()),
    )
    .await
    .expect("Role::Host AutoTransport must fall back to WSS <= 800ms on QUIC Phase B stall (Phase 2 entry)")
    .unwrap();
    assert_eq!(tr_b.kind(), TransportKind::Wss);
    assert!(
        t1.elapsed() <= Duration::from_millis(800),
        "fallback took {:?}",
        t1.elapsed()
    );
    tr_b.close().await.unwrap();

    let _ = q_stop_tx.send(true);
    let _ = wss_shutdown.send(true);
    q_srv.abort();
}

#[tokio::test]
async fn wss_open_media_vs_close_media_race_never_resurrects_media() {
    use futures_util::{SinkExt, StreamExt};

    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wss_addr = listener.local_addr().unwrap();
    let (stop_tx, mut stop_rx) = watch::channel(false);

    let srv = tokio::spawn(async move {
        let acc = TlsAcceptor::from(tls_cfg);
        loop {
            tokio::select! {
                biased;
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() { break; }
                }
                accepted = listener.accept() => {
                    let Ok((tcp, _)) = accepted else { break; };
                    let acc = acc.clone();
                    tokio::spawn(async move {
                        let Ok(tls) = acc.accept(tcp).await else { return; };
                        let Ok(mut ws) = tokio_tungstenite::accept_async(tls).await else { return; };
                        let Some(Ok(Message::Binary(first))) = ws.next().await else { return; };
                        let pkt = RelayRegisterPacket::decode(&first).unwrap();
                        match pkt.channel {
                            Channel::Control => {
                                let rr = RelayReply {
                                    status: RelayStatus::PeerPaired,
                                    reason: "paired".into(),
                                }
                                .encode()
                                .unwrap();
                                let _ = ws.send(Message::Binary(rr.into())).await;
                                while let Some(Ok(_)) = ws.next().await {}
                            }
                            Channel::Media => {
                                tokio::time::sleep(Duration::from_millis(350)).await;
                                let rr = RelayReply {
                                    status: RelayStatus::MediaBound,
                                    reason: "bound".into(),
                                }
                                .encode()
                                .unwrap();
                                let _ = ws.send(Message::Binary(rr.into())).await;
                                while let Some(Ok(_)) = ws.next().await {}
                            }
                        }
                    });
                }
            }
        }
    });

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let wss = Arc::new(
        WssTransport::connect_control(TransportConnectConfig::new(
            Role::Client,
            "r-wss-open-close-race",
            1,
            endpoint,
        ))
        .await
        .unwrap(),
    );

    let wss_open = Arc::clone(&wss);
    let open_task = tokio::spawn(async move { wss_open.open_media().await });
    tokio::time::sleep(Duration::from_millis(40)).await;

    let t_close = Instant::now();
    tokio::time::timeout(Duration::from_millis(250), wss.close_media())
        .await
        .expect("WssTransport::close_media() must cancel in-flight open_media() < 250ms")
        .unwrap();
    assert!(
        t_close.elapsed() < Duration::from_millis(250),
        "close_media took {:?}",
        t_close.elapsed()
    );

    let open_res = tokio::time::timeout(Duration::from_millis(250), open_task)
        .await
        .expect("cancelled WSS open_media() must return promptly")
        .unwrap();
    assert!(
        open_res.is_err(),
        "cancelled open_media() must return Err, got {open_res:?}"
    );
    assert!(
        !wss.is_media_open(),
        "is_media_open() must remain false after close_media()"
    );

    // Wait past the 350ms delayed Media relay reply to confirm media never resurrects.
    tokio::time::sleep(Duration::from_millis(380)).await;
    assert!(!wss.is_media_open());
    assert!(matches!(
        wss.send(Channel::Media, b"should-fail").await,
        Err(TransportError::MediaNotOpen)
    ));

    // Also verify close() cancels an in-flight open_media() and prevents resurrection.
    let wss_open2 = Arc::clone(&wss);
    let open_task2 = tokio::spawn(async move { wss_open2.open_media().await });
    tokio::time::sleep(Duration::from_millis(40)).await;
    tokio::time::timeout(Duration::from_millis(250), wss.close())
        .await
        .expect("WssTransport::close() must cancel in-flight open_media() < 250ms")
        .unwrap();
    let open_res2 = tokio::time::timeout(Duration::from_millis(250), open_task2)
        .await
        .unwrap()
        .unwrap();
    assert!(open_res2.is_err());
    assert!(!wss.is_media_open());

    let _ = stop_tx.send(true);
    srv.abort();
}

#[tokio::test]
async fn quic_open_media_vs_close_media_race_never_resurrects_media() {
    let cert = generate_test_cert();
    let (qep, qaddr) = build_quinn_server(&cert, None);
    let (stop_tx, mut stop_rx) = watch::channel(false);

    let srv = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() { break; }
                }
                inc = qep.accept() => {
                    let Some(inc) = inc else { break; };
                    tokio::spawn(async move {
                        let Ok(conn) = inc.await else { return; };
                        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                            tokio::spawn(async move {
                                let pkt = read_rp_from_quic(&mut recv).await;
                                match pkt.channel {
                                    Channel::Control => {
                                        let rr = RelayReply {
                                            status: RelayStatus::PeerPaired,
                                            reason: "paired".into(),
                                        }
                                        .encode()
                                        .unwrap();
                                        let _ = send.write_all(&rr).await;
                                        tokio::time::sleep(Duration::from_secs(2)).await;
                                    }
                                    Channel::Media => {
                                        tokio::time::sleep(Duration::from_millis(350)).await;
                                        let rr = RelayReply {
                                            status: RelayStatus::MediaBound,
                                            reason: "bound".into(),
                                        }
                                        .encode()
                                        .unwrap();
                                        let _ = send.write_all(&rr).await;
                                        tokio::time::sleep(Duration::from_secs(2)).await;
                                    }
                                }
                            });
                        }
                    });
                }
            }
        }
    });

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}", qaddr.port()),
        quic_addr: Some(qaddr.to_string()),
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let qt = Arc::new(
        QuicTransport::connect_control(TransportConnectConfig::new(
            Role::Client,
            "r-quic-open-close-race",
            1,
            endpoint,
        ))
        .await
        .unwrap(),
    );

    let qt_open = Arc::clone(&qt);
    let open_task = tokio::spawn(async move { qt_open.open_media().await });
    tokio::time::sleep(Duration::from_millis(40)).await;

    let t_close = Instant::now();
    tokio::time::timeout(Duration::from_millis(250), qt.close_media())
        .await
        .expect("QuicTransport::close_media() must cancel in-flight open_media() < 250ms")
        .unwrap();
    assert!(
        t_close.elapsed() < Duration::from_millis(250),
        "close_media took {:?}",
        t_close.elapsed()
    );

    let open_res = tokio::time::timeout(Duration::from_millis(250), open_task)
        .await
        .expect("cancelled QUIC open_media() must return promptly")
        .unwrap();
    assert!(
        open_res.is_err(),
        "cancelled open_media() must return Err, got {open_res:?}"
    );
    assert!(
        !qt.is_media_open(),
        "is_media_open() must remain false after close_media()"
    );

    // Wait past the 350ms delayed Media relay reply to confirm media never resurrects.
    tokio::time::sleep(Duration::from_millis(380)).await;
    assert!(!qt.is_media_open());
    assert!(matches!(
        qt.send(Channel::Media, b"should-fail").await,
        Err(TransportError::MediaNotOpen)
    ));

    // Also verify close() cancels an in-flight open_media() and prevents resurrection.
    let qt_open2 = Arc::clone(&qt);
    let open_task2 = tokio::spawn(async move { qt_open2.open_media().await });
    tokio::time::sleep(Duration::from_millis(40)).await;
    tokio::time::timeout(Duration::from_millis(250), qt.close())
        .await
        .expect("QuicTransport::close() must cancel in-flight open_media() < 250ms")
        .unwrap();
    let open_res2 = tokio::time::timeout(Duration::from_millis(250), open_task2)
        .await
        .unwrap()
        .unwrap();
    assert!(open_res2.is_err());
    assert!(!qt.is_media_open());

    let _ = stop_tx.send(true);
    srv.abort();
}

#[tokio::test]
async fn wss_connect_localhost_ipv4_only_completes_within_budget() {
    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let (wss_addr, wss_shutdown, _) = spawn_mock_wss_server(
        Some(tls_cfg),
        MockWssConfig {
            expected_token: "tok".into(),
            expected_path: "/v1/connect".into(),
            emit_notice_on_ctrl: None,
            ctrl_echo: true,
            media_echo: false,
        },
    )
    .await;

    // 1. wss://localhost:<port> against an IPv4-only 127.0.0.1:<port> listener must complete < 500ms.
    let localhost_ep = RelayEndpointConfig {
        wss_url: format!("wss://localhost:{}/v1/connect", wss_addr.port()),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let t0 = Instant::now();
    let wss_local = tokio::time::timeout(
        Duration::from_millis(500),
        WssTransport::connect_control(TransportConnectConfig::new(
            Role::Client,
            "r-wss-localhost-v4",
            1,
            localhost_ep,
        )),
    )
    .await
    .expect("WssTransport wss://localhost against IPv4-only listener must complete < 500ms")
    .unwrap();
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "wss://localhost took {:?}",
        t0.elapsed()
    );
    wss_local.close().await.unwrap();

    // 2. Explicit dead addrs[0] (unused loopback port) + live addrs[1] must complete < 500ms.
    let dead_probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_probe.local_addr().unwrap();
    drop(dead_probe);

    let explicit_ep = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let t1 = Instant::now();
    let wss_addrs = tokio::time::timeout(
        Duration::from_millis(500),
        WssTransport::connect_control_with_addrs(
            TransportConnectConfig::new(Role::Client, "r-wss-dead-first", 2, explicit_ep),
            vec![dead_addr, wss_addr],
        ),
    )
    .await
    .expect("WssTransport with dead addrs[0] + live addrs[1] must complete < 500ms")
    .unwrap();
    assert!(
        t1.elapsed() < Duration::from_millis(500),
        "connect_control_with_addrs took {:?}",
        t1.elapsed()
    );
    wss_addrs.close().await.unwrap();

    let _ = wss_shutdown.send(true);
}

#[tokio::test]
async fn lan_private_self_signed_and_dual_stream_control_upgrade() {
    use core_transport::is_private_lan_ip;

    // 1. Private LAN IP classification strictly permits RFC1918/ULA/loopback and rejects public/link-local.
    for ok_ip in [
        "127.0.0.1",
        "10.0.0.5",
        "172.16.0.10",
        "192.168.1.10",
        "::1",
        "fd12:3456:789a::1",
    ] {
        assert!(
            is_private_lan_ip(ok_ip.parse().unwrap()),
            "expected {ok_ip} to be private LAN"
        );
    }
    for bad_ip in [
        "8.8.8.8",
        "1.1.1.1",
        "169.254.10.20",
        "0.0.0.0",
        "fe80::1",
        "2606:4700:4700::1111",
    ] {
        assert!(
            !is_private_lan_ip(bad_ip.parse().unwrap()),
            "expected {bad_ip} to be rejected as non-private LAN"
        );
    }

    // 2. Public IP MUST NEVER bypass TLS even when allow_private_self_signed=true.
    let pub_res = QuicDirectMedia::connect_with_options(
        "8.8.8.8:4433".parse().unwrap(),
        "8.8.8.8",
        None,
        true,
        true,
    )
    .await;
    assert!(matches!(
        pub_res,
        Err(TransportError::InsecureNonLocalRejected(_))
    ));

    // 3. End-to-end dual-stream LAN direct upgrade (Media + Control) with ephemeral self-signed
    //    cert and allow_insecure_local=false (matching real public-VPS + home-LAN deployment!).
    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let (wss_addr, wss_shutdown, _) = spawn_mock_wss_server(
        Some(tls_cfg),
        MockWssConfig {
            expected_token: "tok".into(),
            expected_path: "/v1/connect".into(),
            emit_notice_on_ctrl: None,
            ctrl_echo: false,
            media_echo: false,
        },
    )
    .await;

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };

    let mut host_cfg = TransportConnectConfig::new(Role::Host, "r-lan-dual", 1, endpoint.clone());
    host_cfg.lan_listen_addr = Some("127.0.0.1:0".parse().unwrap());
    host_cfg.lan_include_loopback = true;
    host_cfg.lan_allow_private_self_signed = true;
    host_cfg.lan_upgrade_control = true;
    host_cfg.lan_probe_timeout_ms = 600;
    host_cfg.lan_rtt_threshold_ms = 35;
    let host_wss = Arc::new(WssTransport::connect_control(host_cfg.clone()).await.unwrap());
    let host_lan = Arc::new(LanTransport::from_connect_config(host_wss, &host_cfg));

    let mut client_cfg = TransportConnectConfig::new(Role::Client, "r-lan-dual", 1, endpoint);
    client_cfg.lan_allow_private_self_signed = true;
    client_cfg.lan_upgrade_control = true;
    client_cfg.lan_probe_timeout_ms = 600;
    client_cfg.lan_rtt_threshold_ms = 35;
    let client_wss = Arc::new(WssTransport::connect_control(client_cfg.clone()).await.unwrap());
    let client_lan = Arc::new(LanTransport::from_connect_config(client_wss, &client_cfg));

    host_lan.open_media().await.unwrap();
    client_lan.open_media().await.unwrap();

    // Drain initial PeerPaired notice from mock WSS on both sides before upgrading.
    assert!(matches!(
        host_lan.recv(Channel::Control).await.unwrap(),
        TransportMessage::RelayNotice(_)
    ));
    assert!(matches!(
        client_lan.recv(Channel::Control).await.unwrap(),
        TransportMessage::RelayNotice(_)
    ));

    let cands = host_lan
        .local_lan_candidates()
        .expect("Host LanTransport must advertise LanCandidates");
    let upgraded = client_lan.try_lan_upgrade(cands).await.unwrap();
    assert_eq!(upgraded, Some(TransportKind::WssLanDirect));

    for _ in 0..40 {
        if host_lan.kind() == TransportKind::WssLanDirect {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(host_lan.kind(), TransportKind::WssLanDirect);

    // Control traffic now flows DIRECTLY Host <-> Client over LAN QUIC (mock WSS has ctrl_echo=false!).
    client_lan
        .send(Channel::Control, b"direct-touch-event")
        .await
        .unwrap();
    let got_ctrl = tokio::time::timeout(Duration::from_secs(2), host_lan.recv(Channel::Control))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        got_ctrl,
        TransportMessage::WireRecord(Bytes::from_static(b"direct-touch-event"))
    );

    // Media traffic also flows DIRECTLY Host -> Client over LAN QUIC!
    host_lan
        .send(Channel::Media, b"direct-h264-idr")
        .await
        .unwrap();
    let got_media = tokio::time::timeout(Duration::from_secs(2), client_lan.recv(Channel::Media))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        got_media,
        TransportMessage::WireRecord(Bytes::from_static(b"direct-h264-idr"))
    );

    client_lan.close().await.unwrap();
    host_lan.close().await.unwrap();
    let _ = wss_shutdown.send(true);
}

#[test]
fn lan_probe_error_classifier_bind_family_filter_and_route_cache_clear() {
    use core_transport::{
        filter_candidates_for_bind_addr, is_ignorable_udp_probe_error, DefaultTransportConnector,
        TransportConnector,
    };
    use std::io::{Error, ErrorKind};

    for kind in [
        ErrorKind::ConnectionReset,
        ErrorKind::ConnectionRefused,
        ErrorKind::NetworkUnreachable,
        ErrorKind::HostUnreachable,
        ErrorKind::AddrNotAvailable,
        ErrorKind::PermissionDenied,
        ErrorKind::WouldBlock,
    ] {
        assert!(
            is_ignorable_udp_probe_error(&Error::new(kind, "transient")),
            "expected {kind:?} to be ignorable"
        );
    }
    assert!(!is_ignorable_udp_probe_error(&Error::new(
        ErrorKind::InvalidInput,
        "fatal"
    )));

    let mixed = vec![
        "192.168.1.10:5000".to_owned(),
        "[fe80::1]:5000".to_owned(),
        "[fd00::2]:5000".to_owned(),
        "10.0.0.5:5000".to_owned(),
        "not-an-addr".to_owned(),
    ];
    let v4_filtered =
        filter_candidates_for_bind_addr(mixed.clone(), "0.0.0.0:5000".parse().unwrap());
    assert_eq!(
        v4_filtered,
        vec!["192.168.1.10:5000".to_owned(), "10.0.0.5:5000".to_owned()]
    );
    let v6_filtered = filter_candidates_for_bind_addr(mixed, "[::]:5000".parse().unwrap());
    assert_eq!(v6_filtered.len(), 4);

    // DefaultTransportConnector::clear_route_cache clears cached PreferWss routes.
    let cache = Arc::new(NetworkRouteCache::new(Duration::from_secs(600)));
    let key = RouteCacheKey {
        wss_url: "wss://relay.example.com:443/v1/connect".into(),
        quic_addr: Some("1.2.3.4:443".into()),
    };
    let now = Instant::now();
    cache.record_quic_blocked(&key, now);
    assert!(cache.should_skip_quic(&key, now));
    let connector = DefaultTransportConnector::new(Arc::clone(&cache));
    connector.clear_route_cache();
    assert!(!cache.should_skip_quic(&key, now));
}

#[tokio::test]
async fn lan_direct_listener_v4_only_and_lan_transport_drop_cleanup() {
    let listener = LanDirectListener::bind("127.0.0.1:0".parse().unwrap(), true, None).unwrap();
    let cands = listener.candidates();
    assert!(!cands.addrs.is_empty());
    for addr in &cands.addrs {
        let sa: SocketAddr = addr.parse().unwrap();
        assert!(sa.is_ipv4(), "IPv4-only listener must not advertise IPv6: {addr}");
    }
    let bound_addr = listener.local_addr();
    // Dropping listener without calling close() must release cleanly via Drop.
    drop(listener);

    // Dropping LanTransport without calling close() must cancel/abort its accept_task.
    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let (wss_addr, wss_shutdown, _) = spawn_mock_wss_server(
        Some(tls_cfg),
        MockWssConfig {
            expected_token: "tok-drop".into(),
            expected_path: "/v1/connect".into(),
            emit_notice_on_ctrl: None,
            ctrl_echo: false,
            media_echo: false,
        },
    )
    .await;
    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: None,
        relay_token: "tok-drop".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let mut host_cfg = TransportConnectConfig::new(Role::Host, "r-drop", 7, endpoint);
    host_cfg.lan_listen_addr = Some("127.0.0.1:0".parse().unwrap());
    host_cfg.lan_include_loopback = true;
    host_cfg.lan_allow_private_self_signed = true;
    let host_wss = Arc::new(WssTransport::connect_control(host_cfg.clone()).await.unwrap());
    let host_lan = LanTransport::from_connect_config(host_wss, &host_cfg);
    host_lan.open_media().await.unwrap();
    let _lan_cands = host_lan.local_lan_candidates().unwrap();
    drop(host_lan);
    tokio::time::sleep(Duration::from_millis(30)).await;
    let _rebind = UdpSocket::bind(SocketAddr::new(bound_addr.ip(), 0)).await.unwrap();
    let _ = wss_shutdown.send(true);
}

#[tokio::test]
async fn lan_transport_ctrl_commit_preserves_inflight_wss_drains_stale_media_and_notifies_kind() {
    use core_transport::{SendMetrics, StallMetrics, StallTracker};
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Mutex as AsyncMutex;

    struct InMemRelaySide {
        ctrl_tx: mpsc::Sender<TransportMessage>,
        ctrl_rx: AsyncMutex<mpsc::Receiver<TransportMessage>>,
        media_tx: mpsc::Sender<TransportMessage>,
        media_rx: AsyncMutex<mpsc::Receiver<TransportMessage>>,
        media_open: AtomicBool,
        closed: AtomicBool,
        stall: StallTracker,
    }

    #[async_trait::async_trait]
    impl Transport for InMemRelaySide {
        fn kind(&self) -> TransportKind {
            TransportKind::Wss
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
        async fn send(&self, ch: Channel, record: &[u8]) -> Result<SendMetrics, TransportError> {
            if self.closed.load(Ordering::Acquire) {
                return Err(TransportError::Closed);
            }
            let msg = TransportMessage::WireRecord(Bytes::copy_from_slice(record));
            let tx = match ch {
                Channel::Control => &self.ctrl_tx,
                Channel::Media => &self.media_tx,
            };
            tx.send(msg).await.map_err(|_| TransportError::Closed)?;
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

    let (h2c_ctrl_tx, h2c_ctrl_rx) = mpsc::channel(32);
    let (c2h_ctrl_tx, c2h_ctrl_rx) = mpsc::channel(32);
    let (h2c_media_tx, h2c_media_rx) = mpsc::channel(32);
    let (c2h_media_tx, c2h_media_rx) = mpsc::channel(32);

    let host_inner = Arc::new(InMemRelaySide {
        ctrl_tx: h2c_ctrl_tx.clone(),
        ctrl_rx: AsyncMutex::new(c2h_ctrl_rx),
        media_tx: h2c_media_tx.clone(),
        media_rx: AsyncMutex::new(c2h_media_rx),
        media_open: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        stall: StallTracker::default(),
    });
    let client_inner = Arc::new(InMemRelaySide {
        ctrl_tx: c2h_ctrl_tx.clone(),
        ctrl_rx: AsyncMutex::new(h2c_ctrl_rx),
        media_tx: c2h_media_tx,
        media_rx: AsyncMutex::new(h2c_media_rx),
        media_open: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        stall: StallTracker::default(),
    });

    let ep = RelayEndpointConfig {
        wss_url: "wss://127.0.0.1:443/v1/connect".into(),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };
    let mut h_cfg = TransportConnectConfig::new(Role::Host, "r-commit", 1, ep.clone());
    h_cfg.lan_listen_addr = Some("127.0.0.1:0".parse().unwrap());
    h_cfg.lan_include_loopback = true;
    h_cfg.lan_allow_private_self_signed = true;
    h_cfg.lan_upgrade_control = true;
    let host_lan = Arc::new(LanTransport::from_connect_config(host_inner, &h_cfg));

    let mut c_cfg = TransportConnectConfig::new(Role::Client, "r-commit", 1, ep);
    c_cfg.lan_allow_private_self_signed = true;
    c_cfg.lan_upgrade_control = true;
    let client_lan = Arc::new(LanTransport::from_connect_config(client_inner, &c_cfg));

    host_lan.open_media().await.unwrap();
    client_lan.open_media().await.unwrap();

    // Start waiting for kind change on Host before Client upgrades.
    let h_watch = Arc::clone(&host_lan);
    let h_kind_task =
        tokio::spawn(async move { h_watch.wait_kind_change(TransportKind::Wss).await });

    let cands = host_lan.local_lan_candidates().unwrap();
    let upgraded = client_lan.try_lan_upgrade(cands).await.unwrap();
    assert_eq!(upgraded, Some(TransportKind::WssLanDirect));

    let new_host_kind = tokio::time::timeout(Duration::from_secs(2), h_kind_task)
        .await
        .expect("Host wait_kind_change must wake immediately on LAN accept")
        .unwrap();
    assert_eq!(new_host_kind, TransportKind::WssLanDirect);

    // 1. Before Client sends any direct control record, inject an in-flight WSS MouseButton(UP)
    //    toward Host -> uncommitted Host MUST deliver it instead of dropping it!
    c2h_ctrl_tx
        .send(TransportMessage::WireRecord(Bytes::from_static(
            b"inflight-mouse-up",
        )))
        .await
        .unwrap();
    let got_inflight = tokio::time::timeout(Duration::from_secs(2), host_lan.recv(Channel::Control))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        got_inflight,
        TransportMessage::WireRecord(Bytes::from_static(b"inflight-mouse-up"))
    );

    // 2. Host -> Client control before Client commits still flows via WSS without loss.
    host_lan
        .send(Channel::Control, b"host-before-commit")
        .await
        .unwrap();
    let got_h_pre = tokio::time::timeout(Duration::from_secs(2), client_lan.recv(Channel::Control))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        got_h_pre,
        TransportMessage::WireRecord(Bytes::from_static(b"host-before-commit"))
    );

    // 3. Stale pre-upgrade relay media queued on inner WSS is drained while direct LAN is active.
    h2c_media_tx
        .send(TransportMessage::WireRecord(Bytes::from_static(
            b"stale-pre-upgrade-media",
        )))
        .await
        .unwrap();
    let c_media = Arc::clone(&client_lan);
    let recv_task = tokio::spawn(async move { c_media.recv(Channel::Media).await });
    tokio::time::sleep(Duration::from_millis(25)).await;
    host_lan
        .send(Channel::Media, b"fresh-direct-media")
        .await
        .unwrap();
    let got_media = tokio::time::timeout(Duration::from_secs(2), recv_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        got_media,
        TransportMessage::WireRecord(Bytes::from_static(b"fresh-direct-media"))
    );

    // 4. Client sends first direct Stream 1 record -> Host commits both rx & tx to Stream 1.
    client_lan
        .send(Channel::Control, b"client-commit-ctrl")
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), host_lan.recv(Channel::Control))
            .await
            .unwrap()
            .unwrap(),
        TransportMessage::WireRecord(Bytes::from_static(b"client-commit-ctrl"))
    );
    host_lan
        .send(Channel::Control, b"host-post-commit-direct")
        .await
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), client_lan.recv(Channel::Control))
            .await
            .unwrap()
            .unwrap(),
        TransportMessage::WireRecord(Bytes::from_static(b"host-post-commit-direct"))
    );

    client_lan.close().await.unwrap();
    host_lan.close().await.unwrap();
}

#[tokio::test]
async fn relay_server_shared_quic_port_stun_reflection_and_quic_coexistence() {
    let dir = std::env::temp_dir().join(format!(
        "rp_stun_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg_path = dir.join("relay.toml");
    let cfg = relay_server::cli::run_init(&relay_server::cli::InitArgs {
        out: cfg_path.clone(),
        listen: "127.0.0.1:0".parse().unwrap(),
        quic_listen: Some("127.0.0.1:0".parse().unwrap()),
        admin_listen: Some("127.0.0.1:0".parse().unwrap()),
        public_host: Some("127.0.0.1".into()),
        san: vec![],
        allow_insecure_local: false,
        force: true,
        udp_only: false,
    })
    .unwrap();
    let running = relay_server::cli::start_relay_server(cfg.clone(), Some(cfg_path))
        .await
        .unwrap();

    // 1. LanDirectListener discovers its exact bound UDP SocketAddr via relay-server's shared QUIC port.
    let listener = Arc::new(
        LanDirectListener::bind("127.0.0.1:0".parse().unwrap(), true, None).unwrap(),
    );
    let observed = listener
        .discover_stun(&running.quic_addr.to_string(), Duration::from_millis(800))
        .await
        .expect("relay-server must reflect STUN probe on shared QUIC UDP port");
    assert_eq!(observed, listener.local_addr());

    let p2p_cands = listener.candidates_with_p2p();
    assert_eq!(
        core_transport::extract_cert_pin(&p2p_cands.addrs),
        Some(listener.cert_sha256())
    );
    assert!(
        p2p_cands.addrs.iter().any(|a| a == &observed.to_string()),
        "p2p candidates must include STUN-reflected addr: {:?}",
        p2p_cands.addrs
    );

    // 2. Simultaneously, normal QUIC relay registration still succeeds on the exact same UDP port!
    let mut endpoint = RelayEndpointConfig::from_uri(&cfg.to_cfg_uri().unwrap()).unwrap();
    endpoint.wss_url = format!("wss://127.0.0.1:{}/v1/connect", running.wss_addr.port());
    endpoint.quic_addr = Some(running.quic_addr.to_string());
    let host_cfg = TransportConnectConfig::new(Role::Host, "stun-coexist", 0, endpoint);
    let host_quic = QuicTransport::connect_control(host_cfg).await.unwrap();
    assert_eq!(host_quic.kind(), TransportKind::Quic);

    host_quic.close().await.unwrap();
    listener.close();
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn p2p_cert_pin_mismatch_rejected_and_valid_pin_upgrades() {
    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let (wss_addr, wss_shutdown, _) = spawn_mock_wss_server(
        Some(tls_cfg),
        MockWssConfig {
            expected_token: "tok-pin".into(),
            expected_path: "/v1/connect".into(),
            emit_notice_on_ctrl: None,
            ctrl_echo: false,
            media_echo: false,
        },
    )
    .await;

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: None,
        relay_token: "tok-pin".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let client_cfg = TransportConnectConfig::new(Role::Client, "r-pin", 7, endpoint);
    let client_inner = Arc::new(WssTransport::connect_control(client_cfg).await.unwrap());

    let listener = Arc::new(
        LanDirectListener::bind("127.0.0.1:0".parse().unwrap(), true, None).unwrap(),
    );
    let accept_listener = Arc::clone(&listener);
    let accept_task = tokio::spawn(async move { accept_listener.accept_direct().await });

    // Strict client: allow_insecure_local = false, allow_private_self_signed = false.
    let client_lan = LanTransport::with_config(
        client_inner,
        core_transport::LanUpgradeConfig {
            probe_timeout: Duration::from_millis(400),
            rtt_threshold: Duration::from_millis(100),
            tls_sha256: None,
            allow_insecure_local: false,
            allow_private_self_signed: false,
            upgrade_control: false,
            server_name: None,
            local_candidates: None,
            relay_quic_addr: None,
            include_loopback: true,
        },
        None,
    );

    // 1. Tampered cert pin MUST be rejected!
    let mut bad_cands = listener.candidates_with_p2p();
    let bad_pin = core_transport::encode_cert_pin(&[0xEE; 32]);
    if let Some(slot) = bad_cands.addrs.iter_mut().find(|a| a.starts_with("sha256:")) {
        *slot = bad_pin;
    }
    assert_eq!(client_lan.try_lan_upgrade(bad_cands).await.unwrap(), None);

    // 2. Genuine E2EE-delivered cert pin succeeds even with allow_private_self_signed = false!
    let good_cands = listener.candidates_with_p2p();
    let upgraded = client_lan.try_lan_upgrade(good_cands).await.unwrap();
    assert_eq!(upgraded, Some(TransportKind::WssLanDirect));

    let host_direct = tokio::time::timeout(Duration::from_secs(2), accept_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    host_direct.close().await;
    client_lan.close().await.unwrap();
    listener.close();
    let _ = wss_shutdown.send(true);
}

#[tokio::test]
async fn tcp_relay_mode_zero_copy_pipe_and_legacy_wss_fallback() {
    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let hub = relay_server::hub::RelayHub::new("tok-raw-tcp".to_string());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let srv_task = tokio::spawn(relay_server::wss::run_wss_listener(
        listener,
        tls_cfg,
        hub,
        "/v1/connect".to_string(),
        shutdown_rx,
    ));

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", relay_addr.port()),
        quic_addr: None,
        relay_token: "tok-raw-tcp".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };

    let cache = NetworkRouteCache::default();
    let mut host_cfg = TransportConnectConfig::new(Role::Host, "room-rt-e2e", 0, endpoint.clone());
    host_cfg.mode = TransportMode::TcpRelay;
    let host = AutoTransport::connect(host_cfg, &cache).await.unwrap();
    assert_eq!(host.kind(), TransportKind::TcpRelay);
    assert_eq!(host.initial_control_status(), RelayStatus::RegisteredWaiting);

    let mut client_cfg =
        TransportConnectConfig::new(Role::Client, "room-rt-e2e", 777, endpoint.clone());
    client_cfg.mode = TransportMode::TcpRelay;
    let client = AutoTransport::connect(client_cfg, &cache).await.unwrap();
    assert_eq!(client.kind(), TransportKind::TcpRelay);
    assert_eq!(client.initial_control_status(), RelayStatus::PeerPaired);

    let host_notice = host.recv(Channel::Control).await.unwrap();
    assert!(matches!(
        host_notice,
        TransportMessage::RelayNotice(r) if r.status == RelayStatus::PeerPaired
    ));

    // Control record roundtrip
    client.send(Channel::Control, b"ctrl-ping-raw").await.unwrap();
    assert_eq!(
        host.recv(Channel::Control).await.unwrap(),
        TransportMessage::WireRecord(Bytes::from_static(b"ctrl-ping-raw"))
    );

    // Media zero-copy pipe: burst 32 x 16 KiB frames Host -> Client
    host.open_media().await.unwrap();
    client.open_media().await.unwrap();

    let payload = vec![0xA5u8; 16 * 1024];
    for i in 0..32u8 {
        let mut frame = payload.clone();
        frame[0] = i;
        host.send(Channel::Media, &frame).await.unwrap();
    }
    for i in 0..32u8 {
        match client.recv(Channel::Media).await.unwrap() {
            TransportMessage::WireRecord(b) => {
                assert_eq!(b.len(), 16 * 1024);
                assert_eq!(b[0], i);
            }
            other => panic!("unexpected media message: {other:?}"),
        }
    }

    host.close().await.unwrap();
    client.close().await.unwrap();
    let _ = shutdown_tx.send(true);
    let _ = srv_task.await;

    // Legacy WSS-only server (no RPT1 support) -> TransportMode::TcpRelay falls back to Wss!
    let legacy_cert = generate_test_cert();
    let legacy_tls = build_server_tls(&legacy_cert, vec![]);
    let (legacy_addr, legacy_shutdown, _) = spawn_mock_wss_server(
        Some(legacy_tls),
        MockWssConfig {
            expected_token: "tok".into(),
            expected_path: "/v1/connect".into(),
            emit_notice_on_ctrl: None,
            ctrl_echo: false,
            media_echo: false,
        },
    )
    .await;
    let legacy_ep = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", legacy_addr.port()),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: Some(legacy_cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let mut legacy_cfg = TransportConnectConfig::new(Role::Client, "r-legacy", 9, legacy_ep);
    legacy_cfg.mode = TransportMode::TcpRelay;
    let legacy_tr = AutoTransport::connect(legacy_cfg, &cache).await.unwrap();
    assert_eq!(legacy_tr.kind(), TransportKind::Wss);
    legacy_tr.close().await.unwrap();
    let _ = legacy_shutdown.send(true);
}

#[test]
fn network_route_cache_isolates_tcp_relay_fallback_from_auto_quic() {
    let cache = NetworkRouteCache::with_ttls(Duration::from_secs(600), Duration::from_secs(60));
    let key = RouteCacheKey {
        wss_url: "wss://relay.example:8443/v1/connect".into(),
        quic_addr: Some("203.0.113.10:8444".into()),
    };
    let t0 = Instant::now();

    // 1. TcpRelay fallback sets prefer_wss_for_tcp_until (60s) and surfaces reason,
    //    NEVER poisoning Auto mode's should_skip_quic!
    cache.record_raw_tcp_fallback(&key, "timeout:raw_tcp_control_handshake(8000ms)", t0);
    assert!(cache.should_skip_raw_tcp(&key, t0 + Duration::from_secs(30)));
    assert_eq!(
        cache.last_raw_tcp_fallback_reason(&key).as_deref(),
        Some("timeout:raw_tcp_control_handshake(8000ms)")
    );
    assert!(
        !cache.should_skip_quic(&key, t0 + Duration::from_secs(1)),
        "TcpRelay fallback must NEVER poison Auto mode QUIC route cache"
    );

    // 2. After 60s TTL expires, TcpRelay probes RawTcp again; Auto QUIC remains unaffected.
    assert!(!cache.should_skip_raw_tcp(&key, t0 + Duration::from_secs(61)));
    assert!(cache.is_empty());

    // 3. Conversely, record_quic_blocked does NOT set should_skip_raw_tcp, and record_raw_tcp_ok
    //    only clears TcpRelay fallback without erasing prefer_wss_until.
    cache.record_quic_blocked(&key, t0);
    cache.record_raw_tcp_fallback(&key, "io_error:ConnectionReset", t0);
    assert!(cache.should_skip_quic(&key, t0 + Duration::from_secs(10)));
    assert!(cache.should_skip_raw_tcp(&key, t0 + Duration::from_secs(10)));
    cache.record_raw_tcp_ok(&key);
    assert!(!cache.should_skip_raw_tcp(&key, t0 + Duration::from_secs(10)));
    assert!(cache.should_skip_quic(&key, t0 + Duration::from_secs(10)));
}

#[tokio::test]
async fn raw_tcp_slow_cold_handshake_over_4s_succeeds_and_legacy_vs_upgraded_keepalive() {
    use core_proto::{
        RawTcpChallenge, RawTcpRegisterPacket, RawTcpServerProof, RAW_TCP_MAGIC,
        RAW_TCP_REGISTER_HEADER_LEN,
    };
    use core_transport::RawTcpTransport;
    use tokio::io::AsyncReadExt;

    // 1. Authenticated RPT1 server with 4.3s cold handshake stall (> old 4s limit, < new 8s limit)
    //    and NO `rpt-ka=1` tag in RelayReply.reason.
    let legacy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let legacy_addr = legacy_listener.local_addr().unwrap();
    let (legacy_ka_seen_tx, legacy_ka_seen_rx) = oneshot::channel::<bool>();
    let legacy_srv = tokio::spawn(async move {
        let (mut tcp, peer) = legacy_listener.accept().await.unwrap();
        let mut magic = [0u8; 4];
        tcp.read_exact(&mut magic).await.unwrap();
        assert_eq!(magic, RAW_TCP_MAGIC);
        // Simulate 4.3s cold dual-proxy handshake stall before replying RPN1.
        tokio::time::sleep(Duration::from_millis(4_300)).await;
        let nonce = [0x11u8; 16];
        let chal = RawTcpChallenge {
            nonce,
            reflected_addr: Some(peer),
        };
        tcp.write_all(&chal.encode()).await.unwrap();

        let mut hdr = [0u8; RAW_TCP_REGISTER_HEADER_LEN];
        tcp.read_exact(&mut hdr).await.unwrap();
        let room_len = u16::from_be_bytes([hdr[63], hdr[64]]) as usize;
        let mut full = hdr.to_vec();
        let mut rbuf = vec![0u8; room_len];
        tcp.read_exact(&mut rbuf).await.unwrap();
        full.extend_from_slice(&rbuf);
        let pkt = RawTcpRegisterPacket::decode(&full).unwrap();
        assert!(pkt.verify_mac("tok-slow", &nonce));

        // Reply WITHOUT `rpt-ka=1`, authenticated with `RPS1` server proof.
        let rr = RelayReply {
            status: RelayStatus::RegisteredWaiting,
            reason: "host standby registered".to_string(),
        };
        let proof = RawTcpServerProof::new_signed(
            "tok-slow",
            &nonce,
            &pkt.client_nonce,
            pkt.role,
            pkt.channel,
            pkt.conn_id,
            &pkt.room_id,
            &rr,
        );
        let mut reply_and_proof = rr.encode().unwrap();
        reply_and_proof.extend_from_slice(&proof.encode());
        tcp.write_all(&reply_and_proof).await.unwrap();

        // Wait briefly for a normal record; MUST NOT receive [0,0,0,0] keepalive!
        let mut len_buf = [0u8; 4];
        tcp.read_exact(&mut len_buf).await.unwrap();
        let saw_zero_ka = len_buf == [0, 0, 0, 0];
        let _ = legacy_ka_seen_tx.send(saw_zero_ka);
        let rlen = u32::from_be_bytes(len_buf) as usize;
        if rlen > 0 {
            let mut body = vec![0u8; rlen];
            tcp.read_exact(&mut body).await.unwrap();
            assert_eq!(body, b"after-no-op-ka");
        }
    });

    let legacy_ep = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", legacy_addr.port()),
        quic_addr: None,
        relay_token: "tok-slow".into(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };
    let raw_legacy = RawTcpTransport::connect_control(TransportConnectConfig::new(
        Role::Host,
        "room-slow-legacy",
        0,
        legacy_ep,
    ))
    .await
    .expect("RawTcpTransport must survive >4s cold handshake with 8s timeout");
    assert!(!raw_legacy.supports_keepalive());
    raw_legacy.send_keepalive().await.unwrap();
    raw_legacy
        .send(Channel::Control, b"after-no-op-ka")
        .await
        .unwrap();
    assert!(!legacy_ka_seen_rx.await.unwrap());
    raw_legacy.close().await.unwrap();
    legacy_srv.await.unwrap();

    // 2. Upgraded relay-server advertises `rpt-ka=1` -> RawTcpTransport sends [0,0,0,0] keepalive,
    //    and relay-server swallows it on Channel::Control before forwarding to peer!
    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let hub = relay_server::hub::RelayHub::new("tok-ka-up".to_string());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let srv_task = tokio::spawn(relay_server::wss::run_wss_listener(
        listener,
        tls_cfg,
        Arc::clone(&hub),
        "/v1/connect".to_string(),
        shutdown_rx,
    ));

    let ep = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", relay_addr.port()),
        quic_addr: None,
        relay_token: "tok-ka-up".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let host_raw = RawTcpTransport::connect_control(TransportConnectConfig::new(
        Role::Host,
        "room-ka-up",
        0,
        ep.clone(),
    ))
    .await
    .unwrap();
    assert!(host_raw.supports_keepalive());
    // Send keepalive while waiting in standby AND after pairing
    host_raw.send_keepalive().await.unwrap();

    let client_raw = RawTcpTransport::connect_control(TransportConnectConfig::new(
        Role::Client,
        "room-ka-up",
        101,
        ep,
    ))
    .await
    .unwrap();
    assert!(client_raw.supports_keepalive());

    // Host receives PeerPaired, sends keepalive + real control record; client must receive ONLY real record.
    assert!(matches!(
        host_raw.recv(Channel::Control).await.unwrap(),
        TransportMessage::RelayNotice(r) if r.status == RelayStatus::PeerPaired
    ));
    host_raw.send_keepalive().await.unwrap();
    host_raw.send(Channel::Control, b"real-ctrl-after-ka").await.unwrap();
    assert_eq!(
        client_raw.recv(Channel::Control).await.unwrap(),
        TransportMessage::WireRecord(Bytes::from_static(b"real-ctrl-after-ka"))
    );
    assert_eq!(
        hub.stats().bytes_relayed,
        b"real-ctrl-after-ka".len() as u64,
        "0-byte keepalive must not pollute bytes_relayed or forward to peer"
    );

    host_raw.close().await.unwrap();
    client_raw.close().await.unwrap();
    let _ = shutdown_tx.send(true);
    let _ = srv_task.await;
}

#[tokio::test]
async fn lan_fakeip_filtering_multi_probe_rtt_and_stun_socket_recovery_on_failed_dial() {
    use core_transport::lan::is_fakeip_or_tun_ip;
    use core_transport::traits::{DEFAULT_P2P_PROBE_TIMEOUT_MS, DEFAULT_P2P_RTT_THRESHOLD_MS};

    // 1. FakeIP 198.18.0.0/15 & IPv4-mapped FakeIP filtered from local candidates.
    assert!(is_fakeip_or_tun_ip("198.18.0.1".parse().unwrap()));
    assert!(is_fakeip_or_tun_ip("198.19.255.254".parse().unwrap()));
    assert!(is_fakeip_or_tun_ip("::ffff:198.18.12.34".parse().unwrap()));
    assert!(!is_fakeip_or_tun_ip("192.168.1.50".parse().unwrap()));

    let cands = enumerate_lan_candidates(
        50000,
        &[
            "198.18.0.2".parse().unwrap(),
            "198.19.1.5".parse().unwrap(),
            "192.168.88.10".parse().unwrap(),
        ],
        false,
    );
    assert!(cands.iter().all(|c| !c.starts_with("198.18.") && !c.starts_with("198.19.")));
    assert!(cands.iter().any(|c| c == "192.168.88.10:50000"));

    // 2. TransportConnectConfig::new uses aligned P2P probe defaults.
    let ep = RelayEndpointConfig {
        wss_url: "wss://127.0.0.1:8443/v1/connect".into(),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };
    let tcfg = TransportConnectConfig::new(Role::Client, "r-align", 1, ep.clone());
    assert_eq!(tcfg.lan_probe_timeout_ms, DEFAULT_P2P_PROBE_TIMEOUT_MS);
    assert_eq!(tcfg.lan_rtt_threshold_ms, DEFAULT_P2P_RTT_THRESHOLD_MS);

    // 3. Failed QuicDirectMedia::connect_with_socket must re-bind/preserve client_punch v4 socket
    //    and apply consecutive-failure hysteresis after 2 failures.
    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let (wss_addr, wss_shutdown, _) = spawn_mock_wss_server(
        Some(tls_cfg),
        MockWssConfig {
            expected_token: "tok".into(),
            expected_path: "/v1/connect".into(),
            emit_notice_on_ctrl: None,
            ctrl_echo: false,
            media_echo: false,
        },
    )
    .await;
    let wss_ep = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: None,
        relay_token: "tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let mut cfg = TransportConnectConfig::new(Role::Client, "r-recover", 5, wss_ep);
    cfg.lan_probe_timeout_ms = 500;
    cfg.lan_rtt_threshold_ms = 100;
    let wss = Arc::new(WssTransport::connect_control(cfg.clone()).await.unwrap());
    let lan = LanTransport::from_connect_config(wss, &cfg);
    assert!(lan.has_client_punch_v4_socket().await);

    // Bind a UDP responder that answers LanProbeAck on a non-private loopback? Wait: loopback is
    // private, so test socket recovery across failed QUIC dial (responder ignores QUIC Initial).
    let token = [0x77u8; 16];
    let (probe_addr, probe_handle) =
        LanProber::spawn_responder("127.0.0.1:0".parse().unwrap(), token)
            .await
            .unwrap();
    // Force taking & restoring punch socket by also including a non-private RFC 5737 candidate
    // alongside the responder.
    let bad_cands = core_proto::LanCandidates {
        addrs: vec!["203.0.113.1:4433".into(), probe_addr.to_string()],
        probe_token: token,
    };
    assert_eq!(lan.try_lan_upgrade(bad_cands.clone()).await.unwrap(), None);
    assert!(
        lan.has_client_punch_v4_socket().await,
        "client_punch v4 socket MUST be rebound/preserved after failed QuicDirectMedia::connect_with_socket"
    );

    // Second failure trips consecutive-failure hysteresis cooldown for probe_addr (same pin) ->
    // 3rd call skips probe_addr immediately in < 100ms!
    assert_eq!(lan.try_lan_upgrade(bad_cands.clone()).await.unwrap(), None);
    let t_cooled = Instant::now();
    let cooled_cands = core_proto::LanCandidates {
        addrs: vec![probe_addr.to_string()],
        probe_token: token,
    };
    assert_eq!(lan.try_lan_upgrade(cooled_cands).await.unwrap(), None);
    assert!(
        t_cooled.elapsed() < Duration::from_millis(100),
        "cooled-down candidate must be skipped immediately without probing/dialing"
    );

    probe_handle.shutdown();
    lan.close().await.unwrap();
    let _ = wss_shutdown.send(true);
}

#[tokio::test]
async fn sec01_raw_tcp_rejects_spoofed_server_without_valid_rps1_proof() {
    use core_proto::{
        RawTcpChallenge, RawTcpRegisterPacket, RawTcpServerProof, RAW_TCP_MAGIC,
        RAW_TCP_REGISTER_HEADER_LEN,
    };
    use core_transport::RawTcpTransport;
    use tokio::io::AsyncReadExt;

    // Case 1: Spoofed Raw TCP server sends forged RPS1 proof (attacker lacks relay_token).
    let spoof_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let spoof_addr = spoof_listener.local_addr().unwrap();
    let spoof_srv = tokio::spawn(async move {
        for send_bad_proof in [true, false] {
            let (mut tcp, peer) = spoof_listener.accept().await.unwrap();
            let mut magic = [0u8; 4];
            tcp.read_exact(&mut magic).await.unwrap();
            assert_eq!(magic, RAW_TCP_MAGIC);
            let chal = RawTcpChallenge {
                nonce: [0x5Au8; 16],
                reflected_addr: Some(peer),
            };
            tcp.write_all(&chal.encode()).await.unwrap();
            let mut hdr = [0u8; RAW_TCP_REGISTER_HEADER_LEN];
            tcp.read_exact(&mut hdr).await.unwrap();
            let room_len = u16::from_be_bytes([hdr[63], hdr[64]]) as usize;
            let mut full = hdr.to_vec();
            let mut rbuf = vec![0u8; room_len];
            tcp.read_exact(&mut rbuf).await.unwrap();
            full.extend_from_slice(&rbuf);
            let pkt = RawTcpRegisterPacket::decode(&full).unwrap();

            let rr = RelayReply {
                status: RelayStatus::PeerPaired,
                reason: "spoofed peer paired".into(),
            };
            let mut out = rr.encode().unwrap();
            if send_bad_proof {
                let bad_proof = RawTcpServerProof::new_signed(
                    "attacker-wrong-token",
                    &chal.nonce,
                    &pkt.client_nonce,
                    pkt.role,
                    pkt.channel,
                    pkt.conn_id,
                    &pkt.room_id,
                    &rr,
                );
                out.extend_from_slice(&bad_proof.encode());
            }
            let _ = tcp.write_all(&out).await;
            let _ = tcp.shutdown().await;
        }
    });

    let ep = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", spoof_addr.port()),
        quic_addr: None,
        relay_token: "real-secret-token".into(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };

    // Attempt 1: Bad RPS1 MAC -> rejected with InvalidMac!
    let res1 = RawTcpTransport::connect_control(TransportConnectConfig::new(
        Role::Client,
        "room-spoof",
        42,
        ep.clone(),
    ))
    .await;
    assert!(
        matches!(res1, Err(TransportError::Proto(core_proto::ProtoError::InvalidMac))),
        "spoofed Raw TCP server with bad RPS1 proof must be rejected with InvalidMac"
    );

    // Attempt 2: Missing RPS1 (EOF right after RelayReply) -> rejected!
    let res2 = RawTcpTransport::connect_control(TransportConnectConfig::new(
        Role::Client,
        "room-spoof",
        43,
        ep,
    ))
    .await;
    assert!(
        res2.is_err(),
        "spoofed Raw TCP server omitting RPS1 proof must be rejected"
    );
    spoof_srv.await.unwrap();
}

#[tokio::test]
async fn net08_auto_transport_dual_failure_does_not_poison_raw_tcp_fallback_cache() {
    // 1. Bind a local listener that immediately closes sockets so BOTH Raw TCP and WSS fail.
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    let dead_task = tokio::spawn(async move {
        for _ in 0..4 {
            if let Ok((sock, _)) = dead_listener.accept().await {
                drop(sock);
            }
        }
    });

    let cache = Arc::new(NetworkRouteCache::default());
    let ep_dead = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", dead_addr.port()),
        quic_addr: None,
        relay_token: "tok-net08".into(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };
    let mut cfg_dead = TransportConnectConfig::new(Role::Client, "room-net08", 7, ep_dead.clone());
    cfg_dead.mode = TransportMode::TcpRelay;
    let key_dead = RouteCacheKey::from_config(&cfg_dead);
    let res = AutoTransport::connect(cfg_dead, &cache).await;
    assert!(res.is_err());

    assert!(
        !cache.should_skip_raw_tcp(&key_dead, Instant::now()),
        "dual Raw TCP + WSS failure MUST NOT poison the 60s Raw TCP fallback cache"
    );
    dead_task.abort();

    // 2. Contrast with WSS-only server (Raw TCP fails, WSS succeeds) -> MUST record fallback cache!
    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let (wss_addr, wss_shutdown, _) = spawn_mock_wss_server(
        Some(tls_cfg),
        MockWssConfig {
            expected_token: "tok-net08".into(),
            expected_path: "/v1/connect".into(),
            emit_notice_on_ctrl: None,
            ctrl_echo: false,
            media_echo: false,
        },
    )
    .await;
    let ep_wss = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", wss_addr.port()),
        quic_addr: None,
        relay_token: "tok-net08".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let mut cfg_wss = TransportConnectConfig::new(Role::Client, "room-net08-ok", 8, ep_wss.clone());
    cfg_wss.mode = TransportMode::TcpRelay;
    let key_wss = RouteCacheKey::from_config(&cfg_wss);
    let tr = AutoTransport::connect(cfg_wss, &cache)
        .await
        .expect("WSS fallback must succeed against WSS-only server");
    assert_eq!(tr.kind(), TransportKind::Wss);
    assert!(
        cache.should_skip_raw_tcp(&key_wss, Instant::now()),
        "Raw TCP failure followed by WSS success MUST record 60s Raw TCP fallback cache"
    );
    tr.close().await.unwrap();
    let _ = wss_shutdown.send(true);
}

#[tokio::test]
async fn net05_and_net06_lan_reaccept_control_fallback_late_relay_delivery_and_abort_socket_restore()
{
    // Real relay-server WSS hub so Host and Client share a genuine relay Control + Media pipe
    // underneath LanTransport (needed to verify Control fallback + late inner relay delivery).
    let cert = generate_test_cert();
    let tls_cfg = build_server_tls(&cert, vec![]);
    let hub = relay_server::hub::RelayHub::new("tok-net0506".to_string());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let srv_task = tokio::spawn(relay_server::wss::run_wss_listener(
        listener,
        tls_cfg,
        Arc::clone(&hub),
        "/v1/connect".to_string(),
        shutdown_rx,
    ));

    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", relay_addr.port()),
        quic_addr: None,
        relay_token: "tok-net0506".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };

    let mut host_cfg = TransportConnectConfig::new(Role::Host, "r-net0506", 0, endpoint.clone());
    host_cfg.lan_listen_addr = Some("127.0.0.1:0".parse().unwrap());
    host_cfg.lan_include_loopback = true;
    host_cfg.lan_allow_private_self_signed = true;
    host_cfg.lan_upgrade_control = true;
    host_cfg.lan_probe_timeout_ms = 600;
    host_cfg.lan_rtt_threshold_ms = 50;
    let host_wss: Arc<dyn Transport> =
        Arc::new(WssTransport::connect_control(host_cfg.clone()).await.unwrap());
    let host_lan = Arc::new(LanTransport::from_connect_config(
        Arc::clone(&host_wss),
        &host_cfg,
    ));

    let mut client_cfg = TransportConnectConfig::new(Role::Client, "r-net0506", 55, endpoint);
    client_cfg.lan_allow_private_self_signed = true;
    client_cfg.lan_upgrade_control = true;
    client_cfg.lan_probe_timeout_ms = 600;
    client_cfg.lan_rtt_threshold_ms = 50;
    let client_wss: Arc<dyn Transport> = Arc::new(
        WssTransport::connect_control(client_cfg.clone())
            .await
            .unwrap(),
    );
    let client_lan = Arc::new(LanTransport::from_connect_config(
        Arc::clone(&client_wss),
        &client_cfg,
    ));

    // Host receives PeerPaired notice with peer_conn_id=55 and binds Media.
    let notice = host_lan.recv(Channel::Control).await.unwrap();
    if let TransportMessage::RelayNotice(r) = notice {
        assert_eq!(r.status, RelayStatus::PeerPaired);
        assert_eq!(r.peer_conn_id(), Some(55));
        host_lan.set_media_conn_id(55);
    } else {
        panic!("expected PeerPaired notice on Host");
    }
    host_lan.open_media().await.unwrap();
    client_lan.open_media().await.unwrap();

    // 1. First direct upgrade (Media + Control).
    let cands = host_lan.local_lan_candidates().unwrap();
    assert_eq!(
        client_lan.try_lan_upgrade(cands.clone()).await.unwrap(),
        Some(TransportKind::WssLanDirect)
    );
    for _ in 0..50 {
        if host_lan.kind() == TransportKind::WssLanDirect {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(host_lan.kind(), TransportKind::WssLanDirect);

    // 2. NET-06a: Inject a late pre-upgrade Control frame onto the underlying relay WSS pipe
    //    AFTER direct Control is active -> Host's LanTransport::recv(Control) MUST still deliver it!
    client_wss
        .send(Channel::Control, b"late-key-up-via-relay")
        .await
        .unwrap();
    let late_msg = tokio::time::timeout(Duration::from_secs(2), host_lan.recv(Channel::Control))
        .await
        .expect("timed out waiting for late inner relay control record")
        .unwrap();
    assert_eq!(
        late_msg,
        TransportMessage::WireRecord(Bytes::from_static(b"late-key-up-via-relay"))
    );

    // 3. NET-06b: Drop direct QUIC on client side -> Control send/recv MUST seamlessly fall back
    //    to WSS relay without tearing down the session!
    client_lan.revert_to_relay_media().await;
    assert_eq!(client_lan.kind(), TransportKind::Wss);
    client_lan
        .send(Channel::Control, b"post-fallback-ctrl-1")
        .await
        .expect("Control send after direct drop must fall back seamlessly to relay");
    let got_fb = tokio::time::timeout(Duration::from_secs(2), host_lan.recv(Channel::Control))
        .await
        .expect("Host must receive post-fallback relay control frame")
        .unwrap();
    assert_eq!(
        got_fb,
        TransportMessage::WireRecord(Bytes::from_static(b"post-fallback-ctrl-1"))
    );
    // Ensure Host detects direct drop too when sending Control back (reverts seamlessly to WSS).
    for _ in 0..3 {
        host_lan
            .send(Channel::Control, b"host-ctrl-back-after-drop")
            .await
            .expect("Host Control send after direct drop must fall back to relay");
        if host_lan.kind() == TransportKind::Wss {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let got_back = tokio::time::timeout(Duration::from_secs(2), client_lan.recv(Channel::Control))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        got_back,
        TransportMessage::WireRecord(Bytes::from_static(b"host-ctrl-back-after-drop"))
    );

    // 4. NET-05a: Host `accept_task` loops continuously -> a SECOND direct upgrade succeeds!
    assert_eq!(
        client_lan.try_lan_upgrade(cands).await.unwrap(),
        Some(TransportKind::WssLanDirect),
        "Host LanTransport accept_task must accept subsequent direct upgrades after a drop"
    );
    for _ in 0..50 {
        if host_lan.kind() == TransportKind::WssLanDirect {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(host_lan.kind(), TransportKind::WssLanDirect);

    // 5. NET-05b: Aborting an in-flight `try_lan_upgrade` restores the pre-bound punch UDP socket.
    client_lan.revert_to_relay_media().await;
    let token = [0x99u8; 16];
    let (probe_addr, probe_handle) =
        LanProber::spawn_responder("127.0.0.1:0".parse().unwrap(), token)
            .await
            .unwrap();
    let stall_cands = core_proto::LanCandidates {
        addrs: vec!["203.0.113.2:4433".into(), probe_addr.to_string()],
        probe_token: token,
    };
    let client_lan_abort = Arc::clone(&client_lan);
    let upgrade_handle = tokio::spawn(async move {
        let _ = client_lan_abort.try_lan_upgrade(stall_cands).await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    upgrade_handle.abort();
    let _ = upgrade_handle.await;
    assert!(
        client_lan.has_client_punch_v4_socket().await,
        "PunchSocketGuard MUST restore client_punch UDP socket when try_lan_upgrade is aborted"
    );

    probe_handle.shutdown();
    client_lan.close().await.unwrap();
    host_lan.close().await.unwrap();
    let _ = shutdown_tx.send(true);
    let _ = srv_task.await;
}

#[tokio::test]
async fn cancellation_safe_write_guard_and_media_eof_propagation() {
    let cert = generate_test_cert();
    let (cfg, running, relay_sha) = spawn_raw_relay().await;

    // 1. RawTcpTransport: cancel send(Channel::Media) mid-write while peer stops reading ->
    //    write_guard drops write_half so subsequent send returns MediaNotOpen instead of
    //    corrupting partial framing!
    let ep = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", running.wss_addr.port()),
        quic_addr: Some(running.quic_addr.to_string()),
        relay_token: cfg.relay_token.clone(),
        tls_sha256: Some(relay_sha),
        allow_insecure_local: false,
        noise_pub: None,
    };
    let host = core_transport::RawTcpTransport::connect_control(TransportConnectConfig {
        mode: TransportMode::TcpRelay,
        ..TransportConnectConfig::new(Role::Host, "room-cancel-guard", 0, ep.clone())
    })
    .await
    .unwrap();
    let client = core_transport::RawTcpTransport::connect_control(TransportConnectConfig {
        mode: TransportMode::TcpRelay,
        ..TransportConnectConfig::new(Role::Client, "room-cancel-guard", 42, ep.clone())
    })
    .await
    .unwrap();
    host.set_media_conn_id(42);
    tokio::try_join!(host.open_media(), client.open_media()).unwrap();
    assert!(host.is_media_open());
    assert!(client.is_media_open());

    // Build a stalled local TCP server to deterministically suspend `RawTcpTransport::send` mid-write.
    let stalled_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stalled_addr = stalled_listener.local_addr().unwrap();
    let tok = cfg.relay_token.clone();
    let srv = tokio::spawn(async move {
        let (mut s, _) = stalled_listener.accept().await.unwrap();
        let mut magic = [0u8; 4];
        tokio::io::AsyncReadExt::read_exact(&mut s, &mut magic).await.unwrap();
        let server_nonce = [0x33u8; 16];
        let ch = core_proto::RawTcpChallenge {
            nonce: server_nonce,
            reflected_addr: None,
        };
        s.write_all(&ch.encode()).await.unwrap();
        let mut hdr = [0u8; core_proto::RAW_TCP_REGISTER_HEADER_LEN];
        tokio::io::AsyncReadExt::read_exact(&mut s, &mut hdr).await.unwrap();
        let rlen = u16::from_be_bytes([hdr[63], hdr[64]]) as usize;
        let mut full = Vec::with_capacity(hdr.len() + rlen);
        full.extend_from_slice(&hdr);
        let mut rbuf = vec![0u8; rlen];
        tokio::io::AsyncReadExt::read_exact(&mut s, &mut rbuf).await.unwrap();
        full.extend_from_slice(&rbuf);
        let pkt = core_proto::RawTcpRegisterPacket::decode(&full).unwrap();
        let reply = RelayReply {
            status: RelayStatus::PeerPaired,
            reason: "ok".into(),
        };
        let mut out = reply.encode().unwrap();
        out.extend_from_slice(
            &core_proto::RawTcpServerProof::new_signed(
                &tok,
                &server_nonce,
                &pkt.client_nonce,
                pkt.role,
                pkt.channel,
                pkt.conn_id,
                &pkt.room_id,
                &reply,
            )
            .encode(),
        );
        s.write_all(&out).await.unwrap();
        // Intentionally NEVER read from `s` so TCP send buffer fills and `write_all` suspends!
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let stalled_ep = RelayEndpointConfig {
        wss_url: format!("ws://127.0.0.1:{}/v1/connect", stalled_addr.port()),
        quic_addr: None,
        relay_token: cfg.relay_token.clone(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };
    let stalled_tcp = core_transport::RawTcpTransport::connect_control(TransportConnectConfig {
        mode: TransportMode::TcpRelay,
        ..TransportConnectConfig::new(Role::Client, "room-stall", 1, stalled_ep)
    })
    .await
    .unwrap();
    let big_payload = vec![0x77u8; 400_000];
    let mut cancelled_once = false;
    for _ in 0..32 {
        let send_fut = stalled_tcp.send(Channel::Control, &big_payload);
        if tokio::time::timeout(Duration::from_millis(5), send_fut)
            .await
            .is_err()
        {
            cancelled_once = true;
            break;
        }
    }
    assert!(cancelled_once, "expected stalled RawTcp send to suspend and cancel");
    let post_cancel = stalled_tcp.send(Channel::Control, b"must-fail-cleanly").await;
    assert!(
        matches!(post_cancel, Err(TransportError::Closed)),
        "cancelled write MUST poison ctrl write half instead of corrupting framing, got {post_cancel:?}"
    );
    stalled_tcp.close().await.unwrap();
    srv.abort();

    // 2. Media EOF propagation sets is_media_open() == false on RawTcpTransport::recv.
    client.close_media().await.unwrap();
    let mut saw_eof = false;
    for _ in 0..20 {
        if host.recv(Channel::Media).await.is_err() {
            saw_eof = true;
            break;
        }
    }
    assert!(saw_eof);
    assert!(
        !host.is_media_open(),
        "Media EOF/error in recv() must propagate to is_media_open() == false"
    );

    host.close().await.unwrap();
    client.close().await.unwrap();
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;

    // 3. QuicTransport Media EOF propagation sets is_media_open() == false.
    let (q_ep, q_addr) = build_quinn_server(&cert, None);
    let q_srv = tokio::spawn(async move {
        let inc = q_ep.accept().await.unwrap();
        let conn = inc.await.unwrap();
        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
            tokio::spawn(async move {
                let pkt = read_rp_from_quic(&mut recv).await;
                match pkt.channel {
                    Channel::Control => {
                        let rr = RelayReply {
                            status: RelayStatus::PeerPaired,
                            reason: "ok".into(),
                        }
                        .encode()
                        .unwrap();
                        let _ = send.write_all(&rr).await;
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                    Channel::Media => {
                        let rr = RelayReply {
                            status: RelayStatus::MediaBound,
                            reason: "bound".into(),
                        }
                        .encode()
                        .unwrap();
                        let _ = send.write_all(&rr).await;
                        let _ = send.finish();
                    }
                }
            });
        }
    });
    let qt = QuicTransport::connect_control(TransportConnectConfig::new(
        Role::Client,
        "room-q-eof",
        7,
        RelayEndpointConfig {
            wss_url: format!("wss://127.0.0.1:{}", q_addr.port()),
            quic_addr: Some(q_addr.to_string()),
            relay_token: "tok".into(),
            tls_sha256: Some(cert.sha256),
            allow_insecure_local: false,
            noise_pub: None,
        },
    ))
    .await
    .unwrap();
    qt.open_media().await.unwrap();
    assert!(qt.is_media_open());
    assert!(qt.recv(Channel::Media).await.is_err());
    assert!(
        !qt.is_media_open(),
        "QuicTransport Media EOF must clear is_media_open()"
    );
    qt.close().await.unwrap();
    q_srv.abort();
}

async fn spawn_raw_relay(
) -> (
    relay_server::config::RelayConfig,
    relay_server::cli::RunningRelay,
    [u8; 32],
) {
    let dir = tempfile_test_dir("raw-relay");
    let cfg_path = dir.join("relay.toml");
    let cfg = relay_server::cli::run_init(&relay_server::cli::InitArgs {
        out: cfg_path.clone(),
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        quic_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        admin_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        public_host: Some("127.0.0.1".into()),
        san: vec![],
        allow_insecure_local: false,
        force: true,
        udp_only: false,
    })
    .unwrap();
    let sha = cfg.tls_sha256_bytes().unwrap();
    let running = relay_server::cli::start_relay_server(cfg.clone(), Some(cfg_path))
        .await
        .unwrap();
    (cfg, running, sha)
}

fn tempfile_test_dir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let p = std::env::temp_dir().join(format!("rp-tr-{tag}-{}-{nanos}", std::process::id()));
    let _ = std::fs::create_dir_all(&p);
    p
}

#[tokio::test]
async fn p2p_persistent_socket_multi_candidate_failover_and_lazy_relay_media_reopen() {
    use core_transport::DirectPathKind;

    let (_cfg, running, relay_sha) = spawn_raw_relay().await;
    let endpoint = RelayEndpointConfig {
        wss_url: format!("wss://127.0.0.1:{}/v1/connect", running.wss_addr.port()),
        quic_addr: Some(running.quic_addr.to_string()),
        relay_token: _cfg.relay_token.clone(),
        tls_sha256: Some(relay_sha),
        allow_insecure_local: false,
        noise_pub: None,
    };

    let mut host_cfg = TransportConnectConfig::new(Role::Host, "room-p2p-fb", 0, endpoint.clone());
    host_cfg.mode = TransportMode::TcpRelay;
    host_cfg.lan_listen_addr = Some("127.0.0.1:0".parse().unwrap());
    host_cfg.lan_include_loopback = true;
    host_cfg.lan_allow_private_self_signed = true;
    host_cfg.lan_upgrade_control = true;
    host_cfg.lan_probe_timeout_ms = 500;
    host_cfg.lan_rtt_threshold_ms = 50;
    host_cfg.stun_servers.clear();

    let host_inner: Arc<dyn Transport> =
        Arc::new(WssTransport::connect_control(host_cfg.clone()).await.unwrap());
    let host_lan = Arc::new(LanTransport::from_connect_config(
        Arc::clone(&host_inner),
        &host_cfg,
    ));

    let mut client_cfg =
        TransportConnectConfig::new(Role::Client, "room-p2p-fb", 77, endpoint.clone());
    client_cfg.mode = TransportMode::TcpRelay;
    client_cfg.lan_include_loopback = true;
    client_cfg.lan_allow_private_self_signed = true;
    client_cfg.lan_upgrade_control = true;
    client_cfg.lan_probe_timeout_ms = 500;
    client_cfg.lan_rtt_threshold_ms = 50;
    client_cfg.stun_servers.clear();

    let client_inner: Arc<dyn Transport> =
        Arc::new(WssTransport::connect_control(client_cfg.clone()).await.unwrap());
    let client_lan = Arc::new(LanTransport::from_connect_config(
        Arc::clone(&client_inner),
        &client_cfg,
    ));

    // Wait PeerPaired notice on Host and open relay Media on both sides.
    let notice = host_lan.recv(Channel::Control).await.unwrap();
    if let TransportMessage::RelayNotice(r) = notice {
        assert_eq!(r.status, RelayStatus::PeerPaired);
        host_lan.set_media_conn_id(r.peer_conn_id().unwrap());
    } else {
        panic!("expected PeerPaired notice on Host");
    }
    tokio::try_join!(host_lan.open_media(), client_lan.open_media()).unwrap();

    // 1. Capture persistent Client punch UDP port -> fail QUIC dial against a probe-only responder
    //    (blackholed QUIC) and verify UDP port NEVER changes, then succeed on Host's candidates
    //    using the exact same socket/port!
    let initial_v4_port = client_lan
        .client_punch_ports()
        .0
        .expect("client must hold persistent punch v4 port");
    let blackhole_tok = [0x61u8; 16];
    let (bh_addr, bh_handle) =
        LanProber::spawn_responder("127.0.0.1:0".parse().unwrap(), blackhole_tok)
            .await
            .unwrap();
    let failed_cands = core_proto::LanCandidates {
        addrs: vec![bh_addr.to_string()],
        probe_token: blackhole_tok,
    };
    assert_eq!(client_lan.try_lan_upgrade(failed_cands).await.unwrap(), None);
    assert_eq!(
        client_lan.client_punch_ports().0,
        Some(initial_v4_port),
        "client punch UDP port MUST remain identical across failed QUIC dial"
    );
    bh_handle.shutdown();

    // Now upgrade cleanly against real Host listener on the same persistent UDP port.
    let host_cands = host_lan.local_lan_candidates().unwrap();
    assert_eq!(
        client_lan.try_lan_upgrade(host_cands).await.unwrap(),
        Some(TransportKind::WssLanDirect)
    );
    assert_eq!(client_lan.client_punch_ports().0, Some(initial_v4_port));
    assert_eq!(client_lan.direct_path_kind(), DirectPathKind::LanDirect);
    assert!(client_lan.direct_control_active());

    for _ in 0..50 {
        if host_lan.direct_path_kind() == DirectPathKind::LanDirect {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(host_lan.direct_path_kind(), DirectPathKind::LanDirect);

    // 2. Simulate inner relay Media dying while P2P direct is active (`close_media` on inner client)
    //    while Host drains inner relay Media (matching HostSessionManager's active recv loop).
    let host_recv_task = tokio::spawn({
        let h = Arc::clone(&host_lan);
        async move {
            let _ = h.recv(Channel::Media).await;
        }
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    client_inner.close_media().await.unwrap();
    assert!(!client_inner.is_media_open());
    for _ in 0..50 {
        if !host_inner.is_media_open() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !host_inner.is_media_open(),
        "Host drain_inner must observe relay Media close and mark host_inner closed"
    );

    // Reverting P2P -> relay MUST transparently reopen dead inner relay Media on both peers!
    tokio::join!(
        client_lan.revert_direct_to_relay(),
        host_lan.revert_direct_to_relay()
    );
    assert_eq!(client_lan.direct_path_kind(), DirectPathKind::None);
    assert!(!client_lan.direct_control_active());
    assert!(
        client_inner.is_media_open() && host_inner.is_media_open(),
        "revert_direct_to_relay MUST lazily reopen dead inner relay Channel::Media"
    );

    host_lan
        .send(Channel::Media, b"relay-media-recovered-ok")
        .await
        .expect("send(Media) after lazy reopen must succeed");
    let got = tokio::time::timeout(Duration::from_secs(2), client_lan.recv(Channel::Media))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        got,
        TransportMessage::WireRecord(Bytes::from_static(b"relay-media-recovered-ok"))
    );

    host_recv_task.abort();
    client_lan.close().await.unwrap();
    host_lan.close().await.unwrap();
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn lan_transport_revert_to_relay_media_blocks_recv_and_send_until_slow_reopen_completes() {
    use core_transport::SendMetrics;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::Mutex as AsyncMutex;

    struct SlowOpenMockInner {
        media_open: AtomicBool,
        reopen_delay: Duration,
        media_tx: mpsc::UnboundedSender<Bytes>,
        media_rx: AsyncMutex<mpsc::UnboundedReceiver<Bytes>>,
    }

    impl SlowOpenMockInner {
        fn new(reopen_delay: Duration) -> Self {
            let (media_tx, media_rx) = mpsc::unbounded_channel();
            Self {
                media_open: AtomicBool::new(false),
                reopen_delay,
                media_tx,
                media_rx: AsyncMutex::new(media_rx),
            }
        }
    }

    #[async_trait::async_trait]
    impl Transport for SlowOpenMockInner {
        fn kind(&self) -> TransportKind {
            TransportKind::Wss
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
        async fn send(
            &self,
            channel: Channel,
            record: &[u8],
        ) -> Result<SendMetrics, TransportError> {
            if channel == Channel::Media {
                if !self.is_media_open() {
                    return Err(TransportError::MediaNotOpen);
                }
                let _ = self.media_tx.send(Bytes::copy_from_slice(record));
            }
            Ok(SendMetrics { send_stall_ms: 0 })
        }
        async fn recv(&self, channel: Channel) -> Result<TransportMessage, TransportError> {
            if channel == Channel::Control {
                return std::future::pending().await;
            }
            if !self.is_media_open() {
                return Err(TransportError::MediaNotOpen);
            }
            let mut rx = self.media_rx.lock().await;
            match rx.recv().await {
                Some(b) => Ok(TransportMessage::WireRecord(b)),
                None => Err(TransportError::Closed),
            }
        }
        async fn open_media(&self) -> Result<(), TransportError> {
            tokio::time::sleep(self.reopen_delay).await;
            self.media_open.store(true, Ordering::Release);
            Ok(())
        }
        async fn close_media(&self) -> Result<(), TransportError> {
            self.media_open.store(false, Ordering::Release);
            Ok(())
        }
        async fn close(&self) -> Result<(), TransportError> {
            self.media_open.store(false, Ordering::Release);
            Ok(())
        }
        fn stall_metrics(&self, _channel: Channel) -> core_transport::StallMetrics {
            core_transport::StallMetrics::default()
        }
        fn take_media_peak_stall_ms(&self) -> u64 {
            0
        }
    }

    let listener = Arc::new(
        LanDirectListener::bind("127.0.0.1:0".parse().unwrap(), true, None).unwrap(),
    );
    let lst_addr = listener.local_addr();
    let lst_sha = listener.cert_sha256();
    let lst_tok = listener.probe_token();
    let lst_bg = Arc::clone(&listener);
    let accept_task = tokio::spawn(async move { lst_bg.accept_direct().await });

    let direct = QuicDirectMedia::connect(lst_addr, "127.0.0.1", Some(lst_sha), false)
        .await
        .unwrap();
    direct.send(&lst_tok).await.unwrap();
    let host_direct = accept_task.await.unwrap().unwrap();

    let slow_inner = Arc::new(SlowOpenMockInner::new(Duration::from_millis(80)));
    let lan = Arc::new(LanTransport::new(Arc::clone(&slow_inner) as Arc<dyn Transport>));
    lan.upgrade_media(direct).await;
    assert!(!slow_inner.is_media_open());
    assert!(lan.is_lan_direct_active());

    // Start `recv(Channel::Media)` while direct QUIC is active, then trigger `revert_to_relay_media()`
    // concurrently with `send(Channel::Media)` while slow 80ms `open_media()` is mid-flight.
    let lan_rx = Arc::clone(&lan);
    let recv_task = tokio::spawn(async move {
        let mut out = Vec::new();
        for _ in 0..2 {
            let msg = lan_rx.recv(Channel::Media).await?;
            if let TransportMessage::WireRecord(b) = msg {
                out.push(b);
                if out.last().map(|v| v.as_ref()) == Some(b"after-reopen") {
                    break;
                }
            }
        }
        Ok::<_, TransportError>(out)
    });
    tokio::time::sleep(Duration::from_millis(15)).await;

    let lan_revert = Arc::clone(&lan);
    let revert_task = tokio::spawn(async move {
        lan_revert.revert_to_relay_media().await;
    });

    // Wait 15ms so `teardown_direct_without_reopen()` already cleared `direct_media`, while
    // `SlowOpenMockInner::open_media()` still has ~65ms left.
    tokio::time::sleep(Duration::from_millis(15)).await;
    assert!(!lan.is_lan_direct_active());
    assert!(!slow_inner.is_media_open());

    lan.send(Channel::Media, b"after-reopen")
        .await
        .expect("send(Media) mid-reopen MUST wait for reopen instead of failing with MediaNotOpen");
    revert_task.await.unwrap();

    let received = tokio::time::timeout(Duration::from_secs(2), recv_task)
        .await
        .unwrap()
        .unwrap()
        .expect("recv(Media) mid-reopen MUST wait for reopen instead of failing with MediaNotOpen");
    assert_eq!(received.last().unwrap().as_ref(), b"after-reopen");
    assert!(slow_inner.is_media_open());

    // Also verify `close_media()` interrupts a slow 2s reopen promptly instead of hanging!
    host_direct.close().await;
    let slow_cancel_inner = Arc::new(SlowOpenMockInner::new(Duration::from_secs(2)));
    let lan2 = Arc::new(LanTransport::new(
        Arc::clone(&slow_cancel_inner) as Arc<dyn Transport>
    ));
    let lan2_rev = Arc::clone(&lan2);
    let rev2 = tokio::spawn(async move { lan2_rev.revert_to_relay_media().await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let t_close = Instant::now();
    lan2.close_media().await.unwrap();
    rev2.await.unwrap();
    assert!(
        t_close.elapsed() < Duration::from_millis(400),
        "close_media must cancel in-flight open_media promptly, took {:?}",
        t_close.elapsed()
    );

    lan.close().await.unwrap();
    listener.close();
}

#[tokio::test]
async fn quic_happy_eyeballs_multi_addr_skips_0rtt_short_circuit() {
    let cert = generate_test_cert();
    let tls_cfg = {
        let mut cfg = (*build_server_tls(&cert, vec![RP_QUIC_ALPN.to_vec()])).clone();
        cfg.max_early_data_size = u32::MAX;
        cfg.send_half_rtt_data = true;
        Arc::new(cfg)
    };
    let quic_crypto = QuicServerConfig::try_from(tls_cfg).unwrap();
    let server_cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
    let ep = quinn::Endpoint::server(
        server_cfg,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
    )
    .unwrap();
    let live_v4 = ep.local_addr().unwrap();

    let server_task = tokio::spawn(async move {
        while let Some(incoming) = ep.accept().await {
            tokio::spawn(async move {
                let Ok(connecting) = incoming.accept() else {
                    return;
                };
                let Ok(conn) = connecting.await else {
                    return;
                };
                if let Ok((mut send, mut recv)) = conn.accept_bi().await {
                    let mut hdr = [0u8; RELAY_REGISTER_HEADER_LEN];
                    if recv.read_exact(&mut hdr).await.is_err() {
                        return;
                    }
                    let plen = u16::from_be_bytes([hdr[5], hdr[6]]) as usize;
                    let mut body = vec![0u8; plen];
                    if recv.read_exact(&mut body).await.is_err() {
                        return;
                    }
                    let reply = RelayReply {
                        status: RelayStatus::RegisteredWaiting,
                        reason: "ok".into(),
                    };
                    let _ = send.write_all(&reply.encode().unwrap()).await;
                    let _ = conn.closed().await;
                }
            });
        }
    });

    let endpoint_cfg = RelayEndpointConfig {
        wss_url: format!("wss://localhost:{}/v1/connect", live_v4.port()),
        quic_addr: Some(format!("localhost:{}", live_v4.port())),
        relay_token: "happy-eyeballs-tok".into(),
        tls_sha256: Some(cert.sha256),
        allow_insecure_local: false,
        noise_pub: None,
    };

    // 1. Warm TLS 1.3 0-RTT session ticket cache on the live IPv4 endpoint.
    let warm = QuicTransport::connect_control_with_addrs(
        TransportConnectConfig::new(Role::Host, "room-he-warm", 1, endpoint_cfg.clone()),
        vec![live_v4],
    )
    .await
    .expect("warmup QUIC connect succeeds");
    tokio::time::sleep(Duration::from_millis(60)).await;
    warm.close().await.unwrap();

    // 2. Bind and immediately drop a UDP socket on IPv6 loopback to pick an unused port
    //    (simulating an unreachable/blackholed IPv6 candidate ahead of the live IPv4 address).
    let dead_v6 = match std::net::UdpSocket::bind(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0))
    {
        Ok(sock) => {
            let addr = sock.local_addr().unwrap();
            drop(sock);
            addr
        }
        Err(_) => {
            // IPv6-less test box: fall back to an unused IPv4 loopback port.
            let sock = std::net::UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .unwrap();
            let addr = sock.local_addr().unwrap();
            drop(sock);
            addr
        }
    };

    // 3. Multi-addr connect MUST NOT short-circuit on the cached 0-RTT ticket against `dead_v6`,
    //    and MUST seamlessly connect to `live_v4`.
    let raced = QuicTransport::connect_control_with_addrs(
        TransportConnectConfig::new(Role::Host, "room-he-race", 2, endpoint_cfg),
        vec![dead_v6, live_v4],
    )
    .await
    .expect("multi-addr Happy Eyeballs connect must fall over to live_v4 despite cached 0-RTT ticket");
    assert_eq!(raced.connection().remote_address(), live_v4);
    raced.close().await.unwrap();
    server_task.abort();
}

#[tokio::test]
async fn noise_udp_transport_and_directory_0rtt_with_domain_hotswap() {
    use core_proto::FecMode;
    use core_transport::{NoiseUdpDirectoryChannel, NoiseUdpTransport, TransportMode};
    use relay_server::cli::{run_init, start_relay_server, InitArgs};

    let tmp = std::env::temp_dir().join(format!(
        "rp_noise_transport_test_{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&tmp);
    let cfg_path = tmp.join("relay.toml");
    let mut cfg = run_init(&InitArgs {
        out: cfg_path.clone(),
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        quic_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)),
        admin_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        public_host: Some("127.0.0.1".into()),
        san: vec![],
        allow_insecure_local: false,
        force: true,
        udp_only: true,
    })
    .unwrap();
    cfg.geo_policy = relay_server::geo::GeoPolicyMode::AllowAll;
    let running = start_relay_server(cfg.clone(), Some(cfg_path))
        .await
        .unwrap();
    let key_uri = cfg.to_key_uri().unwrap();
    let port = running.quic_addr.port();

    // Build via decoupled `rp-key://v1/...` + address, then hot-swap address via `with_addr`.
    let ep_orig = RelayEndpointConfig::from_key_and_addr(&key_uri, &format!("127.0.0.1:{port}"))
        .unwrap();
    let ep = ep_orig.with_addr(&format!("localhost:{port}")).unwrap();
    assert_eq!(ep.noise_pub, ep_orig.noise_pub);
    assert_eq!(ep.relay_token, ep_orig.relay_token);

    // 1. 0-RTT directory stream announce + 0-RTT list_hosts RPC.
    let ann_req = r#"{"action":"announce_host","room_id":"r-nu","host_name":"PC-NU","host_id_pub_hex":"2222222222222222222222222222222222222222222222222222222222222222","width":1920,"height":1080,"fps":60,"platform":"windows"}"#;
    let (mut ann_ch, ann_rep) =
        NoiseUdpDirectoryChannel::connect_stream_0rtt(&ep, ann_req, Duration::from_secs(3))
            .await
            .unwrap();
    assert!(ann_rep.contains("\"ok\":true"), "got {ann_rep}");

    let list_rep = NoiseUdpDirectoryChannel::request_once_0rtt(
        &ep_orig,
        r#"{"action":"list_hosts"}"#,
        Duration::from_secs(3),
    )
    .await
    .unwrap();
    assert!(list_rep.contains("PC-NU"), "got {list_rep}");
    assert!(list_rep.contains("\"platform\":\"windows\""), "got {list_rep}");

    // 2. Dual-channel NoiseUdpTransport with FecMode::Auto.
    let mut h_cfg = TransportConnectConfig::new(Role::Host, "r-nu-sess", 42, ep_orig.clone());
    h_cfg.mode = TransportMode::NoiseUdp;
    h_cfg.fec_mode = FecMode::Auto;
    let mut c_cfg = TransportConnectConfig::new(Role::Client, "r-nu-sess", 42, ep_orig);
    c_cfg.mode = TransportMode::NoiseUdp;
    c_cfg.fec_mode = FecMode::Auto;

    let host = NoiseUdpTransport::connect_control(h_cfg).await.unwrap();
    assert_eq!(host.initial_control_status(), RelayStatus::RegisteredWaiting);
    let client = NoiseUdpTransport::connect_control(c_cfg).await.unwrap();
    assert_eq!(client.initial_control_status(), RelayStatus::PeerPaired);

    // Control relay round-trip.
    host.send(Channel::Control, b"noise-ctrl-h2c").await.unwrap();
    loop {
        match tokio::time::timeout(Duration::from_secs(2), client.recv(Channel::Control))
            .await
            .unwrap()
            .unwrap()
        {
            TransportMessage::RelayNotice(_) => continue,
            TransportMessage::WireRecord(b) => {
                assert_eq!(b.as_ref(), b"noise-ctrl-h2c");
                break;
            }
        }
    }

    // Open Media + unreliable datagram with adaptive RS-FEC (0% parity clean link).
    let h_open = host.open_media();
    let c_open = client.open_media();
    let (hr, cr) = tokio::join!(h_open, c_open);
    hr.unwrap();
    cr.unwrap();

    let media_payload = vec![0x5Au8; 4096];
    host.send_media_unreliable(&media_payload, false).await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(2), client.recv(Channel::Media))
        .await
        .unwrap()
        .unwrap();
    match got {
        TransportMessage::WireRecord(b) => assert_eq!(b.as_ref(), media_payload.as_slice()),
        other => panic!("expected media WireRecord, got {other:?}"),
    }

    host.close().await.unwrap();
    client.close().await.unwrap();
    ann_ch.close().await;
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn noise_tcp_and_dual_mode_interop_and_fallback_cache() {
    use core_proto::FecMode;
    use core_transport::{
        AutoTransport, NetworkRouteCache, NoiseTcpDirectoryChannel, NoiseTcpTransport,
        NoiseUdpTransport, RouteCacheKey, TransportMode,
    };
    use relay_server::cli::{run_init, start_relay_server, InitArgs};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let tmp = std::env::temp_dir().join(format!(
        "rp_noise_dual_mode_test_{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&tmp);
    let cfg_path = tmp.join("relay.toml");
    let mut cfg = run_init(&InitArgs {
        out: cfg_path.clone(),
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        quic_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)),
        admin_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        public_host: Some("127.0.0.1".into()),
        san: vec![],
        allow_insecure_local: false,
        force: true,
        udp_only: true,
    })
    .unwrap();
    cfg.geo_policy = relay_server::geo::GeoPolicyMode::AllowAll;
    let running = start_relay_server(cfg.clone(), Some(cfg_path))
        .await
        .unwrap();
    let key_uri = cfg.to_key_uri().unwrap();
    let port = running.quic_addr.port();
    assert_eq!(running.wss_addr.port(), port, "TCP and UDP must share port");

    let ep = RelayEndpointConfig::from_key_and_addr(&key_uri, &format!("127.0.0.1:{port}"))
        .unwrap();

    // 1. Unauthorized / bad-mac1 TCP client silently closed with 0 bytes written.
    {
        let mut raw = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let bad = vec![0x10u8; 96];
        raw.write_all(&(bad.len() as u16).to_be_bytes())
            .await
            .unwrap();
        raw.write_all(&bad).await.unwrap();
        let mut out = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(2), raw.read(&mut out))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n, 0, "bad mac1 TCP client must receive 0 bytes");
    }

    // 2. NoiseTcpDirectoryChannel: announce + watch + list_hosts.
    let ann_req = r#"{"action":"announce_host","room_id":"r-nt","host_name":"PC-NT","host_id_pub_hex":"3333333333333333333333333333333333333333333333333333333333333333","width":2560,"height":1600,"fps":60,"platform":"windows"}"#;
    let (mut ann_ch, ann_rep) =
        NoiseTcpDirectoryChannel::connect_stream_0rtt(&ep, ann_req, Duration::from_secs(3))
            .await
            .unwrap();
    assert!(ann_rep.contains("\"ok\":true"), "got {ann_rep}");

    let list_rep = NoiseTcpDirectoryChannel::request_once_0rtt(
        &ep,
        r#"{"action":"list_hosts"}"#,
        Duration::from_secs(3),
    )
    .await
    .unwrap();
    assert!(list_rep.contains("PC-NT"), "got {list_rep}");

    let (mut watch_ch, watch_init) = NoiseTcpDirectoryChannel::connect_stream_0rtt(
        &ep,
        r#"{"action":"watch_directory","preview_quality":"hd"}"#,
        Duration::from_secs(3),
    )
    .await
    .unwrap();
    assert!(watch_init.contains("PC-NT"), "got {watch_init}");
    ann_ch
        .send_text(r#"{"action":"keepalive"}"#)
        .await
        .unwrap();
    let ka_rep = tokio::time::timeout(Duration::from_secs(2), ann_ch.recv_text())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(ka_rep.contains("\"ok\":true"), "got {ka_rep}");

    // 3. AutoTransport dual-mode picks NoiseTcp (`TransportKind::TcpRelay`) when TCP port is open.
    let cache = NetworkRouteCache::default();
    let mut h_cfg = TransportConnectConfig::new(Role::Host, "r-nt-splice", 101, ep.clone());
    h_cfg.mode = TransportMode::Auto;
    let mut c_cfg = TransportConnectConfig::new(Role::Client, "r-nt-splice", 101, ep.clone());
    c_cfg.mode = TransportMode::Auto;
    let host = AutoTransport::connect(h_cfg, &cache).await.unwrap();
    let client = AutoTransport::connect(c_cfg, &cache).await.unwrap();
    assert_eq!(host.kind(), TransportKind::TcpRelay);
    assert_eq!(client.kind(), TransportKind::TcpRelay);

    host.send(Channel::Control, b"nt-ctrl-h2c").await.unwrap();
    loop {
        match tokio::time::timeout(Duration::from_secs(2), client.recv(Channel::Control))
            .await
            .unwrap()
            .unwrap()
        {
            TransportMessage::RelayNotice(_) => continue,
            TransportMessage::WireRecord(b) => {
                assert_eq!(b.as_ref(), b"nt-ctrl-h2c");
                break;
            }
        }
    }
    let (hr, cr) = tokio::join!(host.open_media(), client.open_media());
    hr.unwrap();
    cr.unwrap();
    let payload = vec![0xA5u8; 64 * 1024];
    host.send_media_unreliable(&payload, true).await.unwrap();
    match tokio::time::timeout(Duration::from_secs(2), client.recv(Channel::Media))
        .await
        .unwrap()
        .unwrap()
    {
        TransportMessage::WireRecord(b) => assert_eq!(b.as_ref(), payload.as_slice()),
        other => panic!("expected media WireRecord, got {other:?}"),
    }
    host.close().await.unwrap();
    client.close().await.unwrap();

    // 4. Cross-transport interop: NoiseTcp Host <-> NoiseUdp Client.
    {
        let mut h_cfg = TransportConnectConfig::new(Role::Host, "r-cross-1", 201, ep.clone());
        h_cfg.mode = TransportMode::Auto;
        let mut c_cfg = TransportConnectConfig::new(Role::Client, "r-cross-1", 201, ep.clone());
        c_cfg.mode = TransportMode::NoiseUdp;
        c_cfg.fec_mode = FecMode::Auto;
        let host = NoiseTcpTransport::connect_control(h_cfg).await.unwrap();
        let client = NoiseUdpTransport::connect_control(c_cfg).await.unwrap();
        let (hr, cr) = tokio::join!(host.open_media(), client.open_media());
        hr.unwrap();
        cr.unwrap();
        let data = vec![0x33u8; 8192];
        host.send(Channel::Media, &data).await.unwrap();
        match tokio::time::timeout(Duration::from_secs(2), client.recv(Channel::Media))
            .await
            .unwrap()
            .unwrap()
        {
            TransportMessage::WireRecord(b) => assert_eq!(b.as_ref(), data.as_slice()),
            other => panic!("expected cross media WireRecord h->c, got {other:?}"),
        }
        client.send_media_unreliable(&data, false).await.unwrap();
        match tokio::time::timeout(Duration::from_secs(2), host.recv(Channel::Media))
            .await
            .unwrap()
            .unwrap()
        {
            TransportMessage::WireRecord(b) => assert_eq!(b.as_ref(), data.as_slice()),
            other => panic!("expected cross media WireRecord c->h, got {other:?}"),
        }
        host.close().await.unwrap();
        client.close().await.unwrap();
    }

    // 5. Cross-transport interop: NoiseUdp Host <-> NoiseTcp Client (Host gets no-dgram=1!).
    {
        let mut h_cfg = TransportConnectConfig::new(Role::Host, "r-cross-2", 202, ep.clone());
        h_cfg.mode = TransportMode::NoiseUdp;
        h_cfg.fec_mode = FecMode::Auto;
        let mut c_cfg = TransportConnectConfig::new(Role::Client, "r-cross-2", 202, ep.clone());
        c_cfg.mode = TransportMode::Auto;
        let host = NoiseUdpTransport::connect_control(h_cfg).await.unwrap();
        let client = NoiseTcpTransport::connect_control(c_cfg).await.unwrap();
        // Wait for Host to receive PeerPaired notice carrying no-dgram=1 before open_media.
        match tokio::time::timeout(Duration::from_secs(2), host.recv(Channel::Control))
            .await
            .unwrap()
            .unwrap()
        {
            TransportMessage::RelayNotice(rr) => {
                assert_eq!(rr.status, RelayStatus::PeerPaired);
                assert!(
                    rr.reason.contains(core_proto::NOISE_NO_DGRAM_CAP_TAG),
                    "expected no-dgram=1 tag, got {}",
                    rr.reason
                );
            }
            other => panic!("expected PeerPaired notice, got {other:?}"),
        }
        let (hr, cr) = tokio::join!(host.open_media(), client.open_media());
        hr.unwrap();
        cr.unwrap();
        let data = vec![0x77u8; 8192];
        host.send_media_unreliable(&data, false).await.unwrap();
        match tokio::time::timeout(Duration::from_secs(2), client.recv(Channel::Media))
            .await
            .unwrap()
            .unwrap()
        {
            TransportMessage::WireRecord(b) => assert_eq!(b.as_ref(), data.as_slice()),
            other => panic!("expected cross media WireRecord udp->tcp, got {other:?}"),
        }
        host.close().await.unwrap();
        client.close().await.unwrap();
    }

    // 6. AutoTransport strictly uses NoiseUdp when mode == TransportMode::NoiseUdp.
    {
        let mut h_cfg = TransportConnectConfig::new(Role::Host, "r-udp-only", 301, ep.clone());
        h_cfg.mode = TransportMode::NoiseUdp;
        let host = AutoTransport::connect(h_cfg, &cache).await.unwrap();
        assert_eq!(host.kind(), TransportKind::NoiseUdp);
        host.close().await.unwrap();
    }

    watch_ch.close().await;
    ann_ch.close().await;
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;

    // 7. AutoTransport fallback to NoiseUdp + 60s cache when TCP port is closed (v1.1.2 VPS window).
    {
        let (srv_priv, srv_pub) = cfg.noise_keypair().unwrap();
        let udp_sock = relay_server::noise_udp::bind_noise_udp_socket(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        )
        .unwrap();
        let udp_port = udp_sock.local_addr().unwrap().port();
        let hub = relay_server::hub::RelayHub::with_geo_guard(
            cfg.relay_token.clone(),
            std::sync::Arc::new(relay_server::geo::GeoAccessGuard::default_local()),
        );
        let (stx, srx) = tokio::sync::watch::channel(false);
        let udp_task = tokio::spawn(relay_server::noise_udp::run_noise_udp_listener(
            udp_sock, srv_priv, srv_pub, hub, srx,
        ));
        let udp_ep = RelayEndpointConfig::from_key_and_addr(
            &key_uri,
            &format!("127.0.0.1:{udp_port}"),
        )
        .unwrap();
        let fb_cache = NetworkRouteCache::default();
        let mut fb_cfg = TransportConnectConfig::new(Role::Host, "r-fb", 401, udp_ep);
        fb_cfg.mode = TransportMode::Auto;
        let route_key = RouteCacheKey::from_config(&fb_cfg);
        let t = AutoTransport::connect(fb_cfg, &fb_cache).await.unwrap();
        assert_eq!(t.kind(), TransportKind::NoiseUdp);
        assert!(fb_cache.should_skip_noise_tcp(&route_key, std::time::Instant::now()));
        t.close().await.unwrap();
        let _ = stx.send(true);
        let _ = udp_task.await;
    }

    let _ = std::fs::remove_dir_all(&tmp);
}
