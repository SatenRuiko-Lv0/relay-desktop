use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use core_proto::{
    RelayRegisterPacket, RelayReply, RelayStatus, MAX_WIRE_RECORD_LEN, RELAY_REPLY_MAGIC,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, warn};

use crate::hub::{OnlineHostInfo, RelayHub, RelayOutbound};

const DIRECTORY_PATH: &str = "/v1/directory";
const DIRECTORY_IDLE_TIMEOUT: Duration = Duration::from_secs(70);

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn run_wss_listener(
    listener: TcpListener,
    tls_config: Arc<rustls::ServerConfig>,
    hub: Arc<RelayHub>,
    wss_path: String,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let acceptor = TlsAcceptor::from(tls_config);
    loop {
        tokio::select! {
            biased;
            res = shutdown.changed() => {
                if res.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (stream, peer_addr) = match accepted {
                    Ok(v) => v,
                    Err(err) => {
                        warn!(error = %err, "wss tcp accept error");
                        continue;
                    }
                };
                let _ = stream.set_nodelay(true);
                let acceptor = acceptor.clone();
                let hub = Arc::clone(&hub);
                let expected_path = wss_path.clone();
                tokio::spawn(async move {
                    let mut first = [0u8; 1];
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.peek(&mut first)).await {
                        Ok(Ok(1)) if first[0] == core_proto::RAW_TCP_MAGIC[0] => {
                            if let Err(err) =
                                crate::tcp_relay::handle_raw_tcp_connection(stream, hub).await
                            {
                                debug!(peer = %peer_addr, error = %err, "raw tcp relay connection closed");
                            }
                        }
                        Ok(Ok(1)) => {
                            if let Err(err) =
                                handle_wss_connection(stream, acceptor, hub, &expected_path).await
                            {
                                debug!(peer = %peer_addr, error = %err, "wss connection closed");
                            }
                        }
                        _ => {}
                    }
                });
            }
        }
    }
    Ok(())
}

async fn handle_wss_connection(
    tcp: TcpStream,
    acceptor: TlsAcceptor,
    hub: Arc<RelayHub>,
    expected_path: &str,
) -> Result<()> {
    let tls_stream = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp))
        .await
        .context("tls accept timeout")?
        .context("tls accept failed")?;

    let mut ws_cfg = WebSocketConfig::default();
    ws_cfg.max_message_size = Some(MAX_WIRE_RECORD_LEN);
    ws_cfg.max_frame_size = Some(MAX_WIRE_RECORD_LEN);
    // Flush every WebSocket record immediately without tungstenite's default 128 KB write coalescing.
    ws_cfg.write_buffer_size = 0;
    ws_cfg.max_write_buffer_size = MAX_WIRE_RECORD_LEN + 4096;

    let expected_owned = expected_path.to_string();
    let matched_path = Arc::new(Mutex::new(String::new()));
    let matched_path_cb = Arc::clone(&matched_path);
    let mut ws = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        tokio_tungstenite::accept_hdr_async_with_config(
            tls_stream,
            move |req: &Request, response: Response| -> std::result::Result<Response, ErrorResponse> {
                let path = req.uri().path();
                if path != expected_owned && path != DIRECTORY_PATH {
                    let resp = http::Response::builder()
                        .status(404)
                        .body(Some("Not Found".to_string()))
                        .unwrap();
                    return Err(resp);
                }
                *matched_path_cb.lock().unwrap() = path.to_string();
                Ok(response)
            },
            Some(ws_cfg),
        ),
    )
    .await
    .context("websocket upgrade timeout")?
    .context("websocket upgrade failed")?;

    if matched_path.lock().unwrap().as_str() == DIRECTORY_PATH {
        return handle_directory_ws(ws, hub).await;
    }

    let first_msg = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.next())
        .await
        .context("relay handshake read timeout")?;

    let pkt = match first_msg {
        Some(Ok(Message::Binary(bytes))) => match RelayRegisterPacket::decode(&bytes) {
            Ok(pkt) => pkt,
            Err(err) => {
                hub.record_rejected_auth();
                let reply = RelayReply {
                    status: RelayStatus::AuthRejected,
                    reason: format!("invalid registration packet: {err}"),
                };
                if let Ok(encoded) = reply.encode() {
                    let _ = ws.send(Message::Binary(encoded.into())).await;
                }
                let _ = ws.close(None).await;
                return Ok(());
            }
        },
        Some(Ok(Message::Text(_))) => {
            hub.record_rejected_auth();
            let reply = RelayReply {
                status: RelayStatus::AuthRejected,
                reason: "text websocket frames are not permitted".to_string(),
            };
            if let Ok(encoded) = reply.encode() {
                let _ = ws.send(Message::Binary(encoded.into())).await;
            }
            let _ = ws.close(None).await;
            return Ok(());
        }
        _ => {
            let _ = ws.close(None).await;
            return Ok(());
        }
    };

    let reg = hub.register(&pkt);
    let init_bytes = reg
        .initial_reply
        .encode()
        .context("failed to encode initial RelayReply")?;
    ws.send(Message::Binary(init_bytes.into()))
        .await
        .context("failed to send initial RelayReply")?;

    if !reg.accepted {
        let _ = ws.close(None).await;
        return Ok(());
    }

    let peer_id = reg.peer_id;
    let mut rx = reg.rx;
    let target_slot = reg.target_slot;
    let (mut sink, mut stream) = ws.split();
    let (close_tx, mut close_rx) = watch::channel(false);

    let writer_task = tokio::spawn(async move {
        while let Some(outbound) = rx.recv().await {
            match outbound {
                RelayOutbound::InitialReply(rr) | RelayOutbound::NoticeReply(rr) => {
                    if let Ok(encoded) = rr.encode() {
                        if sink.send(Message::Binary(encoded.into())).await.is_err() {
                            break;
                        }
                    }
                }
                RelayOutbound::Data(bytes) => {
                    if sink.send(Message::Binary(bytes)).await.is_err() {
                        break;
                    }
                }
                RelayOutbound::Close(maybe_rr) => {
                    if let Some(rr) = maybe_rr {
                        if let Ok(encoded) = rr.encode() {
                            let _ = sink.send(Message::Binary(encoded.into())).await;
                        }
                    }
                    let _ = sink.close().await;
                    break;
                }
            }
        }
        let _ = close_tx.send(true);
    });

    loop {
        tokio::select! {
            biased;
            _ = close_rx.changed() => {
                if *close_rx.borrow() {
                    break;
                }
            }
            msg = stream.next() => {
                match msg {
                    Some(Ok(Message::Binary(bytes))) => {
                        if bytes.len() > MAX_WIRE_RECORD_LEN {
                            break;
                        }
                        if bytes.starts_with(&RELAY_REPLY_MAGIC) {
                            hub.record_rejected_auth();
                            warn!(peer_id, "disconnecting peer attempting to forward forged RelayReply over WSS");
                            break;
                        }
                        if let Some(peer_tx) = hub.take_forward_target(&target_slot, &bytes) {
                            let len = bytes.len();
                            tokio::select! {
                                biased;
                                _ = close_rx.changed() => break,
                                res = peer_tx.send(RelayOutbound::Data(bytes)) => {
                                    if res.is_ok() {
                                        hub.record_bytes_relayed(len);
                                    }
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Text(_))) | Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        break;
                    }
                    Some(Ok(Message::Frame(_))) => {}
                }
            }
        }
    }

    hub.unregister(peer_id);
    writer_task.abort();
    Ok(())
}

#[derive(Debug, Deserialize)]
struct DirectoryRequest {
    relay_token: String,
    action: String,
    #[serde(default)]
    room_id: String,
    #[serde(default)]
    host_name: String,
    #[serde(default)]
    host_id_pub_hex: String,
    #[serde(default)]
    width: u16,
    #[serde(default)]
    height: u16,
    #[serde(default)]
    fps: u8,
    #[serde(default)]
    in_session: bool,
    #[serde(default)]
    active_client_name: Option<String>,
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

async fn handle_directory_ws(
    mut ws: tokio_tungstenite::WebSocketStream<tokio_rustls::server::TlsStream<TcpStream>>,
    hub: Arc<RelayHub>,
) -> Result<()> {
    let first = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.next())
        .await
        .context("directory read timeout")?;
    let raw_text = match first {
        Some(Ok(Message::Text(t))) => t.to_string(),
        Some(Ok(Message::Binary(b))) => String::from_utf8(b.to_vec()).unwrap_or_default(),
        _ => {
            let _ = ws.close(None).await;
            return Ok(());
        }
    };

    let req: DirectoryRequest = match serde_json::from_str(&raw_text) {
        Ok(r) => r,
        Err(err) => {
            hub.record_rejected_auth();
            let _ = ws
                .send(Message::Text(
                    json!({ "ok": false, "error": format!("invalid json: {err}") })
                        .to_string()
                        .into(),
                ))
                .await;
            let _ = ws.close(None).await;
            return Ok(());
        }
    };

    if !hub.token_matches(&req.relay_token) {
        hub.record_rejected_auth();
        let _ = ws
            .send(Message::Text(
                json!({ "ok": false, "error": "invalid relay_token" })
                    .to_string()
                    .into(),
            ))
            .await;
        let _ = ws.close(None).await;
        return Ok(());
    }

    match req.action.as_str() {
        "list_hosts" => {
            let hosts = hub.list_online_hosts();
            let _ = ws
                .send(Message::Text(
                    json!({ "ok": true, "hosts": hosts }).to_string().into(),
                ))
                .await;
            let _ = ws.close(None).await;
            Ok(())
        }
        "announce_host" => {
            if req.room_id.trim().is_empty() || req.host_id_pub_hex.len() != 64 {
                let _ = ws
                    .send(Message::Text(
                        json!({ "ok": false, "error": "invalid room_id or host_id_pub_hex" })
                            .to_string()
                            .into(),
                    ))
                    .await;
                let _ = ws.close(None).await;
                return Ok(());
            }
            let dir_id = hub.next_directory_id();
            let room_id = req.room_id.trim().to_string();
            let online_since = unix_now_ms();
            let mut current = OnlineHostInfo {
                room_id: room_id.clone(),
                host_name: if req.host_name.trim().is_empty() {
                    room_id.clone()
                } else {
                    req.host_name.trim().chars().take(64).collect()
                },
                host_id_pub_hex: req.host_id_pub_hex.clone(),
                width: req.width,
                height: req.height,
                fps: req.fps,
                in_session: req.in_session,
                active_client_name: req.active_client_name.clone(),
                online_since_ms: online_since,
            };
            hub.announce_host(dir_id, current.clone());
            let _ = ws
                .send(Message::Text(json!({ "ok": true }).to_string().into()))
                .await;

            let mut epoch_rx = hub.subscribe_token_epoch();
            let initial_epoch = *epoch_rx.borrow();
            loop {
                tokio::select! {
                    biased;
                    changed = epoch_rx.changed() => {
                        if changed.is_err() || *epoch_rx.borrow() != initial_epoch {
                            break;
                        }
                    }
                    next = tokio::time::timeout(DIRECTORY_IDLE_TIMEOUT, ws.next()) => {
                        match next {
                            Ok(Some(Ok(Message::Text(txt)))) => {
                                if let Ok(upd) = serde_json::from_str::<DirectoryRequest>(txt.as_ref()) {
                                    if !hub.token_matches(&upd.relay_token) {
                                        break;
                                    }
                                    if !upd.host_name.trim().is_empty() {
                                        current.host_name = upd.host_name.trim().chars().take(64).collect();
                                    }
                                    if upd.width > 0 { current.width = upd.width; }
                                    if upd.height > 0 { current.height = upd.height; }
                                    if upd.fps > 0 { current.fps = upd.fps; }
                                    current.in_session = upd.in_session;
                                    current.active_client_name = upd.active_client_name;
                                    hub.announce_host(dir_id, current.clone());
                                    let _ = ws.send(Message::Text(json!({ "ok": true }).to_string().into())).await;
                                }
                            }
                            Ok(Some(Ok(Message::Ping(p)))) => {
                                if ws.send(Message::Pong(p)).await.is_err() {
                                    break;
                                }
                            }
                            Ok(Some(Ok(Message::Pong(_)))) => {}
                            _ => break,
                        }
                    }
                }
            }

            hub.remove_announced_host(&room_id, dir_id);
            let _ = ws.close(None).await;
            Ok(())
        }
        other => {
            let _ = ws
                .send(Message::Text(
                    json!({ "ok": false, "error": format!("unknown action: {other}") })
                        .to_string()
                        .into(),
                ))
                .await;
            let _ = ws.close(None).await;
            Ok(())
        }
    }
}
