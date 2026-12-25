use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use core_proto::{
    Channel, RelayRegisterPacket, RelayReply, RelayStatus, MAX_CONTROL_WIRE_RECORD_LEN,
    MAX_ROOM_ID_LEN, MAX_WIRE_RECORD_LEN, RELAY_REPLY_MAGIC,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::protocol::{Role as WsRole, WebSocketConfig};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, warn};

use crate::geo::GeoPolicyMode;
use crate::hub::{
    preview_tier_to_str, sanitize_host_platform, sanitize_screen_state, DirectoryBroadcastEvent,
    HostPreviewSnapshot, OnlineHostInfo, PeerRegistrationGuard, RelayHub, RelayOutbound,
    MAX_PREVIEW_B64_LEN, MAX_PREVIEW_BYTES,
};
use crate::tcp_relay::{configure_raw_tcp_socket, AbortOnDrop, WRITER_DRAIN_TIMEOUT};

const DIRECTORY_PATH: &str = "/v1/directory";
const DIRECTORY_IDLE_TIMEOUT: Duration = Duration::from_secs(70);
const PREVIEW_WATCH_INTERVAL_MS: u64 = 1_500;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_WS_FEED_BATCH: usize = 32;
/// Hard pre-authentication WebSocket message/frame cap (8 KiB) preventing unauthenticated 16 MiB
/// OOM amplification on both `/v1/connect` and `/v1/directory`.
pub const PRE_AUTH_MAX_WS_MSG_LEN: usize = 8 * 1024;
/// Post-authentication `/v1/directory` cap (448 KiB) accommodating base64-encoded encrypted
/// `<= 256 KiB` desktop preview thumbnails without reopening pre-auth OOM risk.
pub const POST_AUTH_DIRECTORY_MAX_WS_MSG_LEN: usize = 448 * 1024;
const MAX_DIRECTORY_NAME_CHARS: usize = 64;

struct DirectoryAnnounceGuard {
    hub: Arc<RelayHub>,
    room_id: String,
    dir_id: u64,
}
impl Drop for DirectoryAnnounceGuard {
    fn drop(&mut self) {
        self.hub.remove_announced_host(&self.room_id, self.dir_id);
    }
}

struct DirectoryWatcherGuard {
    hub: Arc<RelayHub>,
    watcher_id: u64,
}
impl Drop for DirectoryWatcherGuard {
    fn drop(&mut self) {
        self.hub.unregister_preview_watcher_by_id(self.watcher_id);
    }
}

async fn upgrade_directory_ws(
    ws: tokio_tungstenite::WebSocketStream<tokio_rustls::server::TlsStream<TcpStream>>,
    max_rx_len: usize,
) -> tokio_tungstenite::WebSocketStream<tokio_rustls::server::TlsStream<TcpStream>> {
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(max_rx_len);
    cfg.max_frame_size = Some(max_rx_len);
    cfg.write_buffer_size = 0;
    cfg.max_write_buffer_size = POST_AUTH_DIRECTORY_MAX_WS_MSG_LEN + 4096;
    let tls_stream = ws.into_inner();
    tokio_tungstenite::WebSocketStream::from_raw_socket(tls_stream, WsRole::Server, Some(cfg)).await
}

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
                let peer_ip = peer_addr.ip();
                if !hub.geo_guard().is_allowed(peer_ip) {
                    debug!(peer = %peer_addr, "silently dropping tcp connection blocked by GeoIP policy");
                    drop(stream);
                    continue;
                }
                let Some(conn_permit) = hub.try_acquire_connection(peer_ip) else {
                    debug!(peer = %peer_addr, "dropping tcp connection due to concurrency or rate limit");
                    drop(stream);
                    continue;
                };
                configure_raw_tcp_socket(&stream);
                let acceptor = acceptor.clone();
                let hub = Arc::clone(&hub);
                let expected_path = wss_path.clone();
                tokio::spawn(async move {
                    let mut first = [0u8; 1];
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, stream.peek(&mut first)).await {
                        Ok(Ok(1)) if first[0] == core_proto::RAW_TCP_MAGIC[0] => {
                            if let Err(err) =
                                crate::tcp_relay::handle_raw_tcp_connection_with_permit(
                                    stream,
                                    hub,
                                    Some(conn_permit),
                                )
                                .await
                            {
                                debug!(peer = %peer_addr, error = %err, "raw tcp relay connection closed");
                            }
                        }
                        Ok(Ok(1)) => {
                            let _permit = conn_permit;
                            if let Err(err) = handle_wss_connection(
                                stream,
                                peer_ip,
                                acceptor,
                                hub,
                                &expected_path,
                            )
                            .await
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
    peer_ip: IpAddr,
    acceptor: TlsAcceptor,
    hub: Arc<RelayHub>,
    expected_path: &str,
) -> Result<()> {
    let tls_stream = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp))
        .await
        .context("tls accept timeout")?
        .context("tls accept failed")?;

    // Strictly cap pre-auth WebSocket frames/messages at 8 KiB so unauthenticated peers can never
    // trigger 16 MiB heap allocations before proving `relay_token`.
    let mut pre_auth_ws_cfg = WebSocketConfig::default();
    pre_auth_ws_cfg.max_message_size = Some(PRE_AUTH_MAX_WS_MSG_LEN);
    pre_auth_ws_cfg.max_frame_size = Some(PRE_AUTH_MAX_WS_MSG_LEN);
    pre_auth_ws_cfg.read_buffer_size = PRE_AUTH_MAX_WS_MSG_LEN;
    pre_auth_ws_cfg.write_buffer_size = 0;
    pre_auth_ws_cfg.max_write_buffer_size = PRE_AUTH_MAX_WS_MSG_LEN * 2;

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
            Some(pre_auth_ws_cfg),
        ),
    )
    .await
    .context("websocket upgrade timeout")?
    .context("websocket upgrade failed")?;

    if matched_path.lock().unwrap().as_str() == DIRECTORY_PATH {
        return handle_directory_ws(ws, peer_ip, hub).await;
    }

    let first_msg = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.next())
        .await
        .context("relay handshake read timeout")?;

    let pkt = match first_msg {
        Some(Ok(Message::Binary(bytes))) => match RelayRegisterPacket::decode(&bytes) {
            Ok(pkt) => pkt,
            Err(err) => {
                hub.record_rejected_auth_for_ip(peer_ip);
                let reply = RelayReply {
                    status: RelayStatus::AuthRejected,
                    reason: format!("invalid registration packet: {err}"),
                };
                if let Ok(encoded) = reply.encode() {
                    let _ = tokio::time::timeout(
                        HANDSHAKE_TIMEOUT,
                        ws.send(Message::Binary(encoded.into())),
                    )
                    .await;
                }
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
                return Ok(());
            }
        },
        Some(Ok(Message::Text(_))) => {
            hub.record_rejected_auth_for_ip(peer_ip);
            let reply = RelayReply {
                status: RelayStatus::AuthRejected,
                reason: "text websocket frames are not permitted".to_string(),
            };
            if let Ok(encoded) = reply.encode() {
                let _ = tokio::time::timeout(
                    HANDSHAKE_TIMEOUT,
                    ws.send(Message::Binary(encoded.into())),
                )
                .await;
            }
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
            return Ok(());
        }
        _ => {
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
            return Ok(());
        }
    };

    let reg = hub.register(&pkt);
    if !reg.accepted {
        hub.record_ip_auth_failure(peer_ip);
        if let Ok(init_bytes) = reg.initial_reply.encode() {
            let _ = tokio::time::timeout(
                HANDSHAKE_TIMEOUT,
                ws.send(Message::Binary(init_bytes.into())),
            )
            .await;
        }
        let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
        return Ok(());
    }

    // RAII guard ensures `hub.unregister(peer_id)` ALWAYS executes even if initial reply write
    // fails, times out, or this task is cancelled.
    let peer_id = reg.peer_id;
    let _peer_guard = PeerRegistrationGuard::new(Arc::clone(&hub), peer_id);

    let init_bytes = reg
        .initial_reply
        .encode()
        .context("failed to encode initial RelayReply")?;
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        ws.send(Message::Binary(init_bytes.into())).await?;
        ws.flush().await
    })
    .await
    .context("initial RelayReply write timeout")?
    .context("failed to send initial RelayReply")?;

    // Upgrade WebSocket frame limits strictly AFTER authentication succeeds:
    // Channel::Control is capped at ~1 MiB; only authenticated Channel::Media allows 16 MiB.
    let max_post_auth_len = match pkt.channel {
        Channel::Control => MAX_CONTROL_WIRE_RECORD_LEN,
        Channel::Media => MAX_WIRE_RECORD_LEN,
    };
    let mut post_ws_cfg = WebSocketConfig::default();
    post_ws_cfg.max_message_size = Some(max_post_auth_len);
    post_ws_cfg.max_frame_size = Some(max_post_auth_len);
    post_ws_cfg.write_buffer_size = 0;
    post_ws_cfg.max_write_buffer_size = max_post_auth_len + 4096;
    let tls_stream = ws.into_inner();
    let ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
        tls_stream,
        WsRole::Server,
        Some(post_ws_cfg),
    )
    .await;

    let mut rx = reg.rx;
    let target_slot = reg.target_slot;
    let (mut sink, mut stream) = ws.split();
    let (close_tx, mut close_rx) = watch::channel(false);

    let mut writer_guard = AbortOnDrop::new(tokio::spawn(async move {
        while let Some(first) = rx.recv().await {
            let mut should_close = false;
            let mut write_failed = false;
            let mut batch_count = 0usize;
            let mut current = Some(first);
            while let Some(outbound) = current {
                match outbound {
                    RelayOutbound::InitialReply(rr) | RelayOutbound::NoticeReply(rr) => {
                        if let Ok(encoded) = rr.encode() {
                            if !matches!(
                                tokio::time::timeout(
                                    WS_WRITE_TIMEOUT,
                                    sink.feed(Message::Binary(encoded.into())),
                                )
                                .await,
                                Ok(Ok(()))
                            ) {
                                write_failed = true;
                                break;
                            }
                        }
                    }
                    RelayOutbound::Data(bytes) => {
                        if !matches!(
                            tokio::time::timeout(
                                WS_WRITE_TIMEOUT,
                                sink.feed(Message::Binary(bytes)),
                            )
                            .await,
                            Ok(Ok(()))
                        ) {
                            write_failed = true;
                            break;
                        }
                    }
                    RelayOutbound::Close(maybe_rr) => {
                        if let Some(rr) = maybe_rr {
                            if let Ok(encoded) = rr.encode() {
                                let _ = tokio::time::timeout(
                                    HANDSHAKE_TIMEOUT,
                                    sink.send(Message::Binary(encoded.into())),
                                )
                                .await;
                            }
                        }
                        let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, sink.close()).await;
                        should_close = true;
                        break;
                    }
                }
                batch_count += 1;
                if batch_count >= MAX_WS_FEED_BATCH {
                    break;
                }
                current = rx.try_recv().ok();
            }

            if write_failed || should_close {
                break;
            }
            if !matches!(
                tokio::time::timeout(WS_WRITE_TIMEOUT, sink.flush()).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
        let _ = close_tx.send(true);
    }));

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
                        if bytes.len() > max_post_auth_len {
                            break;
                        }
                        if bytes.starts_with(&RELAY_REPLY_MAGIC) {
                            hub.record_rejected_auth_for_ip(peer_ip);
                            warn!(peer_id, "disconnecting peer attempting to forward forged RelayReply over WSS");
                            break;
                        }
                        if let Some(peer_tx) = hub.take_forward_target(&target_slot, &bytes) {
                            let len = bytes.len();
                            tokio::select! {
                                biased;
                                _ = close_rx.changed() => break,
                                res = peer_tx.send(RelayOutbound::Data(bytes)) => {
                                    match res {
                                        Ok(()) => hub.record_bytes_relayed(len),
                                        Err(_) => break,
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

    drop(_peer_guard);
    writer_guard.finish_or_abort(WRITER_DRAIN_TIMEOUT).await;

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
    #[serde(default)]
    locked: bool,
    #[serde(default)]
    screen_state: Option<String>,
    #[serde(default)]
    captured_at_ms: u64,
    #[serde(default)]
    preview_b64: Option<String>,
    #[serde(default)]
    preview_quality: Option<String>,
    #[serde(default)]
    policy: Option<String>,
    #[serde(default)]
    platform: Option<String>,
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn sanitize_opt_client_name(raw: Option<String>) -> Option<String> {
    raw.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.chars().take(MAX_DIRECTORY_NAME_CHARS).collect())
        }
    })
}

fn geo_status_json(st: &crate::geo::GeoPolicyStatus) -> serde_json::Value {
    json!({
        "ok": true,
        "configured": st.configured,
        "effective": st.effective,
        "vps_region": st.vps_region,
        "blocked_count": st.blocked_count,
        "cn_v4_ranges": st.cn_v4_ranges,
        "cn_v6_ranges": st.cn_v6_ranges,
    })
}

async fn send_dir_json(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_rustls::server::TlsStream<TcpStream>>,
    val: serde_json::Value,
) -> bool {
    matches!(
        tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            ws.send(Message::Text(val.to_string().into())),
        )
        .await,
        Ok(Ok(()))
    )
}

async fn handle_directory_ws(
    mut ws: tokio_tungstenite::WebSocketStream<tokio_rustls::server::TlsStream<TcpStream>>,
    peer_ip: IpAddr,
    hub: Arc<RelayHub>,
) -> Result<()> {
    let first = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.next())
        .await
        .context("directory read timeout")?;
    let parsed_req: Result<DirectoryRequest, String> = match first {
        Some(Ok(Message::Text(t))) => {
            if t.len() > PRE_AUTH_MAX_WS_MSG_LEN {
                Err("directory payload too large".into())
            } else {
                serde_json::from_str(t.as_ref()).map_err(|e| format!("invalid json: {e}"))
            }
        }
        Some(Ok(Message::Binary(b))) => {
            if b.len() > PRE_AUTH_MAX_WS_MSG_LEN {
                Err("directory payload too large".into())
            } else {
                match std::str::from_utf8(b.as_ref()) {
                    Ok(s) => serde_json::from_str(s).map_err(|e| format!("invalid json: {e}")),
                    Err(_) => Err("invalid utf8".into()),
                }
            }
        }
        _ => {
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
            return Ok(());
        }
    };

    let req = match parsed_req {
        Ok(r) => r,
        Err(err) => {
            hub.record_rejected_auth_for_ip(peer_ip);
            let _ = send_dir_json(&mut ws, json!({ "ok": false, "error": err })).await;
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
            return Ok(());
        }
    };

    if !hub.token_matches(&req.relay_token) {
        hub.record_rejected_auth_for_ip(peer_ip);
        let _ = send_dir_json(
            &mut ws,
            json!({ "ok": false, "error": "invalid relay_token" }),
        )
        .await;
        let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
        return Ok(());
    }

    match req.action.as_str() {
        "list_hosts" => {
            let hosts = hub.list_online_hosts();
            let _ = send_dir_json(&mut ws, json!({ "ok": true, "hosts": hosts })).await;
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
            Ok(())
        }
        "get_geo_policy" => {
            let st = hub.geo_policy_status();
            let _ = send_dir_json(&mut ws, geo_status_json(&st)).await;
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
            Ok(())
        }
        "set_geo_policy" => {
            let parsed_mode = req
                .policy
                .as_deref()
                .ok_or_else(|| anyhow::anyhow!("missing policy field"))
                .and_then(|raw| raw.parse::<GeoPolicyMode>());
            match parsed_mode {
                Ok(mode) => {
                    let hub_geo = Arc::clone(&hub);
                    match tokio::task::spawn_blocking(move || hub_geo.set_geo_policy(mode)).await {
                        Ok(Ok(st)) => {
                            let _ = send_dir_json(&mut ws, geo_status_json(&st)).await;
                        }
                        Ok(Err(err)) => {
                            let _ = send_dir_json(
                                &mut ws,
                                json!({ "ok": false, "error": format!("failed to persist geo_policy: {err}") }),
                            )
                            .await;
                        }
                        Err(join_err) => {
                            let _ = send_dir_json(
                                &mut ws,
                                json!({ "ok": false, "error": format!("geo_policy persist task panicked: {join_err}") }),
                            )
                            .await;
                        }
                    }
                }
                Err(err) => {
                    let _ = send_dir_json(&mut ws, json!({ "ok": false, "error": err.to_string() })).await;
                }
            }
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
            Ok(())
        }
        "watch_directory" => {
            let mut ws = upgrade_directory_ws(ws, PRE_AUTH_MAX_WS_MSG_LEN).await;
            let mut dir_events_rx = hub.subscribe_directory_events();
            let mut epoch_rx = hub.subscribe_kick_epoch();
            let initial_epoch = *epoch_rx.borrow();
            let watcher_id = hub.register_preview_watcher_with_quality(
                req.preview_quality.as_deref().unwrap_or("hd"),
            );
            let _watch_guard = DirectoryWatcherGuard {
                hub: Arc::clone(&hub),
                watcher_id,
            };

            let initial_hosts = hub.list_online_hosts();
            if !send_dir_json(
                &mut ws,
                json!({ "ok": true, "event": "hosts", "hosts": initial_hosts }),
            )
            .await
            {
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
                return Ok(());
            }
            for snap in hub.list_host_previews() {
                if !send_dir_json(&mut ws, json!({ "event": "preview", "preview": snap.as_ref() })).await {
                    let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
                    return Ok(());
                }
            }

            let mut idle_deadline = tokio::time::Instant::now() + DIRECTORY_IDLE_TIMEOUT;
            loop {
                tokio::select! {
                    biased;
                    changed = epoch_rx.changed() => {
                        if changed.is_err() || *epoch_rx.borrow() != initial_epoch {
                            break;
                        }
                    }
                    _ = tokio::time::sleep_until(idle_deadline) => {
                        break;
                    }
                    evt = dir_events_rx.recv() => {
                        match evt {
                            Ok(DirectoryBroadcastEvent::HostsUpdated) => {
                                let hosts = hub.list_online_hosts();
                                if !send_dir_json(&mut ws, json!({ "event": "hosts", "hosts": hosts })).await {
                                    break;
                                }
                            }
                            Ok(DirectoryBroadcastEvent::PreviewUpdated(snap)) => {
                                if !send_dir_json(&mut ws, json!({ "event": "preview", "preview": snap.as_ref() })).await {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                let hosts = hub.list_online_hosts();
                                if !send_dir_json(&mut ws, json!({ "event": "hosts", "hosts": hosts })).await {
                                    break;
                                }
                                let mut send_ok = true;
                                for snap in hub.list_host_previews() {
                                    if !send_dir_json(&mut ws, json!({ "event": "preview", "preview": snap.as_ref() })).await {
                                        send_ok = false;
                                        break;
                                    }
                                }
                                if !send_ok {
                                    break;
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                    next = ws.next() => {
                        match next {
                            Some(Ok(Message::Text(txt))) => {
                                idle_deadline = tokio::time::Instant::now() + DIRECTORY_IDLE_TIMEOUT;
                                if txt.len() > PRE_AUTH_MAX_WS_MSG_LEN {
                                    break;
                                }
                                if let Ok(upd) = serde_json::from_str::<DirectoryRequest>(txt.as_ref()) {
                                    if !hub.token_matches(&upd.relay_token) {
                                        break;
                                    }
                                    if upd.action == "ping" {
                                        if !send_dir_json(&mut ws, json!({ "ok": true, "event": "pong" })).await {
                                            break;
                                        }
                                    } else if upd.action == "set_preview_quality" {
                                        hub.update_preview_watcher_quality(
                                            watcher_id,
                                            upd.preview_quality.as_deref().unwrap_or("hd"),
                                        );
                                        if !send_dir_json(&mut ws, json!({ "ok": true })).await {
                                            break;
                                        }
                                    }
                                }
                            }
                            Some(Ok(Message::Ping(p))) => {
                                idle_deadline = tokio::time::Instant::now() + DIRECTORY_IDLE_TIMEOUT;
                                if !matches!(
                                    tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.send(Message::Pong(p))).await,
                                    Ok(Ok(()))
                                ) {
                                    break;
                                }
                            }
                            Some(Ok(Message::Pong(_))) => {
                                idle_deadline = tokio::time::Instant::now() + DIRECTORY_IDLE_TIMEOUT;
                            }
                            _ => break,
                        }
                    }
                }
            }

            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
            Ok(())
        }
        "announce_host" => {
            let room_id = req.room_id.trim().to_string();
            let valid_pub_hex = req.host_id_pub_hex.len() == 64
                && req.host_id_pub_hex.bytes().all(|b| b.is_ascii_hexdigit());
            if room_id.is_empty() || room_id.len() > MAX_ROOM_ID_LEN || !valid_pub_hex {
                let _ = send_dir_json(
                    &mut ws,
                    json!({ "ok": false, "error": "invalid room_id or host_id_pub_hex" }),
                )
                .await;
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
                return Ok(());
            }
            let mut ws = upgrade_directory_ws(ws, POST_AUTH_DIRECTORY_MAX_WS_MSG_LEN).await;
            let dir_id = hub.next_directory_id();
            let online_since = unix_now_ms();
            let mut current = OnlineHostInfo {
                room_id: room_id.clone(),
                host_name: if req.host_name.trim().is_empty() {
                    room_id.chars().take(MAX_DIRECTORY_NAME_CHARS).collect()
                } else {
                    req.host_name
                        .trim()
                        .chars()
                        .take(MAX_DIRECTORY_NAME_CHARS)
                        .collect()
                },
                host_id_pub_hex: req.host_id_pub_hex.clone(),
                width: req.width,
                height: req.height,
                fps: req.fps,
                in_session: req.in_session,
                active_client_name: sanitize_opt_client_name(req.active_client_name),
                online_since_ms: online_since,
                locked: req.locked,
                screen_state: sanitize_screen_state(
                    req.screen_state.as_deref().unwrap_or("unknown"),
                ),
                platform: sanitize_host_platform(req.platform.as_deref()),
            };
            if !hub.announce_host(dir_id, current.clone()) {
                let _ = send_dir_json(
                    &mut ws,
                    json!({ "ok": false, "error": "directory online host capacity reached" }),
                )
                .await;
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
                return Ok(());
            }
            let _dir_guard = DirectoryAnnounceGuard {
                hub: Arc::clone(&hub),
                room_id: room_id.clone(),
                dir_id,
            };
            let mut preview_watch_rx = hub.subscribe_preview_watch_state();
            let (initial_watch, initial_tier) = *preview_watch_rx.borrow_and_update();
            if !send_dir_json(
                &mut ws,
                json!({
                    "ok": true,
                    "preview_watch": initial_watch,
                    "interval_ms": PREVIEW_WATCH_INTERVAL_MS,
                    "max_preview_bytes": MAX_PREVIEW_BYTES,
                    "preview_quality": preview_tier_to_str(initial_tier),
                }),
            )
            .await
            {
                let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
                return Ok(());
            }

            let mut epoch_rx = hub.subscribe_kick_epoch();
            let initial_epoch = *epoch_rx.borrow();
            let mut idle_deadline = tokio::time::Instant::now() + DIRECTORY_IDLE_TIMEOUT;
            loop {
                tokio::select! {
                    biased;
                    changed = epoch_rx.changed() => {
                        if changed.is_err() || *epoch_rx.borrow() != initial_epoch {
                            break;
                        }
                    }
                    _ = tokio::time::sleep_until(idle_deadline) => {
                        break;
                    }
                    watch_chg = preview_watch_rx.changed() => {
                        if watch_chg.is_err() {
                            break;
                        }
                        let (active, tier) = *preview_watch_rx.borrow_and_update();
                        if !send_dir_json(
                            &mut ws,
                            json!({
                                "event": "preview_watch",
                                "active": active,
                                "interval_ms": PREVIEW_WATCH_INTERVAL_MS,
                                "max_preview_bytes": MAX_PREVIEW_BYTES,
                                "preview_quality": preview_tier_to_str(tier),
                            }),
                        )
                        .await
                        {
                            break;
                        }
                    }
                    next = ws.next() => {
                        match next {
                            Some(Ok(Message::Text(txt))) => {
                                idle_deadline = tokio::time::Instant::now() + DIRECTORY_IDLE_TIMEOUT;
                                if txt.len() > POST_AUTH_DIRECTORY_MAX_WS_MSG_LEN {
                                    break;
                                }
                                if let Ok(upd) = serde_json::from_str::<DirectoryRequest>(txt.as_ref()) {
                                    if !hub.token_matches(&upd.relay_token) {
                                        break;
                                    }
                                    if upd.action == "preview_frame" {
                                        if upd
                                            .preview_b64
                                            .as_ref()
                                            .is_some_and(|b| b.len() > MAX_PREVIEW_B64_LEN)
                                        {
                                            let _ = send_dir_json(
                                                &mut ws,
                                                json!({ "ok": false, "error": "preview payload too large" }),
                                            )
                                            .await;
                                            continue;
                                        }
                                        let screen_state = sanitize_screen_state(
                                            upd.screen_state.as_deref().unwrap_or("unknown"),
                                        );
                                        let captured_at_ms = if upd.captured_at_ms > 0 {
                                            upd.captured_at_ms
                                        } else {
                                            unix_now_ms()
                                        };
                                        let snap = HostPreviewSnapshot {
                                            room_id: current.room_id.clone(),
                                            host_id_pub_hex: current.host_id_pub_hex.clone(),
                                            screen_state: screen_state.clone(),
                                            locked: upd.locked,
                                            width: upd.width,
                                            height: upd.height,
                                            captured_at_ms,
                                            preview_b64: upd
                                                .preview_b64
                                                .filter(|s| !s.is_empty())
                                                .map(Arc::from),
                                        };
                                        current.locked = upd.locked;
                                        current.screen_state = screen_state;
                                        let _ = hub.update_host_preview(dir_id, snap);
                                        if !send_dir_json(&mut ws, json!({ "ok": true })).await {
                                            break;
                                        }
                                        continue;
                                    }
                                    if !upd.host_name.trim().is_empty() {
                                        current.host_name = upd
                                            .host_name
                                            .trim()
                                            .chars()
                                            .take(MAX_DIRECTORY_NAME_CHARS)
                                            .collect();
                                    }
                                    if upd.width > 0 { current.width = upd.width; }
                                    if upd.height > 0 { current.height = upd.height; }
                                    if upd.fps > 0 { current.fps = upd.fps; }
                                    current.in_session = upd.in_session;
                                    current.active_client_name =
                                        sanitize_opt_client_name(upd.active_client_name);
                                    current.locked = upd.locked;
                                    if let Some(ref ss) = upd.screen_state {
                                        current.screen_state = sanitize_screen_state(ss);
                                    }
                                    let _ = hub.announce_host(dir_id, current.clone());
                                    if !send_dir_json(&mut ws, json!({ "ok": true })).await {
                                        break;
                                    }
                                }
                            }
                            Some(Ok(Message::Ping(p))) => {
                                idle_deadline = tokio::time::Instant::now() + DIRECTORY_IDLE_TIMEOUT;
                                if !matches!(
                                    tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.send(Message::Pong(p))).await,
                                    Ok(Ok(()))
                                ) {
                                    break;
                                }
                            }
                            Some(Ok(Message::Pong(_))) => {
                                idle_deadline = tokio::time::Instant::now() + DIRECTORY_IDLE_TIMEOUT;
                            }
                            _ => break,
                        }
                    }
                }
            }

            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
            Ok(())
        }
        other => {
            let _ = send_dir_json(
                &mut ws,
                json!({ "ok": false, "error": format!("unknown action: {other}") }),
            )
            .await;
            let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, ws.close(None)).await;
            Ok(())
        }
    }
}
