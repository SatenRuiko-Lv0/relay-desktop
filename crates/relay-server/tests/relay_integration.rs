use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use core_proto::{
    decode_quic_record_prefix, encode_quic_record, Channel, RelayEndpointConfig,
    RelayRegisterPacket, RelayRegisterPayload, RelayReply, RelayStatus, Role,
    RELAY_REPLY_HEADER_LEN,
};
use futures_util::{SinkExt, StreamExt};
use relay_server::cert::load_tls_identity;
use relay_server::cli::{
    render_qr_unicode, run_init, run_rotate_token, start_relay_server, InitArgs, RotateTokenArgs,
    RunningRelay,
};
use relay_server::config::RelayConfig;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as RustlsError, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

#[derive(Debug)]
struct PinnedSha256Verifier {
    expected: [u8; 32],
}

impl ServerCertVerifier for PinnedSha256Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let digest: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if digest == self.expected {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(RustlsError::General("tls_sha256 mismatch".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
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

fn build_tls_client_config(sha256: [u8; 32], alpn: Vec<Vec<u8>>) -> Arc<rustls::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedSha256Verifier { expected: sha256 }))
        .with_no_client_auth();
    cfg.alpn_protocols = alpn;
    Arc::new(cfg)
}

async fn spawn_test_relay(dir: &std::path::Path) -> (RelayConfig, RunningRelay, std::path::PathBuf) {
    let cfg_path = dir.join("relay.toml");
    let init_args = InitArgs {
        out: cfg_path.clone(),
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        quic_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        admin_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        public_host: Some("127.0.0.1".to_string()),
        san: vec![],
        allow_insecure_local: false,
        force: true,
        udp_only: false,
    };
    let mut cfg = run_init(&init_args).expect("run_init succeeds");
    let running = start_relay_server(cfg.clone(), Some(cfg_path.clone()))
        .await
        .expect("start_relay_server succeeds");
    cfg.wss_listen = running.wss_addr;
    cfg.quic_listen = running.quic_addr;
    cfg.admin_listen = running.admin_addr;
    cfg.write_atomic(&cfg_path).unwrap();
    (cfg, running, cfg_path)
}

type WssStream = WebSocketStream<tokio_rustls::client::TlsStream<TcpStream>>;

async fn connect_wss_path(addr: SocketAddr, sha256: [u8; 32], path: &str) -> Result<WssStream, String> {
    let tcp = TcpStream::connect(addr)
        .await
        .map_err(|e| format!("tcp connect: {e}"))?;
    let tls_cfg = build_tls_client_config(sha256, vec![]);
    let connector = TlsConnector::from(tls_cfg);
    let server_name = ServerName::try_from("localhost").unwrap();
    let tls = connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| format!("tls connect: {e}"))?;
    let uri = format!("wss://localhost:{}{}", addr.port(), path);
    let (ws, _) = tokio_tungstenite::client_async(uri, tls)
        .await
        .map_err(|e| format!("ws handshake: {e}"))?;
    Ok(ws)
}

async fn wss_register(
    addr: SocketAddr,
    sha256: [u8; 32],
    role: Role,
    channel: Channel,
    room_id: &str,
    relay_token: &str,
    conn_id: u64,
) -> (WssStream, RelayReply) {
    let mut ws = connect_wss_path(addr, sha256, "/v1/connect")
        .await
        .expect("wss connect");
    let pkt = RelayRegisterPacket {
        role,
        channel,
        payload: RelayRegisterPayload {
            room_id: room_id.to_string(),
            relay_token: relay_token.to_string(),
            conn_id,
        },
    };
    ws.send(Message::Binary(pkt.encode().unwrap().into()))
        .await
        .expect("send RP");
    let reply = read_wss_reply(&mut ws).await.expect("initial RR");
    (ws, reply)
}

async fn read_wss_reply(ws: &mut WssStream) -> Option<RelayReply> {
    while let Some(msg) = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .ok()?
    {
        match msg {
            Ok(Message::Binary(b)) => return Some(RelayReply::decode(&b).expect("valid RR")),
            Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => continue,
            _ => return None,
        }
    }
    None
}

async fn read_wss_binary(ws: &mut WssStream) -> Vec<u8> {
    while let Some(msg) = tokio::time::timeout(Duration::from_secs(3), ws.next())
        .await
        .expect("timeout")
    {
        match msg.expect("ws ok") {
            Message::Binary(b) => return b.to_vec(),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected ws message: {other:?}"),
        }
    }
    panic!("unexpected ws EOF");
}

async fn connect_quic(
    addr: SocketAddr,
    sha256: [u8; 32],
    alpn: &[u8],
) -> Result<(quinn::Endpoint, quinn::Connection), String> {
    let tls_cfg = build_tls_client_config(sha256, vec![alpn.to_vec()]);
    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls_cfg)
        .map_err(|e| format!("quic crypto: {e}"))?;
    let client_cfg = quinn::ClientConfig::new(Arc::new(quic_crypto));
    let mut endpoint =
        quinn::Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .map_err(|e| format!("endpoint bind: {e}"))?;
    endpoint.set_default_client_config(client_cfg);
    let conn = endpoint
        .connect(addr, "localhost")
        .map_err(|e| format!("connect start: {e}"))?
        .await
        .map_err(|e| format!("handshake: {e}"))?;
    Ok((endpoint, conn))
}

async fn read_raw_rr(recv: &mut quinn::RecvStream) -> RelayReply {
    let mut hdr = [0u8; RELAY_REPLY_HEADER_LEN];
    recv.read_exact(&mut hdr).await.unwrap();
    let msg_len = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
    let mut full = Vec::with_capacity(RELAY_REPLY_HEADER_LEN + msg_len);
    full.extend_from_slice(&hdr);
    if msg_len > 0 {
        let mut tail = vec![0u8; msg_len];
        recv.read_exact(&mut tail).await.unwrap();
        full.extend_from_slice(&tail);
    }
    RelayReply::decode(&full).unwrap()
}

async fn read_framed_quic_record(recv: &mut quinn::RecvStream) -> Vec<u8> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await.unwrap();
    let len = u32::from_be_bytes(len_buf) as usize;
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await.unwrap();
    let mut combined = Vec::with_capacity(4 + len);
    combined.extend_from_slice(&len_buf);
    combined.extend_from_slice(&buf);
    let (rec, _) = decode_quic_record_prefix(&combined).unwrap();
    rec.to_vec()
}

async fn raw_http_request(addr: SocketAddr, req_str: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(req_str.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).to_string();
    let status_line = text.lines().next().unwrap_or("");
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (code, body)
}

#[test]
fn init_generates_valid_config_cert_fp_and_cfg_uri() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("relay.toml");
    let args = InitArgs {
        out: out.clone(),
        listen: "127.0.0.1:9443".parse().unwrap(),
        quic_listen: None,
        admin_listen: None,
        public_host: Some("relay.local.test".to_string()),
        san: vec!["192.168.10.20".to_string()],
        allow_insecure_local: false,
        force: false,
        udp_only: false,
    };
    let cfg = run_init(&args).unwrap();
    assert_eq!(cfg.quic_listen, "127.0.0.1:9444".parse::<SocketAddr>().unwrap());
    assert_eq!(cfg.admin_listen, "127.0.0.1:9445".parse::<SocketAddr>().unwrap());
    assert_eq!(cfg.relay_token.len(), 64);
    assert_eq!(cfg.admin_secret.len(), 64);
    assert!(dir.path().join("relay.crt").exists());
    assert!(dir.path().join("relay.key").exists());

    // Without --force, second init fails
    assert!(run_init(&args).is_err());

    let (cert_p, key_p) = cfg.resolve_cert_paths(&out);
    let (_, _, sha) = load_tls_identity(&cert_p, &key_p).unwrap();
    assert_eq!(hex::encode(sha), cfg.tls_sha256_hex);

    let uri = cfg.to_cfg_uri().unwrap();
    let parsed = RelayEndpointConfig::from_uri(&uri).unwrap();
    assert_eq!(parsed.wss_url, "wss://relay.local.test:9443/v1/connect");
    assert_eq!(parsed.quic_addr.as_deref(), Some("relay.local.test:9444"));
    assert_eq!(parsed.relay_token, cfg.relay_token);
    assert_eq!(parsed.tls_sha256, Some(sha));

    let qr = render_qr_unicode(&uri).unwrap();
    assert!(!qr.trim().is_empty());
}

#[tokio::test]
async fn wss_rejects_wrong_path_empty_token_and_bad_token() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    // Wrong HTTP path must fail before WS upgrade (404)
    let err = connect_wss_path(running.wss_addr, sha, "/wrong/path")
        .await
        .unwrap_err();
    assert!(err.contains("404") || err.contains("HTTP"), "unexpected err: {err}");

    // WS Text frame rejected with AuthRejected + close
    let mut ws_text = connect_wss_path(running.wss_addr, sha, "/v1/connect")
        .await
        .unwrap();
    ws_text.send(Message::Text("bad".into())).await.unwrap();
    let rep = read_wss_reply(&mut ws_text).await.unwrap();
    assert_eq!(rep.status, RelayStatus::AuthRejected);

    // Empty relay_token rejected immediately
    let (mut ws_empty, rep_empty) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room1",
        "",
        1,
    )
    .await;
    assert_eq!(rep_empty.status, RelayStatus::AuthRejected);
    let closed = ws_empty.next().await;
    assert!(
        matches!(closed, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
        "expected close after AuthRejected, got {closed:?}"
    );

    // Wrong relay_token rejected immediately
    let (_, rep_wrong) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room1",
        "wrong-token",
        2,
    )
    .await;
    assert_eq!(rep_wrong.status, RelayStatus::AuthRejected);

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn wss_dual_channel_pair_and_opaque_forwarding() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    let (mut host_ctrl, h_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-wss",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h_rep.status, RelayStatus::RegisteredWaiting);

    let (mut client_ctrl, c_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-wss",
        &cfg.relay_token,
        10,
    )
    .await;
    assert_eq!(c_rep.status, RelayStatus::PeerPaired);
    assert_eq!(read_wss_reply(&mut host_ctrl).await.unwrap().status, RelayStatus::PeerPaired);

    // Media binding
    let (mut host_media, hm_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Media,
        "room-wss",
        &cfg.relay_token,
        10,
    )
    .await;
    assert_eq!(hm_rep.status, RelayStatus::RegisteredWaiting);

    let (mut client_media, cm_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Media,
        "room-wss",
        &cfg.relay_token,
        10,
    )
    .await;
    assert_eq!(cm_rep.status, RelayStatus::MediaBound);

    // Opaque forwarding on Control & Media (valid Mode B / Mode A ciphertext records; "RR" is reserved for relay notices)
    let ctrl_msg = b"\x01\x00\x00\x00\x00\x00\x00\x01opaque-ctrl-payload".to_vec();
    client_ctrl
        .send(Message::Binary(ctrl_msg.clone().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut host_ctrl).await, ctrl_msg);

    let media_msg = vec![0x01, 0x00, 0x00, 0x00, 0xde, 0xad, 0xbe, 0xef];
    host_media
        .send(Message::Binary(media_msg.clone().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut client_media).await, media_msg);

    // Host drop notifies Client with PeerDisconnected
    drop(host_ctrl);
    let disc = read_wss_reply(&mut client_ctrl).await.unwrap();
    assert_eq!(disc.status, RelayStatus::PeerDisconnected);

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn quic_dual_stream_pair_and_opaque_forwarding() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    // Wrong ALPN rejected
    let bad_alpn = connect_quic(running.quic_addr, sha, b"h3").await;
    assert!(bad_alpn.is_err(), "wrong ALPN must fail");

    let (ep_h, conn_h) = connect_quic(running.quic_addr, sha, b"rp-quic-v1")
        .await
        .unwrap();
    let (ep_c, conn_c) = connect_quic(running.quic_addr, sha, b"rp-quic-v1")
        .await
        .unwrap();

    let (mut h_send, mut h_recv) = conn_h.open_bi().await.unwrap();
    let rp_h = RelayRegisterPacket {
        role: Role::Host,
        channel: Channel::Control,
        payload: RelayRegisterPayload {
            room_id: "room-quic".into(),
            relay_token: cfg.relay_token.clone(),
            conn_id: 0,
        },
    };
    h_send.write_all(&rp_h.encode().unwrap()).await.unwrap();
    assert_eq!(read_raw_rr(&mut h_recv).await.status, RelayStatus::RegisteredWaiting);

    let (mut c_send, mut c_recv) = conn_c.open_bi().await.unwrap();
    let rp_c = RelayRegisterPacket {
        role: Role::Client,
        channel: Channel::Control,
        payload: RelayRegisterPayload {
            room_id: "room-quic".into(),
            relay_token: cfg.relay_token.clone(),
            conn_id: 20,
        },
    };
    c_send.write_all(&rp_c.encode().unwrap()).await.unwrap();
    assert_eq!(read_raw_rr(&mut c_recv).await.status, RelayStatus::PeerPaired);

    let h_notice = RelayReply::decode(&read_framed_quic_record(&mut h_recv).await).unwrap();
    assert_eq!(h_notice.status, RelayStatus::PeerPaired);

    // Media streams
    let (mut hm_send, mut hm_recv) = conn_h.open_bi().await.unwrap();
    hm_send
        .write_all(
            &RelayRegisterPacket {
                role: Role::Host,
                channel: Channel::Media,
                payload: RelayRegisterPayload {
                    room_id: "room-quic".into(),
                    relay_token: cfg.relay_token.clone(),
                    conn_id: 20,
                },
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_raw_rr(&mut hm_recv).await.status, RelayStatus::RegisteredWaiting);

    let (mut cm_send, mut cm_recv) = conn_c.open_bi().await.unwrap();
    cm_send
        .write_all(
            &RelayRegisterPacket {
                role: Role::Client,
                channel: Channel::Media,
                payload: RelayRegisterPayload {
                    room_id: "room-quic".into(),
                    relay_token: cfg.relay_token.clone(),
                    conn_id: 20,
                },
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_raw_rr(&mut cm_recv).await.status, RelayStatus::MediaBound);

    let opaque = vec![0x01, 0xaa, 0xbb, 0xcc, 0xdd];
    hm_send
        .write_all(&encode_quic_record(&opaque).unwrap())
        .await
        .unwrap();
    assert_eq!(read_framed_quic_record(&mut cm_recv).await, opaque);

    conn_h.close(0u32.into(), b"bye");
    let c_disc = RelayReply::decode(&read_framed_quic_record(&mut c_recv).await).unwrap();
    assert_eq!(c_disc.status, RelayStatus::PeerDisconnected);

    ep_h.wait_idle().await;
    conn_c.close(0u32.into(), b"done");
    ep_c.wait_idle().await;
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn cross_stack_wss_host_and_quic_client_interop() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    let (mut host_ctrl, h_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-cross",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h_rep.status, RelayStatus::RegisteredWaiting);

    let (ep_c, conn_c) = connect_quic(running.quic_addr, sha, b"rp-quic-v1")
        .await
        .unwrap();
    let (mut c_send, mut c_recv) = conn_c.open_bi().await.unwrap();
    c_send
        .write_all(
            &RelayRegisterPacket {
                role: Role::Client,
                channel: Channel::Control,
                payload: RelayRegisterPayload {
                    room_id: "room-cross".into(),
                    relay_token: cfg.relay_token.clone(),
                    conn_id: 77,
                },
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_raw_rr(&mut c_recv).await.status, RelayStatus::PeerPaired);
    assert_eq!(read_wss_reply(&mut host_ctrl).await.unwrap().status, RelayStatus::PeerPaired);

    // Media cross-stack: QUIC Client -> WSS Host
    let (mut host_media, _) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Media,
        "room-cross",
        &cfg.relay_token,
        77,
    )
    .await;
    let (mut cm_send, mut cm_recv) = conn_c.open_bi().await.unwrap();
    cm_send
        .write_all(
            &RelayRegisterPacket {
                role: Role::Client,
                channel: Channel::Media,
                payload: RelayRegisterPayload {
                    room_id: "room-cross".into(),
                    relay_token: cfg.relay_token.clone(),
                    conn_id: 77,
                },
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_raw_rr(&mut cm_recv).await.status, RelayStatus::MediaBound);

    let ping = b"wss-to-quic-ctrl".to_vec();
    host_ctrl
        .send(Message::Binary(ping.clone().into()))
        .await
        .unwrap();
    assert_eq!(read_framed_quic_record(&mut c_recv).await, ping);

    let video = b"quic-to-wss-media".to_vec();
    cm_send
        .write_all(&encode_quic_record(&video).unwrap())
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut host_media).await, video);

    conn_c.close(0u32.into(), b"done");
    ep_c.wait_idle().await;
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn safe_exclusive_session_protects_active_pair_and_rejects_orphan_media() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    // Orphan Media without Control context rejected immediately
    let (_, orphan_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Media,
        "nonexistent-room",
        &cfg.relay_token,
        999,
    )
    .await;
    assert_eq!(orphan_rep.status, RelayStatus::AuthRejected);

    let (mut host_ctrl, _) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-excl",
        &cfg.relay_token,
        0,
    )
    .await;
    let (mut c1_ctrl, c1_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-excl",
        &cfg.relay_token,
        1,
    )
    .await;
    assert_eq!(c1_rep.status, RelayStatus::PeerPaired);
    assert_eq!(read_wss_reply(&mut host_ctrl).await.unwrap().status, RelayStatus::PeerPaired);

    // Unverified Client #2 arrives on same room_id -> gets RegisteredWaiting, Client #1 NOT dropped!
    let (mut c2_ctrl, c2_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-excl",
        &cfg.relay_token,
        2,
    )
    .await;
    assert_eq!(c2_rep.status, RelayStatus::RegisteredWaiting);

    // Verify Client #1 <-> Host still forwards cleanly
    let msg1 = b"still-alive-c1".to_vec();
    c1_ctrl
        .send(Message::Binary(msg1.clone().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut host_ctrl).await, msg1);

    // Client #1 disconnects -> Host receives PeerDisconnected, then Client #2 promotes!
    drop(c1_ctrl);
    assert_eq!(
        read_wss_reply(&mut host_ctrl).await.unwrap().status,
        RelayStatus::PeerDisconnected
    );
    assert_eq!(
        read_wss_reply(&mut host_ctrl).await.unwrap().status,
        RelayStatus::PeerPaired
    );
    assert_eq!(
        read_wss_reply(&mut c2_ctrl).await.unwrap().status,
        RelayStatus::PeerPaired
    );

    let msg2 = b"promoted-c2".to_vec();
    c2_ctrl
        .send(Message::Binary(msg2.clone().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut host_ctrl).await, msg2);

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn rotate_token_admin_auth_and_immediate_invalidation() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, cfg_path) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    // /health is 200
    let (code, _) = raw_http_request(
        running.admin_addr,
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(code, 200);

    // Unauthorized rotate-token returns 401
    let (unauth_code, _) = raw_http_request(
        running.admin_addr,
        "POST /admin/rotate-token HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    )
    .await;
    assert_eq!(unauth_code, 401);

    // Connect active session with old token
    let (mut host_ctrl, _) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-rot",
        &cfg.relay_token,
        0,
    )
    .await;
    let (mut client_ctrl, c_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-rot",
        &cfg.relay_token,
        1,
    )
    .await;
    assert_eq!(c_rep.status, RelayStatus::PeerPaired);
    assert_eq!(read_wss_reply(&mut host_ctrl).await.unwrap().status, RelayStatus::PeerPaired);

    // Rotate token via CLI handler without kick_existing
    let old_token = cfg.relay_token.clone();
    let (new_cfg, _, kicked) = run_rotate_token(&RotateTokenArgs {
        config: cfg_path.clone(),
        token: None,
        kick_existing: false,
        admin_url: None,
    })
    .await
    .unwrap();
    assert_eq!(kicked, 0);
    assert_ne!(new_cfg.relay_token, old_token);

    // Old token immediately rejected on new connection
    let (_, old_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-rot-2",
        &old_token,
        2,
    )
    .await;
    assert_eq!(old_rep.status, RelayStatus::AuthRejected);

    // New token succeeds
    let (_, new_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-rot-2",
        &new_cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(new_rep.status, RelayStatus::RegisteredWaiting);

    // Rotate with kick_existing=true kicks active sessions immediately
    let (final_cfg, _, kicked2) = run_rotate_token(&RotateTokenArgs {
        config: cfg_path,
        token: None,
        kick_existing: true,
        admin_url: None,
    })
    .await
    .unwrap();
    assert!(kicked2 >= 2);
    assert_ne!(final_cfg.relay_token, new_cfg.relay_token);

    let kicked_notice = read_wss_reply(&mut client_ctrl).await.unwrap();
    assert_eq!(kicked_notice.status, RelayStatus::ReplacedByNewSession);

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn pending_client_conn_id_collision_does_not_drop_active_media() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    let (mut host_ctrl, _) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-coll",
        &cfg.relay_token,
        0,
    )
    .await;
    let (mut c1_ctrl, c1_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-coll",
        &cfg.relay_token,
        1,
    )
    .await;
    assert_eq!(c1_rep.status, RelayStatus::PeerPaired);
    assert_eq!(
        read_wss_reply(&mut host_ctrl).await.unwrap().status,
        RelayStatus::PeerPaired
    );

    let (mut host_media, hm_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Media,
        "room-coll",
        &cfg.relay_token,
        1,
    )
    .await;
    assert_eq!(hm_rep.status, RelayStatus::RegisteredWaiting);

    let (mut c1_media, cm_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Media,
        "room-coll",
        &cfg.relay_token,
        1,
    )
    .await;
    assert_eq!(cm_rep.status, RelayStatus::MediaBound);

    host_media
        .send(Message::Binary(b"vid-pre".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut c1_media).await, b"vid-pre");

    // Client #2 connects Control with colliding conn_id=1 -> RegisteredWaiting, then disconnects
    let (mut c2_ctrl, c2_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-coll",
        &cfg.relay_token,
        1,
    )
    .await;
    assert_eq!(c2_rep.status, RelayStatus::RegisteredWaiting);
    let _ = c2_ctrl.close(None).await;
    drop(c2_ctrl);
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Active Client #1 Media & Control MUST survive!
    host_media
        .send(Message::Binary(b"vid-1".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut c1_media).await, b"vid-1");

    c1_ctrl
        .send(Message::Binary(b"ctrl-1".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut host_ctrl).await, b"ctrl-1");

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn pending_client_cannot_hijack_host_media_via_wss_or_quic() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    // --- WSS hijack race test ---
    let (mut host_ctrl, _) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-hijack-wss",
        &cfg.relay_token,
        10,
    )
    .await;
    let (_c1_ctrl, c1_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-hijack-wss",
        &cfg.relay_token,
        10,
    )
    .await;
    assert_eq!(c1_rep.status, RelayStatus::PeerPaired);
    assert_eq!(
        read_wss_reply(&mut host_ctrl).await.unwrap().status,
        RelayStatus::PeerPaired
    );

    let (mut host_media, hm_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Media,
        "room-hijack-wss",
        &cfg.relay_token,
        10,
    )
    .await;
    assert_eq!(hm_rep.status, RelayStatus::RegisteredWaiting);

    // Unpaired pending Client3 on distinct conn_id=20 cannot register Media
    let (_c3_ctrl, c3_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-hijack-wss",
        &cfg.relay_token,
        20,
    )
    .await;
    assert_eq!(c3_rep.status, RelayStatus::RegisteredWaiting);
    let (_, c3_m_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Media,
        "room-hijack-wss",
        &cfg.relay_token,
        20,
    )
    .await;
    assert_eq!(c3_m_rep.status, RelayStatus::AuthRejected);

    // Attacker Client2 connects Control(10) (colliding conn_id, queued in pending_clients)
    // and STAYS connected. Legitimate Client1(Media, 10) over WSS MUST NOT be DoS'd by
    // Client2 sitting in pending_clients!
    let (_c2_ctrl, c2_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-hijack-wss",
        &cfg.relay_token,
        10,
    )
    .await;
    assert_eq!(c2_rep.status, RelayStatus::RegisteredWaiting);

    let (mut c1_media, c1_m_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Media,
        "room-hijack-wss",
        &cfg.relay_token,
        10,
    )
    .await;
    assert_eq!(c1_m_rep.status, RelayStatus::MediaBound);
    host_media
        .send(Message::Binary(b"secret-media-frame".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut c1_media).await, b"secret-media-frame");

    // Duplicate Media(10) from Client2 after Client1 bound is also rejected.
    let (_, c2_m_dup_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Media,
        "room-hijack-wss",
        &cfg.relay_token,
        10,
    )
    .await;
    assert_eq!(c2_m_dup_rep.status, RelayStatus::AuthRejected);

    // --- QUIC hijack race test (even while Client2 stays connected) ---
    let (ep_h, conn_h) = connect_quic(running.quic_addr, sha, b"rp-quic-v1")
        .await
        .unwrap();
    let (ep_c1, conn_c1) = connect_quic(running.quic_addr, sha, b"rp-quic-v1")
        .await
        .unwrap();
    let (ep_c2, conn_c2) = connect_quic(running.quic_addr, sha, b"rp-quic-v1")
        .await
        .unwrap();

    let (mut h_s, mut h_r) = conn_h.open_bi().await.unwrap();
    h_s.write_all(
        &RelayRegisterPacket {
            role: Role::Host,
            channel: Channel::Control,
            payload: RelayRegisterPayload {
                room_id: "room-hijack-quic".into(),
                relay_token: cfg.relay_token.clone(),
                conn_id: 10,
            },
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(read_raw_rr(&mut h_r).await.status, RelayStatus::RegisteredWaiting);

    let (mut c1_s, mut c1_r) = conn_c1.open_bi().await.unwrap();
    c1_s.write_all(
        &RelayRegisterPacket {
            role: Role::Client,
            channel: Channel::Control,
            payload: RelayRegisterPayload {
                room_id: "room-hijack-quic".into(),
                relay_token: cfg.relay_token.clone(),
                conn_id: 10,
            },
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(read_raw_rr(&mut c1_r).await.status, RelayStatus::PeerPaired);

    let (mut hm_s, mut hm_r) = conn_h.open_bi().await.unwrap();
    hm_s.write_all(
        &RelayRegisterPacket {
            role: Role::Host,
            channel: Channel::Media,
            payload: RelayRegisterPayload {
                room_id: "room-hijack-quic".into(),
                relay_token: cfg.relay_token.clone(),
                conn_id: 10,
            },
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(read_raw_rr(&mut hm_r).await.status, RelayStatus::RegisteredWaiting);

    let (mut c2_s, mut c2_r) = conn_c2.open_bi().await.unwrap();
    c2_s.write_all(
        &RelayRegisterPacket {
            role: Role::Client,
            channel: Channel::Control,
            payload: RelayRegisterPayload {
                room_id: "room-hijack-quic".into(),
                relay_token: cfg.relay_token.clone(),
                conn_id: 10,
            },
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(read_raw_rr(&mut c2_r).await.status, RelayStatus::RegisteredWaiting);

    let (mut c2m_s, mut c2m_r) = conn_c2.open_bi().await.unwrap();
    c2m_s
        .write_all(
            &RelayRegisterPacket {
                role: Role::Client,
                channel: Channel::Media,
                payload: RelayRegisterPayload {
                    room_id: "room-hijack-quic".into(),
                    relay_token: cfg.relay_token.clone(),
                    conn_id: 10,
                },
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_raw_rr(&mut c2m_r).await.status, RelayStatus::AuthRejected);

    // Legitimate Client1 on conn_c1 opens Media(10) even while Client2 stays connected
    let (mut c1m_s, mut c1m_r) = conn_c1.open_bi().await.unwrap();
    c1m_s
        .write_all(
            &RelayRegisterPacket {
                role: Role::Client,
                channel: Channel::Media,
                payload: RelayRegisterPayload {
                    room_id: "room-hijack-quic".into(),
                    relay_token: cfg.relay_token.clone(),
                    conn_id: 10,
                },
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_raw_rr(&mut c1m_r).await.status, RelayStatus::MediaBound);

    hm_s.write_all(&encode_quic_record(b"quic-secret-media").unwrap())
        .await
        .unwrap();
    assert_eq!(read_framed_quic_record(&mut c1m_r).await, b"quic-secret-media");

    conn_h.close(0u32.into(), b"done");
    conn_c1.close(0u32.into(), b"done");
    conn_c2.close(0u32.into(), b"done");
    ep_h.wait_idle().await;
    ep_c1.wait_idle().await;
    ep_c2.wait_idle().await;

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[test]
fn relay_config_rejects_non_loopback_admin_and_init_port_65535_lazy() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("relay.toml");
    let args = InitArgs {
        out,
        listen: "0.0.0.0:65535".parse().unwrap(),
        quic_listen: Some("0.0.0.0:9444".parse().unwrap()),
        admin_listen: Some("127.0.0.1:9445".parse().unwrap()),
        public_host: Some("127.0.0.1".to_string()),
        san: vec![],
        allow_insecure_local: false,
        force: true,
        udp_only: false,
    };
    let mut cfg = run_init(&args).expect("explicit ports must not overflow on port 65535");
    assert!(cfg.validate().is_ok());

    cfg.admin_listen = "0.0.0.0:9445".parse().unwrap();
    assert!(
        cfg.validate().is_err(),
        "non-loopback admin_listen must be rejected by default"
    );

    cfg.allow_non_loopback_admin = true;
    assert!(cfg.validate().is_ok());
}

#[tokio::test]
async fn t4_09_live_standby_pairing_allows_client2_auth_without_dropping_client1() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    // 1. Host registers standby Control(0), Client1 registers Control(1) -> PeerPaired.
    let (mut h1_ctrl, h1_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-t4-09",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h1_rep.status, RelayStatus::RegisteredWaiting);

    let (mut c1_ctrl, c1_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-t4-09",
        &cfg.relay_token,
        1,
    )
    .await;
    assert_eq!(c1_rep.status, RelayStatus::PeerPaired);
    assert_eq!(
        read_wss_reply(&mut h1_ctrl).await.unwrap().status,
        RelayStatus::PeerPaired
    );

    // Bind Media for Client1 too so we verify its Media stream also survives undisturbed.
    let (mut h1_media, hm1_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Media,
        "room-t4-09",
        &cfg.relay_token,
        1,
    )
    .await;
    assert_eq!(hm1_rep.status, RelayStatus::RegisteredWaiting);
    let (mut c1_media, cm1_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Media,
        "room-t4-09",
        &cfg.relay_token,
        1,
    )
    .await;
    assert_eq!(cm1_rep.status, RelayStatus::MediaBound);

    // 2. While Client1(1) is active, Host opens a fresh standby Control(0).
    let (mut h2_standby, h2_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-t4-09",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h2_rep.status, RelayStatus::RegisteredWaiting);

    // 3. Client2 registers Control(2) -> immediately pairs with standby Host WITHOUT dropping Client1!
    let (mut c2_ctrl, c2_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-t4-09",
        &cfg.relay_token,
        2,
    )
    .await;
    assert_eq!(c2_rep.status, RelayStatus::PeerPaired);
    assert_eq!(
        read_wss_reply(&mut h2_standby).await.unwrap().status,
        RelayStatus::PeerPaired
    );

    // Verify Client2 <-> standby Host can run AuthHello -> AuthChallenge while Client1 stays unaffected.
    c2_ctrl
        .send(Message::Binary(b"auth-hello-c2".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut h2_standby).await, b"auth-hello-c2");

    c1_ctrl
        .send(Message::Binary(b"c1-ctrl-still-alive".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut h1_ctrl).await, b"c1-ctrl-still-alive");
    h1_media
        .send(Message::Binary(b"c1-media-still-alive".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut c1_media).await, b"c1-media-still-alive");

    // 4. Simulate failed auth: Client2 drops -> standby Host sees PeerDisconnected and closes, Client1 unaffected.
    let _ = c2_ctrl.close(None).await;
    drop(c2_ctrl);
    assert_eq!(
        read_wss_reply(&mut h2_standby).await.unwrap().status,
        RelayStatus::PeerDisconnected
    );
    let h2_eof = h2_standby.next().await;
    assert!(
        matches!(h2_eof, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
        "expected used standby h2_standby to close after PeerDisconnected, got {h2_eof:?}"
    );

    h1_ctrl
        .send(Message::Binary(b"h1-after-c2-fail".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut c1_ctrl).await, b"h1-after-c2-fail");
    h1_media
        .send(Message::Binary(b"h1-media-after-c2-fail".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(
        read_wss_binary(&mut c1_media).await,
        b"h1-media-after-c2-fail"
    );

    // 5. Host opens fresh standby h2b_standby, Client2b(3) pairs & succeeds, Host closes Client1(1)'s Control.
    let (mut h2b_standby, h2b_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-t4-09",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h2b_rep.status, RelayStatus::RegisteredWaiting);

    let (mut c2b_ctrl, c2b_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-t4-09",
        &cfg.relay_token,
        3,
    )
    .await;
    assert_eq!(c2b_rep.status, RelayStatus::PeerPaired);
    assert_eq!(
        read_wss_reply(&mut h2b_standby).await.unwrap().status,
        RelayStatus::PeerPaired
    );

    // Simulate AuthConfirm succeeding, then Host closes Client1(1)'s Control.
    c2b_ctrl
        .send(Message::Binary(b"auth-confirm-c2b".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut h2b_standby).await, b"auth-confirm-c2b");

    let _ = h1_ctrl.close(None).await;
    drop(h1_ctrl);

    let c1_close_notice = read_wss_reply(&mut c1_ctrl).await.unwrap();
    assert!(
        matches!(
            c1_close_notice.status,
            RelayStatus::ReplacedByNewSession | RelayStatus::PeerDisconnected
        ),
        "expected close notice on replaced Client1, got {c1_close_notice:?}"
    );
    let c1_eof = c1_ctrl.next().await;
    assert!(
        matches!(c1_eof, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
        "expected Client1 Control to close after notice, got {c1_eof:?}"
    );

    // Client2b(3) remains paired and operational on Control & Media!
    let (mut h2b_media, hm2b_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Media,
        "room-t4-09",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(hm2b_rep.status, RelayStatus::RegisteredWaiting);
    let (mut c2b_media, cm2b_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Media,
        "room-t4-09",
        &cfg.relay_token,
        3,
    )
    .await;
    assert_eq!(cm2b_rep.status, RelayStatus::MediaBound);

    c2b_ctrl
        .send(Message::Binary(b"c2b-ctrl-active".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut h2b_standby).await, b"c2b-ctrl-active");

    h2b_media
        .send(Message::Binary(b"c2b-media-active".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut c2b_media).await, b"c2b-media-active");

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn paired_standby_disconnect_never_recycles_zombie_host_standby() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    // 1. Host registers standby h1 (conn_id=0) and pairs with Client1 (conn_id=1).
    let (mut h1, h1_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-no-zombie",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h1_rep.status, RelayStatus::RegisteredWaiting);

    let (mut c1, c1_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-no-zombie",
        &cfg.relay_token,
        1,
    )
    .await;
    assert_eq!(c1_rep.status, RelayStatus::PeerPaired);
    assert_eq!(
        read_wss_reply(&mut h1).await.unwrap().status,
        RelayStatus::PeerPaired
    );

    // 2. Client1 disconnects BEFORE Host registers h2 (simulating asymmetric leg_a >= 120ms).
    let _ = c1.close(None).await;
    drop(c1);

    assert_eq!(
        read_wss_reply(&mut h1).await.unwrap().status,
        RelayStatus::PeerDisconnected
    );
    let h1_eof = h1.next().await;
    assert!(
        matches!(h1_eof, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
        "expected dying standby h1 to close after PeerDisconnected, got {h1_eof:?}"
    );

    // 3. Fast Client2 arrives before h2 registers: MUST wait (RegisteredWaiting), NEVER pair with zombie h1!
    let (mut c2, c2_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-no-zombie",
        &cfg.relay_token,
        2,
    )
    .await;
    assert_eq!(c2_rep.status, RelayStatus::RegisteredWaiting);

    // 4. Delayed Host standby h2 arrives -> immediately pairs with Client2 cleanly!
    let (mut h2, h2_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-no-zombie",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h2_rep.status, RelayStatus::PeerPaired);
    assert_eq!(
        read_wss_reply(&mut c2).await.unwrap().status,
        RelayStatus::PeerPaired
    );

    c2.send(Message::Binary(b"hello-live-h2".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut h2).await, b"hello-live-h2");

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn standby_disconnect_does_not_overwrite_newer_host_standby() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    // Part A: active_pair (from_standby = true) client disconnect must NOT overwrite newer host_standby.
    let (mut h1, h1_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-no-overwrite",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h1_rep.status, RelayStatus::RegisteredWaiting);

    let (mut c1, c1_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-no-overwrite",
        &cfg.relay_token,
        1,
    )
    .await;
    assert_eq!(c1_rep.status, RelayStatus::PeerPaired);
    assert_eq!(
        read_wss_reply(&mut h1).await.unwrap().status,
        RelayStatus::PeerPaired
    );

    // Host opens a newer standby Control(0) BEFORE Client1 disconnects.
    let (mut h2_newer, h2_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-no-overwrite",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h2_rep.status, RelayStatus::RegisteredWaiting);

    // Client1 disconnects -> h1 gets PeerDisconnected and closes, h2_newer stays intact!
    let _ = c1.close(None).await;
    drop(c1);

    assert_eq!(
        read_wss_reply(&mut h1).await.unwrap().status,
        RelayStatus::PeerDisconnected
    );
    let h1_eof = h1.next().await;
    assert!(
        matches!(h1_eof, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
        "expected old host h1 to close after PeerDisconnected, got {h1_eof:?}"
    );

    // Newer standby h2_newer accepts Client2(2) cleanly.
    let (mut c2, c2_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-no-overwrite",
        &cfg.relay_token,
        2,
    )
    .await;
    assert_eq!(c2_rep.status, RelayStatus::PeerPaired);
    assert_eq!(
        read_wss_reply(&mut h2_newer).await.unwrap().status,
        RelayStatus::PeerPaired
    );

    c2.send(Message::Binary(b"hello-newer-standby".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut h2_newer).await, b"hello-newer-standby");

    // Part B: extra_pairs (from_standby = true) client disconnect must ALSO NOT overwrite newer host_standby.
    let (mut h3, h3_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-no-overwrite",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h3_rep.status, RelayStatus::RegisteredWaiting);

    let (mut c3, c3_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-no-overwrite",
        &cfg.relay_token,
        3,
    )
    .await;
    assert_eq!(c3_rep.status, RelayStatus::PeerPaired);
    assert_eq!(
        read_wss_reply(&mut h3).await.unwrap().status,
        RelayStatus::PeerPaired
    );

    // Host opens newer standby h4 while c2 (active_pair) and c3 (extra_pairs) are connected.
    let (mut h4_newer, h4_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-no-overwrite",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h4_rep.status, RelayStatus::RegisteredWaiting);

    // Client3 disconnects -> h3 gets PeerDisconnected and closes, h4_newer stays intact, Client2 stays alive!
    let _ = c3.close(None).await;
    drop(c3);

    assert_eq!(
        read_wss_reply(&mut h3).await.unwrap().status,
        RelayStatus::PeerDisconnected
    );
    let h3_eof = h3.next().await;
    assert!(
        matches!(h3_eof, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
        "expected old host h3 to close after PeerDisconnected, got {h3_eof:?}"
    );

    let (mut c4, c4_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-no-overwrite",
        &cfg.relay_token,
        4,
    )
    .await;
    assert_eq!(c4_rep.status, RelayStatus::PeerPaired);
    assert_eq!(
        read_wss_reply(&mut h4_newer).await.unwrap().status,
        RelayStatus::PeerPaired
    );
    c4.send(Message::Binary(b"hello-h4".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut h4_newer).await, b"hello-h4");

    // Client2(2) remained uninterrupted throughout!
    c2.send(Message::Binary(b"c2-still-ok".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut h2_newer).await, b"c2-still-ok");

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn standby_disconnect_with_media_false_allows_immediate_c2_open_media_zero() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    // 1. Standby Host h1 pairs with Client1 (conn_id=101); Host opens Media(0) while Client1
    //    NEVER opens Channel::Media (`with_media=False`). Host also registers standby h2(0).
    let (mut h1, h1_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-media-alias",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h1_rep.status, RelayStatus::RegisteredWaiting);

    let (mut c1, c1_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-media-alias",
        &cfg.relay_token,
        101,
    )
    .await;
    assert_eq!(c1_rep.status, RelayStatus::PeerPaired);
    assert_eq!(
        read_wss_reply(&mut h1).await.unwrap().status,
        RelayStatus::PeerPaired
    );

    let (mut h1_media, h1m_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Media,
        "room-media-alias",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h1m_rep.status, RelayStatus::RegisteredWaiting);

    let (mut h2, h2_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-media-alias",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h2_rep.status, RelayStatus::RegisteredWaiting);

    // 2. Client1 disconnects WITHOUT opening Media; deliberately keep `h1_media` TCP socket
    //    referenced briefly (simulating asymmetric leg_a >= 120ms before Host sees PeerDisconnected).
    let _ = c1.close(None).await;
    drop(c1);

    // 3. Client2(102) immediately connects Control -> pairs with h2, and h2 immediately calls
    //    open_media(conn_id=0) BEFORE reading h1's PeerDisconnected/h1_media close!
    let (mut c2, c2_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-media-alias",
        &cfg.relay_token,
        102,
    )
    .await;
    assert_eq!(c2_rep.status, RelayStatus::PeerPaired);
    assert_eq!(
        read_wss_reply(&mut h2).await.unwrap().status,
        RelayStatus::PeerPaired
    );

    let (mut h2_media, h2m_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Media,
        "room-media-alias",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h2m_rep.status, RelayStatus::RegisteredWaiting);

    // Now verify evicted h1 & h1_media actually closed cleanly due to teardown_media_for_conn(101).
    assert_eq!(
        read_wss_reply(&mut h1).await.unwrap().status,
        RelayStatus::PeerDisconnected
    );
    let h1m_eof = h1_media.next().await;
    assert!(
        matches!(h1m_eof, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
        "expected evicted h1_media to close, got {h1m_eof:?}"
    );
    drop(h1);
    drop(h1_media);

    // 4. Client2 opens Media(102) and exchanges Control + Media traffic cleanly with h2.
    let (mut c2_media, c2m_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Media,
        "room-media-alias",
        &cfg.relay_token,
        102,
    )
    .await;
    assert_eq!(c2m_rep.status, RelayStatus::MediaBound);

    c2.send(Message::Binary(b"c2-ctrl-ok".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut h2).await, b"c2-ctrl-ok");

    h2_media
        .send(Message::Binary(b"h2-media-ok".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut c2_media).await, b"h2-media-ok");

    assert_eq!(running.hub.stats().rejected_auth, 0);

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn relay_blocks_forged_rr_notice_forwarding_over_wss_and_quic() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    let forged_rr = RelayReply {
        status: RelayStatus::ReplacedByNewSession,
        reason: "spoofed-replace".into(),
    }
    .encode()
    .unwrap();

    // --- Part A1: WSS Control forged RR blocked & sender disconnected ---
    let (mut rogue_h, _) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-forged-wss-ctrl",
        &cfg.relay_token,
        0,
    )
    .await;
    let (mut victim_c, c_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-forged-wss-ctrl",
        &cfg.relay_token,
        10,
    )
    .await;
    assert_eq!(c_rep.status, RelayStatus::PeerPaired);
    assert_eq!(
        read_wss_reply(&mut rogue_h).await.unwrap().status,
        RelayStatus::PeerPaired
    );

    let rej_before = running.hub.stats().rejected_auth;
    rogue_h
        .send(Message::Binary(forged_rr.clone().into()))
        .await
        .unwrap();

    // Relay disconnects rogue_h immediately and victim only sees PeerDisconnected (never ReplacedByNewSession).
    let rogue_eof = tokio::time::timeout(Duration::from_secs(2), rogue_h.next())
        .await
        .expect("rogue WSS peer must be disconnected promptly");
    assert!(
        matches!(rogue_eof, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
        "expected rogue_h disconnect, got {rogue_eof:?}"
    );
    let victim_notice = read_wss_reply(&mut victim_c).await.unwrap();
    assert_eq!(victim_notice.status, RelayStatus::PeerDisconnected);
    assert!(running.hub.stats().rejected_auth > rej_before);

    // --- Part A2: WSS Media forged RR blocked & never forwarded ---
    let (mut h2_ctrl, _) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Control,
        "room-forged-wss-media",
        &cfg.relay_token,
        0,
    )
    .await;
    let (_c2_ctrl, _) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-forged-wss-media",
        &cfg.relay_token,
        11,
    )
    .await;
    assert_eq!(
        read_wss_reply(&mut h2_ctrl).await.unwrap().status,
        RelayStatus::PeerPaired
    );
    let (mut h2_media, _) = wss_register(
        running.wss_addr,
        sha,
        Role::Host,
        Channel::Media,
        "room-forged-wss-media",
        &cfg.relay_token,
        0,
    )
    .await;
    let (mut c2_media, cm2_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Media,
        "room-forged-wss-media",
        &cfg.relay_token,
        11,
    )
    .await;
    assert_eq!(cm2_rep.status, RelayStatus::MediaBound);

    h2_media
        .send(Message::Binary(forged_rr.clone().into()))
        .await
        .unwrap();
    let media_eof = tokio::time::timeout(Duration::from_secs(2), c2_media.next())
        .await
        .expect("victim media should close on sender disconnect without receiving forged RR");
    assert!(
        !matches!(media_eof, Some(Ok(Message::Binary(ref b))) if b.starts_with(b"RR")),
        "forged RR must never be forwarded on WSS Media: {media_eof:?}"
    );

    // --- Part B1: QUIC Control forged RR blocked & sender disconnected ---
    let (ep_h, conn_h) = connect_quic(running.quic_addr, sha, b"rp-quic-v1")
        .await
        .unwrap();
    let (ep_c, conn_c) = connect_quic(running.quic_addr, sha, b"rp-quic-v1")
        .await
        .unwrap();

    let (mut hq_s, mut hq_r) = conn_h.open_bi().await.unwrap();
    hq_s.write_all(
        &RelayRegisterPacket {
            role: Role::Host,
            channel: Channel::Control,
            payload: RelayRegisterPayload {
                room_id: "room-forged-quic-ctrl".into(),
                relay_token: cfg.relay_token.clone(),
                conn_id: 0,
            },
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(read_raw_rr(&mut hq_r).await.status, RelayStatus::RegisteredWaiting);

    let (mut cq_s, mut cq_r) = conn_c.open_bi().await.unwrap();
    cq_s.write_all(
        &RelayRegisterPacket {
            role: Role::Client,
            channel: Channel::Control,
            payload: RelayRegisterPayload {
                room_id: "room-forged-quic-ctrl".into(),
                relay_token: cfg.relay_token.clone(),
                conn_id: 21,
            },
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(read_raw_rr(&mut cq_r).await.status, RelayStatus::PeerPaired);
    assert_eq!(
        RelayReply::decode(&read_framed_quic_record(&mut hq_r).await)
            .unwrap()
            .status,
        RelayStatus::PeerPaired
    );

    hq_s.write_all(&encode_quic_record(&forged_rr).unwrap())
        .await
        .unwrap();

    let victim_q_notice = RelayReply::decode(&read_framed_quic_record(&mut cq_r).await).unwrap();
    assert_eq!(
        victim_q_notice.status,
        RelayStatus::PeerDisconnected,
        "victim QUIC client must see PeerDisconnected, never spoofed ReplacedByNewSession"
    );

    // --- Part B2: QUIC Media forged RR blocked ---
    let (mut hq2_s, mut hq2_r) = conn_h.open_bi().await.unwrap();
    hq2_s
        .write_all(
            &RelayRegisterPacket {
                role: Role::Host,
                channel: Channel::Control,
                payload: RelayRegisterPayload {
                    room_id: "room-forged-quic-media".into(),
                    relay_token: cfg.relay_token.clone(),
                    conn_id: 0,
                },
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_raw_rr(&mut hq2_r).await.status, RelayStatus::RegisteredWaiting);

    let (mut cq2_s, mut cq2_r) = conn_c.open_bi().await.unwrap();
    cq2_s
        .write_all(
            &RelayRegisterPacket {
                role: Role::Client,
                channel: Channel::Control,
                payload: RelayRegisterPayload {
                    room_id: "room-forged-quic-media".into(),
                    relay_token: cfg.relay_token.clone(),
                    conn_id: 22,
                },
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_raw_rr(&mut cq2_r).await.status, RelayStatus::PeerPaired);
    assert_eq!(
        RelayReply::decode(&read_framed_quic_record(&mut hq2_r).await)
            .unwrap()
            .status,
        RelayStatus::PeerPaired
    );

    let (mut hqm_s, mut hqm_r) = conn_h.open_bi().await.unwrap();
    hqm_s
        .write_all(
            &RelayRegisterPacket {
                role: Role::Host,
                channel: Channel::Media,
                payload: RelayRegisterPayload {
                    room_id: "room-forged-quic-media".into(),
                    relay_token: cfg.relay_token.clone(),
                    conn_id: 0,
                },
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_raw_rr(&mut hqm_r).await.status, RelayStatus::RegisteredWaiting);

    let (mut cqm_s, mut cqm_r) = conn_c.open_bi().await.unwrap();
    cqm_s
        .write_all(
            &RelayRegisterPacket {
                role: Role::Client,
                channel: Channel::Media,
                payload: RelayRegisterPayload {
                    room_id: "room-forged-quic-media".into(),
                    relay_token: cfg.relay_token.clone(),
                    conn_id: 22,
                },
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(read_raw_rr(&mut cqm_r).await.status, RelayStatus::MediaBound);

    hqm_s
        .write_all(&encode_quic_record(&forged_rr).unwrap())
        .await
        .unwrap();
    let mut len_buf = [0u8; 4];
    let read_media_res = tokio::time::timeout(Duration::from_secs(2), cqm_r.read_exact(&mut len_buf))
        .await
        .expect("victim QUIC Media must close promptly without receiving forged RR");
    assert!(
        read_media_res.is_err(),
        "expected QUIC Media stream EOF after rogue sender disconnected"
    );

    conn_h.close(0u32.into(), b"done");
    conn_c.close(0u32.into(), b"done");
    ep_h.wait_idle().await;
    ep_c.wait_idle().await;
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn relay_wss_upgrade_slowloris_drops_after_handshake_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    let tcp = TcpStream::connect(running.wss_addr).await.unwrap();
    let tls_cfg = build_tls_client_config(sha, vec![]);
    let connector = TlsConnector::from(tls_cfg);
    let server_name = ServerName::try_from("localhost").unwrap();
    let mut tls = connector.connect(server_name, tcp).await.unwrap();

    // Send incomplete HTTP upgrade request (Slowloris) and hold the socket open.
    tls.write_all(b"GET /v1/connect HTTP/1.1\r\nHost: localhost\r\n")
        .await
        .unwrap();
    tls.flush().await.unwrap();

    let mut buf = [0u8; 256];
    let started = tokio::time::Instant::now();
    let read_res = tokio::time::timeout(Duration::from_secs(7), tls.read(&mut buf))
        .await
        .expect("Slowloris WSS upgrade socket must be dropped by HANDSHAKE_TIMEOUT (5s)");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_secs(4) && elapsed < Duration::from_secs(7),
        "expected drop around 5s HANDSHAKE_TIMEOUT, got {elapsed:?}"
    );
    assert!(
        matches!(read_res, Ok(0) | Err(_)),
        "expected EOF/error on dropped Slowloris socket, got {read_res:?}"
    );

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn relay_hub_single_committed_host_registration_never_kicks_pending_client() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    // Waiting pending_client registers first.
    let (mut pending_c, c_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-pending-stable",
        &cfg.relay_token,
        501,
    )
    .await;
    assert_eq!(c_rep.status, RelayStatus::RegisteredWaiting);

    // Host completes QUIC handshake & open_bi BEFORE sending RP (2-phase dial), then commits RP once.
    let (ep_h, conn_h) = connect_quic(running.quic_addr, sha, b"rp-quic-v1")
        .await
        .unwrap();
    let (mut h_s, mut h_r) = conn_h.open_bi().await.unwrap();
    // Simulate 80ms delay between dial and RP commit.
    tokio::time::sleep(Duration::from_millis(80)).await;
    h_s.write_all(
        &RelayRegisterPacket {
            role: Role::Host,
            channel: Channel::Control,
            payload: RelayRegisterPayload {
                room_id: "room-pending-stable".into(),
                relay_token: cfg.relay_token.clone(),
                conn_id: 0,
            },
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(read_raw_rr(&mut h_r).await.status, RelayStatus::PeerPaired);
    assert_eq!(
        read_wss_reply(&mut pending_c).await.unwrap().status,
        RelayStatus::PeerPaired
    );

    let payload = b"clean-paired-ctrl".to_vec();
    h_s.write_all(&encode_quic_record(&payload).unwrap())
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut pending_c).await, payload);

    conn_h.close(0u32.into(), b"done");
    ep_h.wait_idle().await;
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

async fn read_raw_tcp_challenge(
    stream: &mut tokio::net::TcpStream,
) -> core_proto::RawTcpChallenge {
    use tokio::io::AsyncReadExt;
    let mut head = [0u8; 21];
    stream.read_exact(&mut head).await.unwrap();
    let extra = match head[20] {
        0 => 0,
        4 => 6,
        6 => 18,
        other => panic!("unexpected challenge family {other}"),
    };
    let mut full = Vec::with_capacity(21 + extra);
    full.extend_from_slice(&head);
    if extra > 0 {
        let mut tail = vec![0u8; extra];
        stream.read_exact(&mut tail).await.unwrap();
        full.extend_from_slice(&tail);
    }
    core_proto::RawTcpChallenge::decode(&full).unwrap()
}

async fn read_raw_tcp_reply(stream: &mut tokio::net::TcpStream) -> RelayReply {
    use tokio::io::AsyncReadExt;
    let mut hdr = [0u8; core_proto::RELAY_REPLY_HEADER_LEN];
    stream.read_exact(&mut hdr).await.unwrap();
    let msg_len = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
    let mut full = Vec::with_capacity(core_proto::RELAY_REPLY_HEADER_LEN + msg_len);
    full.extend_from_slice(&hdr);
    if msg_len > 0 {
        let mut reason = vec![0u8; msg_len];
        stream.read_exact(&mut reason).await.unwrap();
        full.extend_from_slice(&reason);
    }
    RelayReply::decode(&full).unwrap()
}

async fn read_raw_tcp_framed(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await.unwrap();
    let len = u32::from_be_bytes(len_buf) as usize;
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await.unwrap();
    body
}

async fn raw_tcp_register(
    addr: SocketAddr,
    role: Role,
    channel: Channel,
    room: &str,
    token: &str,
    conn_id: u64,
) -> (tokio::net::TcpStream, core_proto::RawTcpChallenge, RelayReply) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.set_nodelay(true).unwrap();
    stream.write_all(&core_proto::RAW_TCP_MAGIC).await.unwrap();
    let challenge = read_raw_tcp_challenge(&mut stream).await;
    let client_nonce = [0xA5u8; 16];
    let pkt = core_proto::RawTcpRegisterPacket::new_signed(
        role,
        channel,
        conn_id,
        room,
        token,
        &challenge.nonce,
        client_nonce,
    )
    .unwrap();
    stream.write_all(&pkt.encode().unwrap()).await.unwrap();
    let reply = read_raw_tcp_reply(&mut stream).await;
    if reply.status != RelayStatus::AuthRejected {
        let mut proof_buf = [0u8; core_proto::RAW_TCP_SERVER_PROOF_LEN];
        stream.read_exact(&mut proof_buf).await.unwrap();
        let proof = core_proto::RawTcpServerProof::decode(&proof_buf).unwrap();
        assert!(
            proof.verify(
                token,
                &challenge.nonce,
                &client_nonce,
                role,
                channel,
                conn_id,
                room,
                &reply,
            ),
            "server RPS1 proof must verify"
        );
    }
    (stream, challenge, reply)
}

#[tokio::test]
async fn raw_tcp_multiplexed_hmac_zero_copy_media_and_standby_pairing() {
    use tokio::io::AsyncWriteExt;
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;

    // Wrong HMAC token rejected cleanly without plaintext token on the wire
    let (_bad, ch_bad, bad_rep) = raw_tcp_register(
        running.wss_addr,
        Role::Client,
        Channel::Control,
        "room-raw",
        "wrong-token",
        1,
    )
    .await;
    assert_eq!(bad_rep.status, RelayStatus::AuthRejected);
    assert!(ch_bad.reflected_addr.is_some());

    // Host standby + Client Control pairing on the exact same port as WSS
    let (mut h_ctrl, ch_h, h_rep) = raw_tcp_register(
        running.wss_addr,
        Role::Host,
        Channel::Control,
        "room-raw",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h_rep.status, RelayStatus::RegisteredWaiting);
    assert!(ch_h.reflected_addr.is_some());

    let (mut c_ctrl, _, c_rep) = raw_tcp_register(
        running.wss_addr,
        Role::Client,
        Channel::Control,
        "room-raw",
        &cfg.relay_token,
        88,
    )
    .await;
    assert_eq!(c_rep.status, RelayStatus::PeerPaired);
    let h_notice = RelayReply::decode(&read_raw_tcp_framed(&mut h_ctrl).await).unwrap();
    assert_eq!(h_notice.status, RelayStatus::PeerPaired);

    // Control opaque forwarding
    let ctrl_msg = b"e2ee-auth-hello-raw".to_vec();
    c_ctrl
        .write_all(&encode_quic_record(&ctrl_msg).unwrap())
        .await
        .unwrap();
    assert_eq!(read_raw_tcp_framed(&mut h_ctrl).await, ctrl_msg);

    // Zero-copy Media pipe: Host arrives FIRST with conn_id=0 and immediately sends early frames
    let (mut h_media, _, hm_rep) = raw_tcp_register(
        running.wss_addr,
        Role::Host,
        Channel::Media,
        "room-raw",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(hm_rep.status, RelayStatus::RegisteredWaiting);
    let early_cfg = b"e2ee-sps-pps-config".to_vec();
    let early_idr = vec![0x77u8; 32 * 1024];
    h_media
        .write_all(&encode_quic_record(&early_cfg).unwrap())
        .await
        .unwrap();
    h_media
        .write_all(&encode_quic_record(&early_idr).unwrap())
        .await
        .unwrap();

    // Client arrives SECOND -> gets MediaBound and receives both early frames via zero-copy pipe!
    let (mut c_media, _, cm_rep) = raw_tcp_register(
        running.wss_addr,
        Role::Client,
        Channel::Media,
        "room-raw",
        &cfg.relay_token,
        88,
    )
    .await;
    assert_eq!(cm_rep.status, RelayStatus::MediaBound);
    assert_eq!(read_raw_tcp_framed(&mut c_media).await, early_cfg);
    assert_eq!(read_raw_tcp_framed(&mut c_media).await, early_idr);

    // Reverse direction (MediaAck from Client -> Host) over the same zero-copy pipe
    let ack_msg = b"e2ee-media-ack-1".to_vec();
    c_media
        .write_all(&encode_quic_record(&ack_msg).unwrap())
        .await
        .unwrap();
    assert_eq!(read_raw_tcp_framed(&mut h_media).await, ack_msg);

    // Client-first Media bind with Host standby conn_id=0 on a second room
    let (mut h2_ctrl, _, _) = raw_tcp_register(
        running.wss_addr,
        Role::Host,
        Channel::Control,
        "room-raw-2",
        &cfg.relay_token,
        0,
    )
    .await;
    let (_c2_ctrl, _, c2_rep) = raw_tcp_register(
        running.wss_addr,
        Role::Client,
        Channel::Control,
        "room-raw-2",
        &cfg.relay_token,
        99,
    )
    .await;
    assert_eq!(c2_rep.status, RelayStatus::PeerPaired);
    let _ = read_raw_tcp_framed(&mut h2_ctrl).await;

    let (mut c2_media, _, c2m_rep) = raw_tcp_register(
        running.wss_addr,
        Role::Client,
        Channel::Media,
        "room-raw-2",
        &cfg.relay_token,
        99,
    )
    .await;
    assert_eq!(c2m_rep.status, RelayStatus::RegisteredWaiting);
    let (mut h2_media, _, h2m_rep) = raw_tcp_register(
        running.wss_addr,
        Role::Host,
        Channel::Media,
        "room-raw-2",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h2m_rep.status, RelayStatus::MediaBound);
    let f2 = b"client-first-zero-copy-frame".to_vec();
    h2_media
        .write_all(&encode_quic_record(&f2).unwrap())
        .await
        .unwrap();
    assert_eq!(read_raw_tcp_framed(&mut c2_media).await, f2);

    // Host drop delivers PeerDisconnected to Client
    drop(h_ctrl);
    let disc = RelayReply::decode(&read_raw_tcp_framed(&mut c_ctrl).await).unwrap();
    assert_eq!(disc.status, RelayStatus::PeerDisconnected);

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn raw_tcp_host_cross_stack_wss_client_interop() {
    use tokio::io::AsyncWriteExt;
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    let (mut h_ctrl, _, h_rep) = raw_tcp_register(
        running.wss_addr,
        Role::Host,
        Channel::Control,
        "room-raw-wss",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h_rep.status, RelayStatus::RegisteredWaiting);

    let (mut c_ctrl, c_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Control,
        "room-raw-wss",
        &cfg.relay_token,
        55,
    )
    .await;
    assert_eq!(c_rep.status, RelayStatus::PeerPaired);
    let h_notice = RelayReply::decode(&read_raw_tcp_framed(&mut h_ctrl).await).unwrap();
    assert_eq!(h_notice.status, RelayStatus::PeerPaired);

    // Cross-stack Media: Raw TCP Host <-> WSS Client automatically uses framed fallback!
    let (mut h_media, _, hm_rep) = raw_tcp_register(
        running.wss_addr,
        Role::Host,
        Channel::Media,
        "room-raw-wss",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(hm_rep.status, RelayStatus::RegisteredWaiting);

    let (mut c_media, cm_rep) = wss_register(
        running.wss_addr,
        sha,
        Role::Client,
        Channel::Media,
        "room-raw-wss",
        &cfg.relay_token,
        55,
    )
    .await;
    assert_eq!(cm_rep.status, RelayStatus::MediaBound);

    let frame = b"cross-stack-raw-to-wss-frame".to_vec();
    h_media
        .write_all(&encode_quic_record(&frame).unwrap())
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut c_media).await, frame);

    let ctrl_back = b"wss-to-raw-ctrl".to_vec();
    c_ctrl
        .send(Message::Binary(ctrl_back.clone().into()))
        .await
        .unwrap();
    assert_eq!(read_raw_tcp_framed(&mut h_ctrl).await, ctrl_back);

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn raw_tcp_control_swallows_zero_len_keepalive_and_advertises_rpt_ka() {
    use core_proto::RAW_TCP_KEEPALIVE_CAP_TAG;
    use tokio::io::AsyncWriteExt;

    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;

    let (mut h_ctrl, _, h_rep) = raw_tcp_register(
        running.wss_addr,
        Role::Host,
        Channel::Control,
        "room-ka-swallow",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h_rep.status, RelayStatus::RegisteredWaiting);
    assert!(
        h_rep.supports_raw_tcp_keepalive(),
        "upgraded relay-server must advertise {RAW_TCP_KEEPALIVE_CAP_TAG} in RelayReply.reason, got {:?}",
        h_rep.reason
    );

    // Send 0-length keepalive while Host is in standby waiting BEFORE pairing!
    h_ctrl.write_all(&[0, 0, 0, 0]).await.unwrap();

    let (mut c_ctrl, _, c_rep) = raw_tcp_register(
        running.wss_addr,
        Role::Client,
        Channel::Control,
        "room-ka-swallow",
        &cfg.relay_token,
        303,
    )
    .await;
    assert_eq!(c_rep.status, RelayStatus::PeerPaired);
    assert!(c_rep.supports_raw_tcp_keepalive());
    let h_notice = RelayReply::decode(&read_raw_tcp_framed(&mut h_ctrl).await).unwrap();
    assert_eq!(h_notice.status, RelayStatus::PeerPaired);

    // Send multiple 0-length keepalives from both Host and Client followed by a real payload.
    // Relay MUST swallow all 0-length keepalives before hub.take_forward_target!
    h_ctrl.write_all(&[0, 0, 0, 0, 0, 0, 0, 0]).await.unwrap();
    c_ctrl.write_all(&[0, 0, 0, 0]).await.unwrap();

    let real_h2c = b"real-h2c-after-ka".to_vec();
    let real_c2h = b"real-c2h-after-ka".to_vec();
    h_ctrl
        .write_all(&encode_quic_record(&real_h2c).unwrap())
        .await
        .unwrap();
    c_ctrl
        .write_all(&encode_quic_record(&real_c2h).unwrap())
        .await
        .unwrap();

    assert_eq!(read_raw_tcp_framed(&mut c_ctrl).await, real_h2c);
    assert_eq!(read_raw_tcp_framed(&mut h_ctrl).await, real_c2h);
    assert_eq!(
        running.hub.stats().bytes_relayed,
        (real_h2c.len() + real_c2h.len()) as u64
    );

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn sec04_relay_hardening_pre_auth_ws_cap_directory_bounds_and_conn_limits() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let tls_sha256 = load_tls_identity(
        &dir.path().join(&cfg.cert_path),
        &dir.path().join(&cfg.key_path),
    )
    .unwrap()
    .2;

    // 1. Pre-auth WSS /v1/connect sending > 8 KiB (16 KiB) frame is rejected/closed immediately.
    let mut ws_oversize = connect_wss_path(running.wss_addr, tls_sha256, "/v1/connect")
        .await
        .unwrap();
    let big_pre_auth = vec![0x42u8; 16 * 1024];
    let _ = ws_oversize.send(Message::Binary(big_pre_auth.into())).await;
    let next = tokio::time::timeout(Duration::from_secs(2), ws_oversize.next())
        .await
        .expect("pre-auth >8KiB WS frame must trigger immediate close/error");
    assert!(
        matches!(next, None | Some(Err(_)) | Some(Ok(Message::Close(_)))),
        "expected immediate close/error on >8KiB pre-auth WS frame, got {next:?}"
    );

    // 2. Pre-auth WSS /v1/directory sending > 8 KiB text frame is rejected/closed immediately.
    let mut dir_oversize = connect_wss_path(running.wss_addr, tls_sha256, "/v1/directory")
        .await
        .unwrap();
    let big_json = format!(
        "{{\"relay_token\":\"{}\",\"pad\":\"{}\"}}",
        cfg.relay_token,
        "a".repeat(16 * 1024)
    );
    let _ = dir_oversize.send(Message::Text(big_json.into())).await;
    let dir_next = tokio::time::timeout(Duration::from_secs(2), dir_oversize.next())
        .await
        .expect("pre-auth >8KiB /v1/directory frame must trigger immediate close/error");
    assert!(
        matches!(dir_next, None | Some(Err(_)) | Some(Ok(Message::Close(_)))),
        "expected immediate close/error on >8KiB directory frame, got {dir_next:?}"
    );

    // 3. /v1/directory enforces field length limits: oversized room_id rejected with ok=false,
    //    and oversized host_name clamped to <= 128 chars when stored.
    let mut dir_ws = connect_wss_path(running.wss_addr, tls_sha256, "/v1/directory")
        .await
        .unwrap();
    let bad_room_announce = serde_json::json!({
        "relay_token": cfg.relay_token,
        "action": "announce_host",
        "room_id": "r".repeat(200),
        "host_name": "ValidHost",
        "host_id_pub_hex": "aa".repeat(32),
        "width": 1920,
        "height": 1080,
        "fps": 60,
    })
    .to_string();
    dir_ws
        .send(Message::Text(bad_room_announce.into()))
        .await
        .unwrap();
    let resp_msg = tokio::time::timeout(Duration::from_secs(2), dir_ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let resp_text = match resp_msg {
        Message::Text(t) => t.to_string(),
        other => panic!("expected JSON text response, got {other:?}"),
    };
    let parsed: serde_json::Value = serde_json::from_str(&resp_text).unwrap();
    assert_eq!(parsed["ok"], serde_json::Value::Bool(false));

    let mut dir_ws2 = connect_wss_path(running.wss_addr, tls_sha256, "/v1/directory")
        .await
        .unwrap();
    let long_name_announce = serde_json::json!({
        "relay_token": cfg.relay_token,
        "action": "announce_host",
        "room_id": "room-dir-bound",
        "host_name": "H".repeat(200),
        "host_id_pub_hex": "aa".repeat(32),
        "width": 1920,
        "height": 1080,
        "fps": 60,
    })
    .to_string();
    dir_ws2
        .send(Message::Text(long_name_announce.into()))
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), dir_ws2.next())
        .await
        .unwrap();
    let hosts = running.hub.list_online_hosts();
    let stored = hosts
        .iter()
        .find(|h| h.room_id == "room-dir-bound")
        .expect("announced host should be present");
    assert!(
        stored.host_name.chars().count() <= 128,
        "stored host_name must be bounded to <= 128 chars, got {}",
        stored.host_name.chars().count()
    );
    drop(dir_ws2);

    // 4. Per-IP Semaphore connection limit caps excess permits and releases on Drop.
    let test_ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 10));
    let mut permits = Vec::new();
    for _ in 0..relay_server::hub::DEFAULT_MAX_CONNS_PER_IP {
        permits.push(
            running
                .hub
                .try_acquire_connection(test_ip)
                .expect("permit within per-IP limit"),
        );
    }
    assert!(
        running.hub.try_acquire_connection(test_ip).is_none(),
        "exceeding DEFAULT_MAX_CONNS_PER_IP must be rejected immediately"
    );
    permits.pop();
    assert!(
        running.hub.try_acquire_connection(test_ip).is_some(),
        "dropping a permit must immediately release capacity"
    );
    drop(permits);

    // 5. QUIC pre-auth AuthRejected closes parent QUIC connection.
    let (_quic_ep, conn) = connect_quic(running.quic_addr, tls_sha256, b"rp-quic-v1")
        .await
        .unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    let bad_reg = RelayRegisterPacket {
        role: Role::Client,
        channel: Channel::Control,
        payload: RelayRegisterPayload {
            room_id: "room-quic-bad".into(),
            relay_token: "wrong-token".into(),
            conn_id: 1,
        },
    };
    send.write_all(&bad_reg.encode().unwrap()).await.unwrap();
    let rep = read_raw_rr(&mut recv).await;
    assert_eq!(rep.status, RelayStatus::AuthRejected);
    let closed_res = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
    assert!(
        closed_res.is_ok(),
        "parent QUIC connection must be closed on pre-auth AuthRejected"
    );

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn sec05_raii_peer_registration_guard_cleans_up_on_early_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let tls_sha256 = load_tls_identity(
        &dir.path().join(&cfg.cert_path),
        &dir.path().join(&cfg.key_path),
    )
    .unwrap()
    .2;

    // Register a pending Client via WSS, then immediately drop socket; RAII PeerRegistrationGuard
    // must unregister it so active_rooms returns to 0 with zero zombie state.
    let mut ws = connect_wss_path(running.wss_addr, tls_sha256, "/v1/connect")
        .await
        .unwrap();
    let reg = RelayRegisterPacket {
        role: Role::Client,
        channel: Channel::Control,
        payload: RelayRegisterPayload {
            room_id: "room-sec05-raii".into(),
            relay_token: cfg.relay_token.clone(),
            conn_id: 777,
        },
    };
    ws.send(Message::Binary(reg.encode().unwrap().into()))
        .await
        .unwrap();
    drop(ws);

    // Also register a Raw TCP Host standby and drop it immediately.
    let (h_raw, _, h_rep) = raw_tcp_register(
        running.wss_addr,
        Role::Host,
        Channel::Control,
        "room-sec05-raw",
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(h_rep.status, RelayStatus::RegisteredWaiting);
    drop(h_raw);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if running.hub.stats().active_rooms == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "RAII PeerRegistrationGuard must clean up disconnected peers; remaining active_rooms={}",
            running.hub.stats().active_rooms
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[test]
fn sec06_relay_config_atomic_write_leaves_no_temp_files_and_sets_restrictive_mode() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("private-relay-state");
    let cfg_path = nested.join("relay.toml");
    let cfg = run_init(&InitArgs {
        out: cfg_path.clone(),
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8443),
        quic_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8444)),
        admin_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9090)),
        public_host: Some("127.0.0.1".into()),
        san: vec![],
        allow_insecure_local: true,
        force: false,
        udp_only: false,
    })
    .unwrap();
    let key_file = nested.join(&cfg.key_path);
    let cert_file = nested.join(&cfg.cert_path);
    assert!(cfg_path.exists());
    assert!(key_file.exists());
    assert!(cert_file.exists());

    // No leftover temp files in directory.
    for entry in std::fs::read_dir(&nested).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.contains(".tmp."),
            "leftover temp file found after atomic write: {name}"
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let cfg_mode = std::fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(cfg_mode, 0o600, "relay.toml must be 0o600");
        let key_mode = std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(key_mode, 0o600, "tls key must be 0o600");
        let dir_mode = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "newly created config dir must be 0o700");
    }
}

#[tokio::test]
async fn net04_standby_replacement_explicit_peer_conn_id_prevents_media_misbinding() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let tls_sha256 = load_tls_identity(
        &dir.path().join(&cfg.cert_path),
        &dir.path().join(&cfg.key_path),
    )
    .unwrap()
    .2;
    let room = "room-net04-replace";

    // 1. Pair Host1 (standby) + Client1 (conn_id=101) and bind their Media.
    let (mut h1_ctrl, r) = wss_register(
        running.wss_addr,
        tls_sha256,
        Role::Host,
        Channel::Control,
        room,
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(r.status, RelayStatus::RegisteredWaiting);

    let (c1_ctrl, r) = wss_register(
        running.wss_addr,
        tls_sha256,
        Role::Client,
        Channel::Control,
        room,
        &cfg.relay_token,
        101,
    )
    .await;
    assert_eq!(r.status, RelayStatus::PeerPaired);

    let h1_notice = RelayReply::decode(&read_wss_binary(&mut h1_ctrl).await).unwrap();
    assert_eq!(h1_notice.status, RelayStatus::PeerPaired);
    assert_eq!(
        h1_notice.peer_conn_id(),
        Some(101),
        "Host1 PeerPaired notice must carry explicit peer_conn_id=101"
    );

    let (h1_media, r) = wss_register(
        running.wss_addr,
        tls_sha256,
        Role::Host,
        Channel::Media,
        room,
        &cfg.relay_token,
        101,
    )
    .await;
    assert_eq!(r.status, RelayStatus::RegisteredWaiting);
    let (c1_media, r) = wss_register(
        running.wss_addr,
        tls_sha256,
        Role::Client,
        Channel::Media,
        room,
        &cfg.relay_token,
        101,
    )
    .await;
    assert_eq!(r.status, RelayStatus::MediaBound);

    // 2. Register Host2 standby and pair Client2 (conn_id=202) into extra_pairs.
    let (mut h2_ctrl, r) = wss_register(
        running.wss_addr,
        tls_sha256,
        Role::Host,
        Channel::Control,
        room,
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(r.status, RelayStatus::RegisteredWaiting);

    let (_c2_ctrl, r) = wss_register(
        running.wss_addr,
        tls_sha256,
        Role::Client,
        Channel::Control,
        room,
        &cfg.relay_token,
        202,
    )
    .await;
    assert_eq!(r.status, RelayStatus::PeerPaired);

    let h2_notice = RelayReply::decode(&read_wss_binary(&mut h2_ctrl).await).unwrap();
    assert_eq!(h2_notice.status, RelayStatus::PeerPaired);
    assert_eq!(
        h2_notice.peer_conn_id(),
        Some(202),
        "Host2 PeerPaired notice must carry explicit peer_conn_id=202"
    );

    // 3. Reproduce the exact NET-04 race: drop Client1's Media while Client1's Control is STILL open!
    drop(h1_media);
    drop(c1_media);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 4. Host2 opens Media with legacy conn_id=0 (verifying media_ever_bound skips Client1!)
    //    AND client2 binds cleanly to Host2.
    let (mut h2_media, r) = wss_register(
        running.wss_addr,
        tls_sha256,
        Role::Host,
        Channel::Media,
        room,
        &cfg.relay_token,
        0,
    )
    .await;
    assert_eq!(r.status, RelayStatus::RegisteredWaiting);

    let (mut c2_media, r) = wss_register(
        running.wss_addr,
        tls_sha256,
        Role::Client,
        Channel::Media,
        room,
        &cfg.relay_token,
        202,
    )
    .await;
    assert_eq!(
        r.status,
        RelayStatus::MediaBound,
        "Host2 Media must bind to Client2 (202), NOT mis-bind to closing Client1 (101)"
    );

    // 5. Closing Client1/Host1 Control MUST NOT disturb Client2's Media pipe!
    drop(h1_ctrl);
    drop(c1_ctrl);
    tokio::time::sleep(Duration::from_millis(50)).await;

    h2_media
        .send(Message::Binary(b"client2-frame-survives".to_vec().into()))
        .await
        .unwrap();
    assert_eq!(read_wss_binary(&mut c2_media).await, b"client2-frame-survives");

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn quic_standby_host_survives_past_5s_handshake_timeout_and_pairs_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    // 1. Host connects over QUIC and registers standby Stream 0 (`conn_id = 0`).
    let (ep_h, conn_h) = connect_quic(running.quic_addr, sha, b"rp-quic-v1")
        .await
        .unwrap();
    let (mut h_send, mut h_recv) = conn_h.open_bi().await.unwrap();
    h_send
        .write_all(
            &RelayRegisterPacket {
                role: Role::Host,
                channel: Channel::Control,
                payload: RelayRegisterPayload {
                    room_id: "room-quic-standby-5s".into(),
                    relay_token: cfg.relay_token.clone(),
                    conn_id: 0,
                },
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        read_raw_rr(&mut h_recv).await.status,
        RelayStatus::RegisteredWaiting
    );

    // 2. Idle > 5.5s (strictly past HANDSHAKE_TIMEOUT = 5s) with NO Stream 1 opened!
    //    Previously `handle_quic_connection` fired `handshake_timeout` at t=5s and killed standby.
    tokio::time::sleep(Duration::from_millis(5_600)).await;

    // 3. Client arrives after 5.6s -> Host standby MUST still be alive, receive PeerPaired,
    //    and forward Control + Media traffic cleanly without any rejected_auth!
    let (ep_c, conn_c) = connect_quic(running.quic_addr, sha, b"rp-quic-v1")
        .await
        .unwrap();
    let (mut c_send, mut c_recv) = conn_c.open_bi().await.unwrap();
    c_send
        .write_all(
            &RelayRegisterPacket {
                role: Role::Client,
                channel: Channel::Control,
                payload: RelayRegisterPayload {
                    room_id: "room-quic-standby-5s".into(),
                    relay_token: cfg.relay_token.clone(),
                    conn_id: 88,
                },
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        read_raw_rr(&mut c_recv).await.status,
        RelayStatus::PeerPaired
    );

    let paired_notice = RelayReply::decode(&read_framed_quic_record(&mut h_recv).await).unwrap();
    assert_eq!(paired_notice.status, RelayStatus::PeerPaired);
    assert_eq!(paired_notice.peer_conn_id(), Some(88));

    let msg = b"standby-alive-after-5.6s";
    c_send
        .write_all(&encode_quic_record(msg).unwrap())
        .await
        .unwrap();
    assert_eq!(read_framed_quic_record(&mut h_recv).await, msg);

    // Verify Stream 1 Media opens after >5s standby idle and uses vectored forwarding cleanly.
    let (mut hm_send, mut hm_recv) = conn_h.open_bi().await.unwrap();
    hm_send
        .write_all(
            &RelayRegisterPacket {
                role: Role::Host,
                channel: Channel::Media,
                payload: RelayRegisterPayload {
                    room_id: "room-quic-standby-5s".into(),
                    relay_token: cfg.relay_token.clone(),
                    conn_id: 88,
                },
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        read_raw_rr(&mut hm_recv).await.status,
        RelayStatus::RegisteredWaiting
    );

    let (mut cm_send, mut cm_recv) = conn_c.open_bi().await.unwrap();
    cm_send
        .write_all(
            &RelayRegisterPacket {
                role: Role::Client,
                channel: Channel::Media,
                payload: RelayRegisterPayload {
                    room_id: "room-quic-standby-5s".into(),
                    relay_token: cfg.relay_token.clone(),
                    conn_id: 88,
                },
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        read_raw_rr(&mut cm_recv).await.status,
        RelayStatus::MediaBound
    );

    let frame = vec![0xABu8; 70_000];
    hm_send
        .write_all(&encode_quic_record(&frame).unwrap())
        .await
        .unwrap();
    assert_eq!(read_framed_quic_record(&mut cm_recv).await, frame);

    conn_h.close(0u32.into(), b"done");
    conn_c.close(0u32.into(), b"done");
    ep_h.wait_idle().await;
    ep_c.wait_idle().await;

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn geo_policy_directory_toggle_persists_to_toml_and_reports_health() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, cfg_path) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    // 1. Admin GET /health exposes initial geo fields.
    let mut http = TcpStream::connect(running.admin_addr).await.unwrap();
    http.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut raw_http = Vec::new();
    http.read_to_end(&mut raw_http).await.unwrap();
    let body_pos = raw_http.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let health: serde_json::Value = serde_json::from_slice(&raw_http[body_pos..]).unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["geo_policy_configured"], "auto");
    assert_eq!(health["geo_policy_effective"], "allow_all");
    assert_eq!(health["vps_region"], "local");
    assert_eq!(health["geo_blocked_total"], 0);

    // 2. Legacy relay.toml without geo_* fields deserializes cleanly (100% backwards compat).
    let raw_toml = std::fs::read_to_string(&cfg_path).unwrap();
    let legacy_toml: String = raw_toml
        .lines()
        .filter(|l| !l.starts_with("geo_") && !l.starts_with("cn_cidr_path"))
        .collect::<Vec<_>>()
        .join("\n");
    let parsed_legacy: RelayConfig = toml::from_str(&legacy_toml).unwrap();
    assert_eq!(
        parsed_legacy.geo_policy,
        relay_server::geo::GeoPolicyMode::Auto
    );
    assert!(parsed_legacy.geo_allow_cidrs.is_empty());
    assert!(parsed_legacy.cn_cidr_path.is_none());

    // 3. /v1/directory wrong token rejected, then get_geo_policy succeeds.
    let mut ws_bad = connect_wss_path(running.wss_addr, sha, "/v1/directory")
        .await
        .unwrap();
    ws_bad
        .send(Message::Text(
            serde_json::json!({
                "relay_token": "wrong-token",
                "action": "get_geo_policy",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    if let Some(Ok(Message::Text(t))) = ws_bad.next().await {
        let v: serde_json::Value = serde_json::from_str(t.as_ref()).unwrap();
        assert_eq!(v["ok"], false);
    } else {
        panic!("expected rejection response for invalid token");
    }

    let mut ws_get = connect_wss_path(running.wss_addr, sha, "/v1/directory")
        .await
        .unwrap();
    ws_get
        .send(Message::Text(
            serde_json::json!({
                "relay_token": cfg.relay_token,
                "action": "get_geo_policy",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let msg = ws_get.next().await.unwrap().unwrap();
    let txt = match msg {
        Message::Text(t) => t,
        other => panic!("unexpected ws msg: {other:?}"),
    };
    let get_resp: serde_json::Value = serde_json::from_str(txt.as_ref()).unwrap();
    assert_eq!(get_resp["ok"], true);
    assert_eq!(get_resp["configured"], "auto");
    assert_eq!(get_resp["effective"], "allow_all");
    assert_eq!(get_resp["vps_region"], "local");
    assert!(get_resp["cn_v4_ranges"].as_u64().unwrap() > 3_000);
    assert!(get_resp["cn_v6_ranges"].as_u64().unwrap() > 1_000);

    // 4. set_geo_policy -> "block_cn" updates live state AND persists atomically to relay.toml.
    let mut ws_set = connect_wss_path(running.wss_addr, sha, "/v1/directory")
        .await
        .unwrap();
    ws_set
        .send(Message::Text(
            serde_json::json!({
                "relay_token": cfg.relay_token,
                "action": "set_geo_policy",
                "policy": "block_cn",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let set_msg = ws_set.next().await.unwrap().unwrap();
    let set_txt = match set_msg {
        Message::Text(t) => t,
        other => panic!("unexpected ws msg: {other:?}"),
    };
    let set_resp: serde_json::Value = serde_json::from_str(set_txt.as_ref()).unwrap();
    assert_eq!(set_resp["ok"], true);
    assert_eq!(set_resp["configured"], "block_cn");
    assert_eq!(set_resp["effective"], "block_cn");

    let reloaded = RelayConfig::load(&cfg_path).unwrap();
    assert_eq!(
        reloaded.geo_policy,
        relay_server::geo::GeoPolicyMode::BlockCn
    );

    // 5. Invalid policy rejected cleanly without mutating live config.
    let mut ws_invalid = connect_wss_path(running.wss_addr, sha, "/v1/directory")
        .await
        .unwrap();
    ws_invalid
        .send(Message::Text(
            serde_json::json!({
                "relay_token": cfg.relay_token,
                "action": "set_geo_policy",
                "policy": "bogus_mode",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let inv_msg = ws_invalid.next().await.unwrap().unwrap();
    let inv_txt = match inv_msg {
        Message::Text(t) => t,
        other => panic!("unexpected ws msg: {other:?}"),
    };
    let inv_resp: serde_json::Value = serde_json::from_str(inv_txt.as_ref()).unwrap();
    assert_eq!(inv_resp["ok"], false);
    assert_eq!(
        running.hub.geo_policy_status().configured,
        relay_server::geo::GeoPolicyMode::BlockCn
    );

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn directory_negotiates_256k_preview_cap_and_highest_watcher_quality() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _cfg_path) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    // 1. Host announces -> receives max_preview_bytes = 262144 and preview_watch = false.
    let mut host_ws = connect_wss_path(running.wss_addr, sha, "/v1/directory")
        .await
        .unwrap();
    host_ws
        .send(Message::Text(
            serde_json::json!({
                "relay_token": cfg.relay_token,
                "action": "announce_host",
                "room_id": "room-256k",
                "host_name": "PC",
                "host_id_pub_hex": "aa".repeat(32),
                "width": 2560,
                "height": 1600,
                "fps": 60,
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let ack_txt = match host_ws.next().await.unwrap().unwrap() {
        Message::Text(t) => t,
        other => panic!("unexpected host ack: {other:?}"),
    };
    let ack: serde_json::Value = serde_json::from_str(ack_txt.as_ref()).unwrap();
    assert_eq!(ack["ok"], true);
    assert_eq!(ack["max_preview_bytes"], 262_144);
    assert_eq!(ack["preview_watch"], false);

    // 2. Watcher subscribes with preview_quality = "ultra" -> host gets preview_watch event.
    let mut watch_ws = connect_wss_path(running.wss_addr, sha, "/v1/directory")
        .await
        .unwrap();
    watch_ws
        .send(Message::Text(
            serde_json::json!({
                "relay_token": cfg.relay_token,
                "action": "watch_directory",
                "preview_quality": "ultra",
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let _hosts_msg = watch_ws.next().await.unwrap().unwrap();

    let pw_txt = match host_ws.next().await.unwrap().unwrap() {
        Message::Text(t) => t,
        other => panic!("unexpected preview_watch msg: {other:?}"),
    };
    let pw: serde_json::Value = serde_json::from_str(pw_txt.as_ref()).unwrap();
    assert_eq!(pw["event"], "preview_watch");
    assert_eq!(pw["active"], true);
    assert_eq!(pw["max_preview_bytes"], 262_144);
    assert_eq!(pw["preview_quality"], "ultra");

    // 3. ~200 KiB base64 preview_frame is accepted and broadcast to watcher.
    let big_b64 = "A".repeat(200 * 1024);
    host_ws
        .send(Message::Text(
            serde_json::json!({
                "relay_token": cfg.relay_token,
                "action": "preview_frame",
                "room_id": "room-256k",
                "screen_state": "active",
                "locked": false,
                "width": 960,
                "height": 600,
                "captured_at_ms": 1_700_000_000_123u64,
                "preview_b64": big_b64,
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let p_ack_txt = match host_ws.next().await.unwrap().unwrap() {
        Message::Text(t) => t,
        other => panic!("unexpected preview ack: {other:?}"),
    };
    let p_ack: serde_json::Value = serde_json::from_str(p_ack_txt.as_ref()).unwrap();
    assert_eq!(p_ack["ok"], true);

    let bcast_txt = match watch_ws.next().await.unwrap().unwrap() {
        Message::Text(t) => t,
        other => panic!("unexpected watcher preview: {other:?}"),
    };
    let bcast: serde_json::Value = serde_json::from_str(bcast_txt.as_ref()).unwrap();
    assert_eq!(bcast["event"], "preview");
    assert_eq!(bcast["preview"]["preview_b64"].as_str().unwrap().len(), 200 * 1024);

    // 4. Oversized (> MAX_PREVIEW_B64_LEN) preview_frame is rejected cleanly.
    let too_big = "B".repeat(relay_server::hub::MAX_PREVIEW_B64_LEN + 64);
    host_ws
        .send(Message::Text(
            serde_json::json!({
                "relay_token": cfg.relay_token,
                "action": "preview_frame",
                "room_id": "room-256k",
                "screen_state": "active",
                "locked": false,
                "width": 960,
                "height": 600,
                "captured_at_ms": 1_700_000_000_124u64,
                "preview_b64": too_big,
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
    let rej_txt = match host_ws.next().await.unwrap().unwrap() {
        Message::Text(t) => t,
        other => panic!("unexpected reject msg: {other:?}"),
    };
    let rej: serde_json::Value = serde_json::from_str(rej_txt.as_ref()).unwrap();
    assert_eq!(rej["ok"], false);

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn quic_0rtt_resumption_and_unreliable_datagram_media_forwarding() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let sha = cfg.tls_sha256_bytes().unwrap();

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedSha256Verifier { expected: sha }))
        .with_no_client_auth();
    tls_cfg.alpn_protocols = vec![b"rp-quic-v1".to_vec()];
    tls_cfg.enable_early_data = true;
    tls_cfg.resumption = rustls::client::Resumption::in_memory_sessions(16);
    let mut client_cfg = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(tls_cfg)).unwrap(),
    ));
    let mut tcfg = quinn::TransportConfig::default();
    tcfg.datagram_receive_buffer_size(Some(1024 * 1024));
    tcfg.datagram_send_buffer_size(1024 * 1024);
    client_cfg.transport_config(Arc::new(tcfg));

    let mut host_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    host_ep.set_default_client_config(client_cfg.clone());
    let mut client_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    client_ep.set_default_client_config(client_cfg);

    // 1. Initial connection warms TLS 1.3 session ticket cache on `client_ep`.
    let warm_conn = client_ep
        .connect(running.quic_addr, "127.0.0.1")
        .unwrap()
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    warm_conn.close(0u32.into(), b"warmup_done");
    drop(warm_conn);

    // 2. Host pairs Control + Media on QUIC.
    let host_conn = host_ep
        .connect(running.quic_addr, "127.0.0.1")
        .unwrap()
        .await
        .unwrap();
    let (mut h_cs, mut h_cr) = host_conn.open_bi().await.unwrap();
    h_cs.write_all(
        &RelayRegisterPacket {
            role: Role::Host,
            channel: Channel::Control,
            payload: RelayRegisterPayload {
                room_id: "room-0rtt-dg".into(),
                relay_token: cfg.relay_token.clone(),
                conn_id: 77,
            },
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    let mut hdr = [0u8; RELAY_REPLY_HEADER_LEN];
    h_cr.read_exact(&mut hdr).await.unwrap();
    let msg_len = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
    let mut tail = vec![0u8; msg_len];
    if msg_len > 0 {
        h_cr.read_exact(&mut tail).await.unwrap();
    }
    let mut full = hdr.to_vec();
    full.extend_from_slice(&tail);
    assert_eq!(RelayReply::decode(&full).unwrap().status, RelayStatus::RegisteredWaiting);

    // 3. Client reconnects using 0-RTT early data!
    let connecting = client_ep.connect(running.quic_addr, "127.0.0.1").unwrap();
    let (client_conn, zero_rtt_accepted) = connecting
        .into_0rtt()
        .expect("expected 0-RTT session ticket resumption after warmup");
    let (mut c_cs, mut c_cr) = client_conn.open_bi().await.unwrap();
    c_cs.write_all(
        &RelayRegisterPacket {
            role: Role::Client,
            channel: Channel::Control,
            payload: RelayRegisterPayload {
                room_id: "room-0rtt-dg".into(),
                relay_token: cfg.relay_token.clone(),
                conn_id: 77,
            },
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    let mut hdr = [0u8; RELAY_REPLY_HEADER_LEN];
    c_cr.read_exact(&mut hdr).await.unwrap();
    let msg_len = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
    let mut tail = vec![0u8; msg_len];
    if msg_len > 0 {
        c_cr.read_exact(&mut tail).await.unwrap();
    }
    let mut full = hdr.to_vec();
    full.extend_from_slice(&tail);
    assert_eq!(RelayReply::decode(&full).unwrap().status, RelayStatus::PeerPaired);
    assert!(zero_rtt_accepted.await, "server must accept 0-RTT early data");

    // 4. Bind Media streams on both sides so relay links `quic_media_peers`.
    let (mut h_ms, mut h_mr) = host_conn.open_bi().await.unwrap();
    h_ms.write_all(
        &RelayRegisterPacket {
            role: Role::Host,
            channel: Channel::Media,
            payload: RelayRegisterPayload {
                room_id: "room-0rtt-dg".into(),
                relay_token: cfg.relay_token.clone(),
                conn_id: 77,
            },
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    let mut hdr = [0u8; RELAY_REPLY_HEADER_LEN];
    h_mr.read_exact(&mut hdr).await.unwrap();
    let msg_len = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
    if msg_len > 0 {
        let mut t = vec![0u8; msg_len];
        h_mr.read_exact(&mut t).await.unwrap();
    }

    let (mut c_ms, mut c_mr) = client_conn.open_bi().await.unwrap();
    c_ms.write_all(
        &RelayRegisterPacket {
            role: Role::Client,
            channel: Channel::Media,
            payload: RelayRegisterPayload {
                room_id: "room-0rtt-dg".into(),
                relay_token: cfg.relay_token.clone(),
                conn_id: 77,
            },
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    let mut hdr = [0u8; RELAY_REPLY_HEADER_LEN];
    c_mr.read_exact(&mut hdr).await.unwrap();
    let msg_len = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
    if msg_len > 0 {
        let mut t = vec![0u8; msg_len];
        c_mr.read_exact(&mut t).await.unwrap();
    }

    // 5. Host sends an unreliable RFC 9221 datagram -> client receives it unmodified!
    let sample = bytes::Bytes::from_static(b"RD\x00\x01\x00\x00\x00\x00\x00\x01\x00\x00\x00\x05hello");
    host_conn.send_datagram(sample.clone()).unwrap();
    let received = tokio::time::timeout(Duration::from_secs(2), client_conn.read_datagram())
        .await
        .expect("datagram relay timeout")
        .unwrap();
    assert_eq!(received, sample);

    host_ep.wait_idle().await;
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn dual_stack_ipv6_wss_directory_and_quic_cross_family_pairing() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("relay.toml");
    let init_args = InitArgs {
        out: cfg_path.clone(),
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        quic_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)),
        admin_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        public_host: Some("127.0.0.1".to_string()),
        san: vec!["::1".to_string()],
        allow_insecure_local: false,
        force: true,
        udp_only: false,
    };
    let mut cfg = run_init(&init_args).expect("run_init succeeds");
    cfg.geo_policy = relay_server::geo::GeoPolicyMode::AllowAll;
    let running = start_relay_server(cfg.clone(), Some(cfg_path.clone()))
        .await
        .expect("start_relay_server dual-stack succeeds");

    let (Some(wss_v6), Some(quic_v6)) = (running.wss_v6_addr, running.quic_v6_addr) else {
        eprintln!("skipping IPv6 assertions: host lacks IPv6 dual-stack loopback");
        let _ = running.shutdown_tx.send(true);
        let _ = running.join_handle.await;
        return;
    };
    assert_eq!(wss_v6.port(), running.wss_addr.port());
    assert_eq!(quic_v6.port(), running.quic_addr.port());

    let sha256 = cfg.tls_sha256_bytes().unwrap();

    // 1. Verify `/v1/directory` works over IPv6 `[::1]:wss_port`.
    let wss_v6_loopback = SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), wss_v6.port());
    let mut dir_ws = connect_wss_path(wss_v6_loopback, sha256, "/v1/directory")
        .await
        .expect("IPv6 WSS /v1/directory connect");
    let watch_msg = serde_json::json!({
        "action": "watch_directory",
        "relay_token": cfg.relay_token,
        "room_id": "room-dual-stack"
    });
    dir_ws
        .send(Message::Text(watch_msg.to_string().into()))
        .await
        .unwrap();
    let reply_raw = tokio::time::timeout(Duration::from_secs(2), dir_ws.next())
        .await
        .expect("directory IPv6 reply timeout")
        .expect("directory stream open")
        .expect("directory frame ok");
    let reply_text = match reply_raw {
        Message::Text(t) => t.to_string(),
        other => panic!("expected text directory reply, got {other:?}"),
    };
    let reply_json: serde_json::Value = serde_json::from_str(&reply_text).unwrap();
    assert_eq!(reply_json["ok"], true, "unexpected reply: {reply_json}");
    let _ = dir_ws.close(None).await;

    // 2. Verify cross-family QUIC pairing: Host on IPv4 `127.0.0.1` <-> Client on IPv6 `[::1]`.
    let tls_cfg = build_tls_client_config(sha256, vec![b"rp-quic-v1".to_vec()]);
    let mut transport_cfg = quinn::TransportConfig::default();
    transport_cfg.datagram_receive_buffer_size(Some(1024 * 1024));
    transport_cfg.datagram_send_buffer_size(1024 * 1024);
    let mut client_cfg = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls_cfg).unwrap(),
    ));
    client_cfg.transport_config(Arc::new(transport_cfg));

    let mut host_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    host_ep.set_default_client_config(client_cfg.clone());
    let mut client_ep = quinn::Endpoint::client("[::]:0".parse().unwrap()).unwrap();
    client_ep.set_default_client_config(client_cfg);

    let quic_v4_loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), running.quic_addr.port());
    let quic_v6_loopback =
        SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), quic_v6.port());

    let host_conn = host_ep.connect(quic_v4_loopback, "localhost").unwrap().await.unwrap();
    let client_conn = client_ep.connect(quic_v6_loopback, "localhost").unwrap().await.unwrap();

    async fn reg_quic(
        conn: &quinn::Connection,
        role: Role,
        channel: Channel,
        token: &str,
        room: &str,
        conn_id: u64,
    ) -> (quinn::SendStream, quinn::RecvStream, RelayReply) {
        let (mut s, mut r) = conn.open_bi().await.unwrap();
        s.write_all(
            &RelayRegisterPacket {
                role,
                channel,
                payload: RelayRegisterPayload {
                    room_id: room.into(),
                    relay_token: token.into(),
                    conn_id,
                },
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap();
        let mut hdr = [0u8; RELAY_REPLY_HEADER_LEN];
        r.read_exact(&mut hdr).await.unwrap();
        let msg_len = u16::from_be_bytes([hdr[4], hdr[5]]) as usize;
        let mut full = hdr.to_vec();
        if msg_len > 0 {
            let mut tail = vec![0u8; msg_len];
            r.read_exact(&mut tail).await.unwrap();
            full.extend_from_slice(&tail);
        }
        (s, r, RelayReply::decode(&full).unwrap())
    }

    let (mut h_cs, mut h_cr, h_rep) = reg_quic(
        &host_conn,
        Role::Host,
        Channel::Control,
        &cfg.relay_token,
        "room-dual-stack",
        88,
    )
    .await;
    assert_eq!(h_rep.status, RelayStatus::RegisteredWaiting);

    let (mut c_cs, mut c_cr, c_rep) = reg_quic(
        &client_conn,
        Role::Client,
        Channel::Control,
        &cfg.relay_token,
        "room-dual-stack",
        88,
    )
    .await;
    assert_eq!(c_rep.status, RelayStatus::PeerPaired);

    // Drain Host's length-prefixed PeerPaired control notice.
    let mut len_buf = [0u8; 4];
    h_cr.read_exact(&mut len_buf).await.unwrap();
    let notice_len = u32::from_be_bytes(len_buf) as usize;
    let mut notice = vec![0u8; notice_len];
    h_cr.read_exact(&mut notice).await.unwrap();
    assert_eq!(RelayReply::decode(&notice).unwrap().status, RelayStatus::PeerPaired);

    // Exchange reliable Control payload across IPv4 Host <-> IPv6 Client.
    let ctrl_payload = b"v4-to-v6-ctrl";
    h_cs.write_all(&encode_quic_record(ctrl_payload).unwrap())
        .await
        .unwrap();
    let mut c_len = [0u8; 4];
    c_cr.read_exact(&mut c_len).await.unwrap();
    let mut c_buf = vec![0u8; u32::from_be_bytes(c_len) as usize];
    c_cr.read_exact(&mut c_buf).await.unwrap();
    assert_eq!(c_buf.as_slice(), ctrl_payload);

    let ctrl_back = b"v6-to-v4-ctrl";
    c_cs.write_all(&encode_quic_record(ctrl_back).unwrap())
        .await
        .unwrap();
    let mut h_len = [0u8; 4];
    h_cr.read_exact(&mut h_len).await.unwrap();
    let mut h_buf = vec![0u8; u32::from_be_bytes(h_len) as usize];
    h_cr.read_exact(&mut h_buf).await.unwrap();
    assert_eq!(h_buf.as_slice(), ctrl_back);

    // Bind Media streams and exchange unreliable RFC 9221 Datagram across IPv4 <-> IPv6!
    let (_h_ms, _h_mr, h_mrep) = reg_quic(
        &host_conn,
        Role::Host,
        Channel::Media,
        &cfg.relay_token,
        "room-dual-stack",
        88,
    )
    .await;
    assert_eq!(h_mrep.status, RelayStatus::RegisteredWaiting);
    let (_c_ms, _c_mr, c_mrep) = reg_quic(
        &client_conn,
        Role::Client,
        Channel::Media,
        &cfg.relay_token,
        "room-dual-stack",
        88,
    )
    .await;
    assert_eq!(c_mrep.status, RelayStatus::MediaBound);

    let sample = bytes::Bytes::from_static(b"RD\x00\x01\x00\x00\x00\x00\x00\x01\x00\x00\x00\x05v4-v6");
    host_conn.send_datagram(sample.clone()).unwrap();
    let received = tokio::time::timeout(Duration::from_secs(2), client_conn.read_datagram())
        .await
        .expect("cross-family datagram relay timeout")
        .unwrap();
    assert_eq!(received, sample);

    host_ep.close(0u32.into(), b"done");
    client_ep.close(0u32.into(), b"done");
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn noise_only_single_port_0rtt_silent_drop_dir_preview_migration_and_dgram() {
    use core_proto::{
        derive_psk_bytes, initiate_0rtt, random_session_id, NoiseDataCipher,
        RelAckFrame, RelDataFrame, ReliableStreamEndpoint, NOISE_DIR_EARLY_PREFIX,
        NOISE_INNER_MEDIA_DGRAM, NOISE_INNER_REL_ACK, NOISE_INNER_REL_DATA,
        NOISE_STREAM_CONTROL_OR_DIR, NOISE_STREAM_RELIABLE_MEDIA,
    };
    use relay_server::cli::{run_show_key, ShowKeyArgs};
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    let dir = tempfile::tempdir().unwrap();

    // 1. Verify legacy -> noise_only in-place migration via `run_show_key --migrate-udp-only`.
    let legacy_path = dir.path().join("legacy.toml");
    let _legacy = run_init(&InitArgs {
        out: legacy_path.clone(),
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        quic_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        admin_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        public_host: Some("relay.example.test".into()),
        san: vec![],
        allow_insecure_local: false,
        force: true,
        udp_only: false,
    })
    .unwrap();
    let (migrated, key_uri, udp_uri) = run_show_key(&ShowKeyArgs {
        config: legacy_path.clone(),
        migrate_udp_only: true,
    })
    .unwrap();
    assert!(migrated.noise_only);
    assert!(key_uri.starts_with("rp-key://v1/"));
    assert!(udp_uri.starts_with("rp-udp://v1/"));

    // 2. Initialize pure single-port `noise_only` relay (no TLS cert files generated).
    let noise_dir = dir.path().join("noise_only");
    std::fs::create_dir_all(&noise_dir).unwrap();
    let cfg_path = noise_dir.join("noise.toml");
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
    assert!(cfg.noise_only);
    assert!(cfg.cert_path.is_empty());
    assert!(cfg.key_path.is_empty());
    assert!(!noise_dir.join("relay.crt").exists());
    assert!(!noise_dir.join("relay.key").exists());
    cfg.geo_policy = relay_server::geo::GeoPolicyMode::AllowAll;
    let running = start_relay_server(cfg.clone(), Some(cfg_path.clone()))
        .await
        .expect("start_relay_server noise_only succeeds");
    assert_eq!(running.wss_addr.port(), running.quic_addr.port());
    if let Some(wss_v6) = running.wss_v6_addr {
        assert_eq!(wss_v6.port(), running.quic_addr.port());
    }

    let (_, server_pub) = cfg.noise_keypair().unwrap();
    let psk = derive_psk_bytes(&cfg.relay_token);
    let srv_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), running.quic_addr.port());

    // 3. Wrong-PSK `PKT_INIT_0RTT` MUST receive 0 bytes (silent drop).
    let probe_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (_bad_pending, bad_pkt) =
        initiate_0rtt(&server_pub, &[0xEEu8; 32], random_session_id(), now_ms(), b"DIR:{}").unwrap();
    probe_sock.send_to(&bad_pkt, srv_v4).await.unwrap();
    let mut buf = [0u8; 2048];
    let drop_res = tokio::time::timeout(Duration::from_millis(120), probe_sock.recv_from(&mut buf)).await;
    assert!(drop_res.is_err(), "wrong-PSK packet must be silently dropped");

    // 4. Valid 0-RTT directory `announce_host` (platform = android) + replay silent drop.
    let ann_json = serde_json::json!({
        "action": "announce_host",
        "room_id": "room-android-0rtt",
        "host_name": "Hotspot-Phone",
        "host_id_pub_hex": "11".repeat(32),
        "width": 1080,
        "height": 2400,
        "fps": 60,
        "platform": "android",
    })
    .to_string();
    let mut early = Vec::from(NOISE_DIR_EARLY_PREFIX);
    early.extend_from_slice(ann_json.as_bytes());
    let ann_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (ann_pending, ann_init) =
        initiate_0rtt(&server_pub, &psk, random_session_id(), now_ms(), &early).unwrap();
    ann_sock.send_to(&ann_init, srv_v4).await.unwrap();
    let (n, _) = tokio::time::timeout(Duration::from_secs(2), ann_sock.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let (ann_keys, _, ann_resp) = ann_pending.complete_handshake(&buf[..n]).unwrap();
    let ann_reply: serde_json::Value = serde_json::from_slice(&ann_resp).unwrap();
    assert_eq!(ann_reply["ok"], true);

    // Replay exact same `ann_init` -> MUST receive 0 bytes!
    probe_sock.send_to(&ann_init, srv_v4).await.unwrap();
    let replay_drop = tokio::time::timeout(Duration::from_millis(120), probe_sock.recv_from(&mut buf)).await;
    assert!(replay_drop.is_err(), "replayed PKT_INIT_0RTT must be silently dropped");

    // Upload a 200 KiB encrypted preview payload over chunked stream 0 and watch it cleanly.
    let mut ann_cipher = NoiseDataCipher::new(ann_keys);
    let mut ann_stream = ReliableStreamEndpoint::new(NOISE_STREAM_CONTROL_OR_DIR);
    let fake_preview_b64 = "A".repeat(200 * 1024);
    let prev_json = serde_json::json!({
        "action": "preview_frame",
        "room_id": "room-android-0rtt",
        "width": 540,
        "height": 1200,
        "screen_state": "active",
        "locked": false,
        "preview_b64": fake_preview_b64,
    })
    .to_string();
    let mut prev_msg = Vec::from(NOISE_DIR_EARLY_PREFIX);
    prev_msg.extend_from_slice(prev_json.as_bytes());
    ann_stream.queue_message(&prev_msg).unwrap();
    let mut got_preview_ack = false;
    let deadline = Instant::now() + Duration::from_secs(4);
    while !got_preview_ack && Instant::now() < deadline {
        for raw in ann_stream.drain_send_packets(Instant::now(), 64) {
            let pkt = ann_cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw).unwrap();
            ann_sock.send_to(&pkt, srv_v4).await.unwrap();
        }
        if let Ok(Ok((len, _))) =
            tokio::time::timeout(Duration::from_millis(30), ann_sock.recv_from(&mut buf)).await
        {
            if let Ok((inner, body)) = ann_cipher.decrypt_packet(&buf[..len], Instant::now()) {
                match inner {
                    NOISE_INNER_REL_ACK => {
                        if let Some(ack) = RelAckFrame::decode(&body) {
                            for r in ann_stream.on_ack(ack, Instant::now()) {
                                let p = ann_cipher.encrypt_packet(NOISE_INNER_REL_DATA, &r).unwrap();
                                ann_sock.send_to(&p, srv_v4).await.unwrap();
                            }
                        }
                    }
                    NOISE_INNER_REL_DATA => {
                        if let Some(frame) = RelDataFrame::decode(&body) {
                            let _ = ann_stream.on_data(frame);
                            while let Some(msg) = ann_stream.pop_message() {
                                let v: serde_json::Value = serde_json::from_slice(&msg).unwrap();
                                if v["ok"] == true {
                                    got_preview_ack = true;
                                }
                            }
                            if let Some(ack) = ann_stream.take_ack_if_dirty(0) {
                                let p = ann_cipher.encrypt_packet(NOISE_INNER_REL_ACK, &ack.encode()).unwrap();
                                ann_sock.send_to(&p, srv_v4).await.unwrap();
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    assert!(got_preview_ack, "200 KiB chunked preview upload must be acked");
    let previews = running.hub.list_host_previews();
    assert_eq!(previews.len(), 1);
    assert_eq!(previews[0].preview_b64.as_ref().unwrap().len(), 200 * 1024);

    // 5. Verify 0-RTT `list_hosts` reports `platform = "android"`.
    let mut list_early = Vec::from(NOISE_DIR_EARLY_PREFIX);
    list_early.extend_from_slice(br#"{"action":"list_hosts"}"#);
    let list_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (lp, linit) = initiate_0rtt(&server_pub, &psk, random_session_id(), now_ms(), &list_early).unwrap();
    list_sock.send_to(&linit, srv_v4).await.unwrap();
    let (ln, _) = tokio::time::timeout(Duration::from_secs(2), list_sock.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let (_, _, list_resp) = lp.complete_handshake(&buf[..ln]).unwrap();
    let list_json: serde_json::Value = serde_json::from_slice(&list_resp).unwrap();
    assert_eq!(list_json["ok"], true);
    assert_eq!(list_json["hosts"][0]["platform"], "android");

    // 6. Verify 0-RTT session pairing + cross-family IPv4 <-> IPv6 (when available) + NAT roam + media dgram!
    let host_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (client_sock, client_srv) = match (running.quic_v6_addr, tokio::net::UdpSocket::bind("[::]:0").await) {
        (Some(v6), Ok(cs)) => (cs, SocketAddr::new(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), v6.port())),
        _ => (tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap(), srv_v4),
    };
    let h_reg = RelayRegisterPacket {
        role: Role::Host,
        channel: Channel::Control,
        payload: RelayRegisterPayload {
            room_id: "room-noise-pair".into(),
            relay_token: cfg.relay_token.clone(),
            conn_id: 91,
        },
    }
    .encode()
    .unwrap();
    let (hp, hinit) = initiate_0rtt(&server_pub, &psk, random_session_id(), now_ms(), &h_reg).unwrap();
    host_sock.send_to(&hinit, srv_v4).await.unwrap();
    let (hn, _) = tokio::time::timeout(Duration::from_secs(2), host_sock.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let (h_keys, _, h_early) = hp.complete_handshake(&buf[..hn]).unwrap();
    assert_eq!(RelayReply::decode(&h_early).unwrap().status, RelayStatus::RegisteredWaiting);

    let c_reg = RelayRegisterPacket {
        role: Role::Client,
        channel: Channel::Control,
        payload: RelayRegisterPayload {
            room_id: "room-noise-pair".into(),
            relay_token: cfg.relay_token.clone(),
            conn_id: 91,
        },
    }
    .encode()
    .unwrap();
    let (cp, cinit) = initiate_0rtt(&server_pub, &psk, random_session_id(), now_ms(), &c_reg).unwrap();
    client_sock.send_to(&cinit, client_srv).await.unwrap();
    let (cn, _) = tokio::time::timeout(Duration::from_secs(2), client_sock.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let (c_keys, _, c_early) = cp.complete_handshake(&buf[..cn]).unwrap();
    assert_eq!(RelayReply::decode(&c_early).unwrap().status, RelayStatus::PeerPaired);

    let mut h_cipher = NoiseDataCipher::new(h_keys);
    let mut c_cipher = NoiseDataCipher::new(c_keys);
    let mut h_m = ReliableStreamEndpoint::new(NOISE_STREAM_RELIABLE_MEDIA);
    let mut c_m = ReliableStreamEndpoint::new(NOISE_STREAM_RELIABLE_MEDIA);
    let hm_reg = RelayRegisterPacket {
        role: Role::Host,
        channel: Channel::Media,
        payload: RelayRegisterPayload {
            room_id: "room-noise-pair".into(),
            relay_token: cfg.relay_token.clone(),
            conn_id: 91,
        },
    }
    .encode()
    .unwrap();
    let cm_reg = RelayRegisterPacket {
        role: Role::Client,
        channel: Channel::Media,
        payload: RelayRegisterPayload {
            room_id: "room-noise-pair".into(),
            relay_token: cfg.relay_token.clone(),
            conn_id: 91,
        },
    }
    .encode()
    .unwrap();
    h_m.queue_message(&hm_reg).unwrap();
    for raw in h_m.drain_send_packets(Instant::now(), 8) {
        let p = h_cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw).unwrap();
        host_sock.send_to(&p, srv_v4).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    c_m.queue_message(&cm_reg).unwrap();
    for raw in c_m.drain_send_packets(Instant::now(), 8) {
        let p = c_cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw).unwrap();
        client_sock.send_to(&p, client_srv).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(60)).await;

    // NAT roaming: bind a brand-new host UDP port and send media datagram straight through!
    let roamed_host_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let payload = b"noise-roam-dgram-ok";
    let dgram_pkt = h_cipher.encrypt_packet(NOISE_INNER_MEDIA_DGRAM, payload).unwrap();
    roamed_host_sock.send_to(&dgram_pkt, srv_v4).await.unwrap();

    let mut got_dgram = false;
    let dg_deadline = Instant::now() + Duration::from_secs(2);
    while !got_dgram && Instant::now() < dg_deadline {
        if let Ok(Ok((len, _))) =
            tokio::time::timeout(Duration::from_millis(100), client_sock.recv_from(&mut buf)).await
        {
            if let Ok((NOISE_INNER_MEDIA_DGRAM, body)) =
                c_cipher.decrypt_packet(&buf[..len], Instant::now())
            {
                assert_eq!(body.as_slice(), payload);
                got_dgram = true;
            }
        }
    }
    assert!(got_dgram, "roamed Host media datagram must reach Client");

    // Keepalive echo: relay-server MUST reply to NOISE_INNER_KEEPALIVE so idle standby peers
    // refresh `last_rx` indefinitely instead of hitting client `NOISE_IDLE_TIMEOUT`.
    let ka_pkt = h_cipher
        .encrypt_packet(core_proto::NOISE_INNER_KEEPALIVE, &[])
        .unwrap();
    roamed_host_sock.send_to(&ka_pkt, srv_v4).await.unwrap();
    let mut got_ka = false;
    let ka_deadline = Instant::now() + Duration::from_secs(2);
    while !got_ka && Instant::now() < ka_deadline {
        if let Ok(Ok((len, _))) =
            tokio::time::timeout(Duration::from_millis(100), roamed_host_sock.recv_from(&mut buf))
                .await
        {
            if let Ok((core_proto::NOISE_INNER_KEEPALIVE, body)) =
                h_cipher.decrypt_packet(&buf[..len], Instant::now())
            {
                assert!(body.is_empty());
                got_ka = true;
            }
        }
    }
    assert!(got_ka, "relay-server must echo NOISE_INNER_KEEPALIVE to refresh idle standby last_rx");

    // 2-byte keepalive loss telemetry: peer-reported loss permille must propagate end-to-end.
    let loss_ka_pkt = h_cipher
        .encrypt_packet(core_proto::NOISE_INNER_KEEPALIVE, &125u16.to_be_bytes())
        .unwrap();
    roamed_host_sock.send_to(&loss_ka_pkt, srv_v4).await.unwrap();
    let mut got_loss_echo = false;
    let loss_deadline = Instant::now() + Duration::from_secs(2);
    while !got_loss_echo && Instant::now() < loss_deadline {
        if let Ok(Ok((len, _))) =
            tokio::time::timeout(Duration::from_millis(100), roamed_host_sock.recv_from(&mut buf))
                .await
        {
            if let Ok((core_proto::NOISE_INNER_KEEPALIVE, body)) =
                h_cipher.decrypt_packet(&buf[..len], Instant::now())
            {
                if body.len() == 2 {
                    let reported = u16::from_be_bytes([body[0], body[1]]);
                    assert!(reported == 0 || reported >= 125, "unexpected loss echo {reported}");
                    got_loss_echo = true;
                }
            }
        }
    }
    assert!(got_loss_echo, "relay-server must reply with 2-byte loss telemetry for telemetry keepalives");

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn noise_udp_empty_token_and_psk_hex_register_control_and_media() {
    use std::time::Instant;
    use core_proto::{
        derive_psk_bytes, initiate_0rtt, random_session_id, NoiseDataCipher, RelDataFrame,
        RelayRegisterPayload, ReliableStreamEndpoint, NOISE_INNER_REL_DATA,
        NOISE_STREAM_RELIABLE_MEDIA,
    };

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("noise-auth.toml");
    let mut cfg = run_init(&InitArgs {
        out: cfg_path.clone(),
        listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        quic_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        admin_listen: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        public_host: Some("127.0.0.1".into()),
        san: vec![],
        allow_insecure_local: false,
        force: true,
        udp_only: true,
    })
    .unwrap();
    // Use a non-64-hex token so derived psk_hex strictly differs from raw relay_token.
    cfg.relay_token = "custom-noise-passphrase-v1".into();
    cfg.geo_policy = relay_server::geo::GeoPolicyMode::AllowAll;
    cfg.write_atomic(&cfg_path).unwrap();
    let running = start_relay_server(cfg.clone(), Some(cfg_path.clone()))
        .await
        .expect("start_relay_server noise_only");
    let (_, server_pub) = cfg.noise_keypair().unwrap();
    let psk = derive_psk_bytes(&cfg.relay_token);
    let psk_hex = hex::encode(psk);
    assert_ne!(psk_hex, cfg.relay_token);
    let srv_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), running.quic_addr.port());
    let mut buf = [0u8; 2048];

    // Host registers Control with empty relay_token (rp-key:// client mode).
    let h_ctrl_pkt = RelayRegisterPacket {
        role: Role::Host,
        channel: Channel::Control,
        payload: RelayRegisterPayload {
            room_id: "room-psk-auth".into(),
            relay_token: String::new(),
            conn_id: 0,
        },
    }
    .encode()
    .unwrap();
    let h_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (h_pending, h_init) =
        initiate_0rtt(&server_pub, &psk, random_session_id(), now_ms(), &h_ctrl_pkt).unwrap();
    h_sock.send_to(&h_init, srv_v4).await.unwrap();
    let (n, _) = tokio::time::timeout(Duration::from_secs(2), h_sock.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let (h_keys, _, h_resp) = h_pending.complete_handshake(&buf[..n]).unwrap();
    let h_reply = RelayReply::decode(&h_resp).unwrap();
    assert_eq!(h_reply.status, RelayStatus::RegisteredWaiting);

    // Client registers Control with derived psk_hex (RelayConfig::to_endpoint_config format).
    let c_ctrl_pkt = RelayRegisterPacket {
        role: Role::Client,
        channel: Channel::Control,
        payload: RelayRegisterPayload {
            room_id: "room-psk-auth".into(),
            relay_token: psk_hex.clone(),
            conn_id: 7,
        },
    }
    .encode()
    .unwrap();
    let c_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (c_pending, c_init) =
        initiate_0rtt(&server_pub, &psk, random_session_id(), now_ms(), &c_ctrl_pkt).unwrap();
    c_sock.send_to(&c_init, srv_v4).await.unwrap();
    let (n, _) = tokio::time::timeout(Duration::from_secs(2), c_sock.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let (c_keys, _, c_resp) = c_pending.complete_handshake(&buf[..n]).unwrap();
    let c_reply = RelayReply::decode(&c_resp).unwrap();
    assert_eq!(c_reply.status, RelayStatus::PeerPaired);

    // Both Host (empty token) and Client (psk_hex) bind Media over stream1 -> MediaBound.
    let mut h_cipher = NoiseDataCipher::new(h_keys);
    let mut c_cipher = NoiseDataCipher::new(c_keys);
    let mut h_m = ReliableStreamEndpoint::new(NOISE_STREAM_RELIABLE_MEDIA);
    let mut c_m = ReliableStreamEndpoint::new(NOISE_STREAM_RELIABLE_MEDIA);
    h_m.queue_message(
        &RelayRegisterPacket {
            role: Role::Host,
            channel: Channel::Media,
            payload: RelayRegisterPayload {
                room_id: "room-psk-auth".into(),
                relay_token: String::new(),
                conn_id: 0,
            },
        }
        .encode()
        .unwrap(),
    )
    .unwrap();
    c_m.queue_message(
        &RelayRegisterPacket {
            role: Role::Client,
            channel: Channel::Media,
            payload: RelayRegisterPayload {
                room_id: "room-psk-auth".into(),
                relay_token: psk_hex,
                conn_id: 7,
            },
        }
        .encode()
        .unwrap(),
    )
    .unwrap();
    for raw in h_m.drain_send_packets(Instant::now(), 8) {
        let p = h_cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw).unwrap();
        h_sock.send_to(&p, srv_v4).await.unwrap();
    }
    let mut h_media_ok = false;
    let dl = Instant::now() + Duration::from_secs(2);
    while !h_media_ok && Instant::now() < dl {
        if let Ok(Ok((len, _))) =
            tokio::time::timeout(Duration::from_millis(100), h_sock.recv_from(&mut buf)).await
        {
            if let Ok((NOISE_INNER_REL_DATA, body)) =
                h_cipher.decrypt_packet(&buf[..len], Instant::now())
            {
                if let Some(frame) = RelDataFrame::decode(&body) {
                    if frame.stream_id == NOISE_STREAM_RELIABLE_MEDIA && h_m.on_data(frame).is_ok()
                    {
                        while let Some(msg) = h_m.pop_message() {
                            let rep = RelayReply::decode(&msg).unwrap();
                            assert_eq!(rep.status, RelayStatus::RegisteredWaiting);
                            h_media_ok = true;
                        }
                    }
                }
            }
        }
    }
    assert!(h_media_ok, "empty-token Host Media registration must succeed");

    for raw in c_m.drain_send_packets(Instant::now(), 8) {
        let p = c_cipher.encrypt_packet(NOISE_INNER_REL_DATA, &raw).unwrap();
        c_sock.send_to(&p, srv_v4).await.unwrap();
    }
    let mut c_media_bound = false;
    let dl = Instant::now() + Duration::from_secs(2);
    while !c_media_bound && Instant::now() < dl {
        if let Ok(Ok((len, _))) =
            tokio::time::timeout(Duration::from_millis(100), c_sock.recv_from(&mut buf)).await
        {
            if let Ok((NOISE_INNER_REL_DATA, body)) =
                c_cipher.decrypt_packet(&buf[..len], Instant::now())
            {
                if let Some(frame) = RelDataFrame::decode(&body) {
                    if frame.stream_id == NOISE_STREAM_RELIABLE_MEDIA && c_m.on_data(frame).is_ok()
                    {
                        while let Some(msg) = c_m.pop_message() {
                            let rep = RelayReply::decode(&msg).unwrap();
                            assert_eq!(rep.status, RelayStatus::MediaBound);
                            c_media_bound = true;
                        }
                    }
                }
            }
        }
    }
    assert!(c_media_bound, "psk_hex Client Media registration must bind");

    // Non-kicking rotate-token refreshes Noise-UDP active_psk immediately and returns key_uri!
    let old_psk = psk;
    let orig_disk = RelayConfig::load(&cfg_path).unwrap();
    let rotate_req = format!(
        "POST /admin/rotate-token HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: 23\r\nConnection: close\r\n\r\n{{\"kick_existing\":false}}",
        cfg.admin_secret
    );
    let (status, body) = raw_http_request(running.admin_addr, &rotate_req).await;
    assert_eq!(status, 200, "rotate-token response: {body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["kicked_sessions"], 0);
    assert!(parsed["key_uri"].as_str().unwrap().starts_with("rp-key://v1/"));
    let new_token = parsed["relay_token"].as_str().unwrap();
    let new_psk = derive_psk_bytes(new_token);
    assert_ne!(new_psk, old_psk);

    // Ephemeral listen override port (0) must NOT have been persisted into relay.toml.
    let after_disk = RelayConfig::load(&cfg_path).unwrap();
    assert_eq!(after_disk.quic_listen, orig_disk.quic_listen);
    assert_eq!(after_disk.admin_listen, orig_disk.admin_listen);
    assert_eq!(after_disk.relay_token, new_token);

    // Wait briefly for watch channel wake, then confirm old PSK is silently dropped and new PSK works.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let probe = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (_, old_pkt) = initiate_0rtt(
        &server_pub,
        &old_psk,
        random_session_id(),
        now_ms(),
        b"DIR:{\"action\":\"list_hosts\"}",
    )
    .unwrap();
    probe.send_to(&old_pkt, srv_v4).await.unwrap();
    let old_res = tokio::time::timeout(Duration::from_millis(120), probe.recv_from(&mut buf)).await;
    assert!(
        old_res.is_err(),
        "revoked PSK must be silently dropped after non-kicking rotate-token"
    );

    let (new_pend, new_pkt) = initiate_0rtt(
        &server_pub,
        &new_psk,
        random_session_id(),
        now_ms(),
        b"DIR:{\"action\":\"list_hosts\"}",
    )
    .unwrap();
    probe.send_to(&new_pkt, srv_v4).await.unwrap();
    let (rn, _) = tokio::time::timeout(Duration::from_secs(2), probe.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let (_, _, resp_bytes) = new_pend.complete_handshake(&buf[..rn]).unwrap();
    let resp_json: serde_json::Value = serde_json::from_slice(&resp_bytes).unwrap();
    assert_eq!(resp_json["ok"], true);

    // Verify kick_existing=true kicks existing sessions and duplicate Content-Length is rejected.
    let kick_req = format!(
        "POST /admin/rotate-token HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: 22\r\nConnection: close\r\n\r\n{{\"kick_existing\":true}}",
        cfg.admin_secret
    );
    let (k_status, k_body) = raw_http_request(running.admin_addr, &kick_req).await;
    assert_eq!(k_status, 200, "kick rotate response: {k_body}");
    let k_parsed: serde_json::Value = serde_json::from_str(&k_body).unwrap();
    assert!(k_parsed["kicked_sessions"].as_u64().unwrap() >= 2);

    let dup_cl = "POST /admin/rotate-token HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
    let (dup_status, _) = raw_http_request(running.admin_addr, dup_cl).await;
    assert_eq!(dup_status, 400);

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn admin_rotate_token_returns_500_without_mutating_hub_on_persist_failure() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, running, _) = spawn_test_relay(dir.path()).await;
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;

    // Point config_path at an existing directory so write_atomic fails deterministically.
    let bad_path = dir.path().join("is-a-directory");
    std::fs::create_dir_all(&bad_path).unwrap();
    let orig_token = cfg.relay_token.clone();
    let admin_secret = cfg.admin_secret.clone();
    let hub = relay_server::hub::RelayHub::new(orig_token.clone());
    let shared_cfg = Arc::new(std::sync::Mutex::new(cfg));
    let state = Arc::new(relay_server::admin::AdminState {
        hub: Arc::clone(&hub),
        config: shared_cfg,
        config_path: Some(bad_path),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stx, srx) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(relay_server::admin::run_admin_server(listener, state, srx));

    let req = format!(
        "POST /admin/rotate-token HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {admin_secret}\r\nContent-Type: application/json\r\nContent-Length: 22\r\nConnection: close\r\n\r\n{{\"kick_existing\":true}}"
    );
    let (code, body) = raw_http_request(addr, &req).await;
    assert_eq!(code, 500, "expected HTTP 500 JSON on persist error, got {body}");
    assert_eq!(
        hub.current_token(),
        orig_token,
        "hub token MUST stay unchanged on persist failure"
    );

    let _ = stx.send(true);
    let _ = task.await;
}
