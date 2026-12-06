use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use core_proto::{
    RelayRegisterPacket, RelayReply, RelayStatus, MAX_WIRE_RECORD_LEN, RELAY_REPLY_MAGIC,
};
use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, warn};

use crate::hub::{RelayHub, RelayOutbound};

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
                    if let Err(err) = handle_wss_connection(stream, acceptor, hub, &expected_path).await {
                        debug!(peer = %peer_addr, error = %err, "wss connection closed");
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

    let expected_owned = expected_path.to_string();
    let mut ws = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        tokio_tungstenite::accept_hdr_async_with_config(
            tls_stream,
            move |req: &Request, response: Response| -> std::result::Result<Response, ErrorResponse> {
                if req.uri().path() != expected_owned {
                    let resp = http::Response::builder()
                        .status(404)
                        .body(Some("Not Found".to_string()))
                        .unwrap();
                    return Err(resp);
                }
                Ok(response)
            },
            Some(ws_cfg),
        ),
    )
    .await
    .context("websocket upgrade timeout")?
    .context("websocket upgrade failed")?;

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
