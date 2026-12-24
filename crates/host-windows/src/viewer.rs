//! Built-in Windows controller backend bridging the local WebUI **「远程控制」** tab
//! (WebCodecs H.264/HEVC hardware decoder) over `127.0.0.1` WebSocket to any online
//! `android` or `windows` host on the user's `Noise-IKpsk2` 0-RTT / legacy relay.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use core_client::{
    discover_online_hosts, enroll_with_vps_key, ClientSession, CredentialStore,
    FileCredentialStore, SessionConfig, SessionEvent, SessionState,
};
use core_proto::{
    ClientCapabilities, ClipboardSync, DisplayConfig, KeyEvent, MouseButton, MouseButtonEvent,
    MouseMoveAbs, MouseWheel, QualityConfig, SystemAction, TouchEvent, TouchPhase, TouchPoint,
    VideoCodec,
};
use core_transport::{DefaultTransportConnector, NetworkRouteCache, TransportMode};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;
use tracing::{debug, warn};

use crate::ipc::HostIpcState;

pub const WS_BIN_VIDEO_CONFIG: u8 = 0x01;
pub const WS_BIN_VIDEO_FRAME: u8 = 0x02;

/// Queries the configured relay directory for online hosts (both `windows` and `android`),
/// tagging this Windows host itself with `is_self = true`.
pub async fn list_remote_hosts_json(state: &HostIpcState) -> serde_json::Value {
    let Some(ref relay_cfg) = state.relay_config else {
        return json!({
            "ok": false,
            "error": "尚未配置中继节点",
            "hosts": [],
        });
    };
    match discover_online_hosts(relay_cfg, Duration::from_secs(6)).await {
        Ok(list) => {
            let hosts: Vec<serde_json::Value> = list
                .into_iter()
                .map(|h| {
                    let is_self = h.room_id == state.room_id;
                    json!({
                        "room_id": h.room_id,
                        "host_name": h.host_name,
                        "host_id_pub_hex": h.host_id_pub_hex,
                        "width": h.width,
                        "height": h.height,
                        "fps": h.fps,
                        "in_session": h.in_session,
                        "active_client_name": h.active_client_name,
                        "locked": h.locked,
                        "screen_state": h.screen_state.as_str(),
                        "platform": h.platform.as_str(),
                        "is_self": is_self,
                    })
                })
                .collect();
            json!({
                "ok": true,
                "hosts": hosts,
            })
        }
        Err(err) => json!({
            "ok": false,
            "error": err.to_string(),
            "hosts": [],
        }),
    }
}

pub fn parse_query_params(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            let key = percent_decode_simple(k);
            let val = percent_decode_simple(v);
            map.insert(key, val);
        }
    }
    map
}

fn percent_decode_simple(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(hex_str, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn encode_ws_video_config(
    codec: VideoCodec,
    width: u16,
    height: u16,
    fps: u8,
    extradata: &[u8],
) -> Vec<u8> {
    let codec_u8 = match codec {
        VideoCodec::H264 => 0,
        VideoCodec::Hevc => 1,
        VideoCodec::Av1 => 2,
    };
    let mut out = Vec::with_capacity(7 + extradata.len());
    out.push(WS_BIN_VIDEO_CONFIG);
    out.push(codec_u8);
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.push(fps);
    out.extend_from_slice(extradata);
    out
}

pub fn encode_ws_video_frame(timestamp_us: u64, is_idr: bool, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(10 + data.len());
    out.push(WS_BIN_VIDEO_FRAME);
    out.push(if is_idr { 1 } else { 0 });
    out.extend_from_slice(&timestamp_us.to_be_bytes());
    out.extend_from_slice(data);
    out
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ViewerClientCmd {
    Touch {
        points: Vec<TouchPointDto>,
    },
    MouseAbs {
        x: u16,
        y: u16,
    },
    MouseBtn {
        button: String,
        pressed: bool,
    },
    MouseWheel {
        dx: i16,
        dy: i16,
    },
    Key {
        #[serde(default)]
        scancode: u16,
        vk: u16,
        pressed: bool,
        #[serde(default)]
        modifiers: u8,
    },
    Unicode {
        text: String,
    },
    Clipboard {
        text: String,
    },
    SystemAction {
        action: String,
        #[serde(default)]
        credential: Option<String>,
    },
    DisplayConfig {
        #[serde(default)]
        target_width: u16,
        #[serde(default)]
        target_height: u16,
        #[serde(default = "default_fps_60")]
        fps: u8,
        #[serde(default)]
        privacy_screen: bool,
        #[serde(default)]
        virtual_display: bool,
    },
    QualityConfig {
        max_bitrate_kbps: u32,
        #[serde(default = "default_min_bitrate")]
        min_bitrate_kbps: u32,
    },
    RequestIdr,
}

fn default_fps_60() -> u8 {
    60
}

fn default_min_bitrate() -> u32 {
    500
}

#[derive(Debug, Deserialize)]
struct TouchPointDto {
    id: u32,
    phase: String,
    x: u16,
    y: u16,
}

fn parse_mouse_button(raw: &str) -> MouseButton {
    match raw.trim().to_ascii_lowercase().as_str() {
        "right" => MouseButton::Right,
        "middle" => MouseButton::Middle,
        "x1" => MouseButton::X1,
        "x2" => MouseButton::X2,
        _ => MouseButton::Left,
    }
}

fn parse_touch_phase(raw: &str) -> TouchPhase {
    match raw.trim().to_ascii_lowercase().as_str() {
        "move" => TouchPhase::Move,
        "up" => TouchPhase::Up,
        "cancel" => TouchPhase::Cancel,
        _ => TouchPhase::Down,
    }
}

async fn send_ws_json(
    ws_tx: &mut futures_util::stream::SplitSink<WebSocketStream<TcpStream>, Message>,
    val: serde_json::Value,
) -> bool {
    ws_tx.send(Message::Text(val.to_string().into())).await.is_ok()
}

/// Bridges an authenticated localhost WebSocket viewer session to a remote `android` or `windows` host.
pub async fn handle_viewer_websocket(
    ws: WebSocketStream<TcpStream>,
    query: &str,
    state: Arc<HostIpcState>,
) {
    let (mut ws_tx, mut ws_rx) = ws.split();
    let params = parse_query_params(query);
    let room_id = params.get("room_id").cloned().unwrap_or_default();
    let host_pub_hex = params.get("host_id_pub_hex").cloned().unwrap_or_default();

    if room_id.trim().is_empty() {
        let _ = send_ws_json(&mut ws_tx, json!({ "type": "error", "error": "missing room_id" })).await;
        return;
    }
    let Some(relay_cfg) = state.relay_config.clone() else {
        let _ = send_ws_json(&mut ws_tx, json!({ "type": "error", "error": "relay not configured" })).await;
        return;
    };
    let pub_bytes = match hex::decode(host_pub_hex.trim()) {
        Ok(b) if b.len() == 32 => b,
        _ => {
            let _ = send_ws_json(
                &mut ws_tx,
                json!({ "type": "error", "error": "invalid host_id_pub_hex" }),
            )
            .await;
            return;
        }
    };
    let mut host_id_pub = [0u8; 32];
    host_id_pub.copy_from_slice(&pub_bytes);

    let store = Arc::new(FileCredentialStore::new(
        state.data_dir.join("viewer_credentials.postcard"),
    ));
    let identity = match store.load_or_create_identity() {
        Ok(id) => id,
        Err(e) => {
            let _ = send_ws_json(&mut ws_tx, json!({ "type": "error", "error": e.to_string() })).await;
            return;
        }
    };

    let transport_mode = if relay_cfg.is_noise_udp() {
        TransportMode::NoiseUdp
    } else {
        TransportMode::ForceQuic
    };
    let cfg = SessionConfig {
        transport_mode,
        enable_lan_probe: state.lan_probe.load(std::sync::atomic::Ordering::Acquire),
        fec_mode: *state.fec_mode.read().unwrap(),
        capabilities: ClientCapabilities {
            supported_codecs: vec![VideoCodec::H264, VideoCodec::Hevc],
            screen_width: 1920,
            screen_height: 1080,
            refresh_hz: 60,
            dpi: 160,
        },
        ..Default::default()
    };

    let connector = Arc::new(DefaultTransportConnector::new(Arc::new(
        NetworkRouteCache::default(),
    )));

    let cached = store
        .load_credential(&room_id)
        .ok()
        .flatten()
        .filter(|c| c.host_id_pub == host_id_pub);

    let _ = send_ws_json(
        &mut ws_tx,
        json!({ "type": "state", "state": "connecting", "room_id": room_id }),
    )
    .await;

    let cred = if let Some(mut existing) = cached {
        if existing.relay_config != relay_cfg {
            existing.relay_config = relay_cfg.clone();
            let _ = store.save_credential(&existing);
        }
        existing
    } else {
        let controller_name = state.host_name.read().unwrap().clone();
        match enroll_with_vps_key(
            &relay_cfg,
            &room_id,
            host_id_pub,
            &identity,
            &format!("{controller_name}-Web"),
            Arc::clone(&connector) as Arc<dyn core_transport::TransportConnector>,
            store.as_ref(),
            &cfg,
        )
        .await
        {
            Ok(c) => c,
            Err(e) => {
                let _ = send_ws_json(
                    &mut ws_tx,
                    json!({ "type": "error", "error": format!("自动配对失败: {e}") }),
                )
                .await;
                return;
            }
        }
    };

    let (handle, mut event_rx, session_task) = match ClientSession::connect(
        cred,
        identity,
        connector as Arc<dyn core_transport::TransportConnector>,
        cfg,
    ) {
        Ok(parts) => parts,
        Err(e) => {
            let _ = send_ws_json(&mut ws_tx, json!({ "type": "error", "error": e.to_string() })).await;
            return;
        }
    };

    let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
    stats_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut seq_hash_counter: u64 = 1;

    loop {
        tokio::select! {
            biased;
            ev_opt = event_rx.recv() => {
                let Some(ev) = ev_opt else {
                    break;
                };
                match ev {
                    SessionEvent::VideoConfig(vc) => {
                        let pkt = encode_ws_video_config(
                            vc.codec, vc.width, vc.height, vc.fps, &vc.extradata,
                        );
                        if ws_tx.send(Message::Binary(pkt.into())).await.is_err() {
                            break;
                        }
                    }
                    SessionEvent::VideoFrame { timestamp_us, frame, .. } => {
                        let is_idr = frame.is_idr;
                        let pkt = encode_ws_video_frame(timestamp_us, is_idr, &frame.data);
                        if ws_tx.send(Message::Binary(pkt.into())).await.is_err() {
                            break;
                        }
                    }
                    SessionEvent::StateChanged(st) => {
                        let label = match &st {
                            SessionState::Connected { transport } => format!("connected:{transport:?}"),
                            SessionState::Connecting => "connecting".into(),
                            SessionState::WaitingForPeer => "waiting".into(),
                            SessionState::Authenticating => "authenticating".into(),
                            SessionState::Reconnecting { attempt, .. } => format!("reconnecting:{attempt}"),
                            SessionState::Disconnected => "disconnected".into(),
                            SessionState::Replaced => "replaced".into(),
                            SessionState::AuthRejected { reason, .. } => format!("auth_rejected:{reason}"),
                            SessionState::Failed { reason } => format!("failed:{reason}"),
                            SessionState::Pairing => "pairing".into(),
                        };
                        if !send_ws_json(&mut ws_tx, json!({ "type": "state", "state": label })).await {
                            break;
                        }
                        if matches!(st, SessionState::Disconnected | SessionState::Replaced | SessionState::AuthRejected { .. }) {
                            break;
                        }
                    }
                    SessionEvent::HostLockState(ls) => {
                        if !send_ws_json(&mut ws_tx, json!({
                            "type": "lock_state",
                            "locked": ls.locked,
                            "status_hint": ls.status_hint,
                        })).await {
                            break;
                        }
                    }
                    SessionEvent::Clipboard(cb) => {
                        if !send_ws_json(&mut ws_tx, json!({
                            "type": "clipboard",
                            "text": cb.text,
                        })).await {
                            break;
                        }
                    }
                    SessionEvent::AuthRejected { reason, .. } => {
                        let _ = send_ws_json(&mut ws_tx, json!({
                            "type": "error",
                            "error": format!("认证被拒绝: {reason}"),
                        })).await;
                        break;
                    }
                    _ => {}
                }
            }
            _ = stats_tick.tick() => {
                let st = handle.stats();
                let ok = send_ws_json(&mut ws_tx, json!({
                    "type": "stats",
                    "rtt_ms": st.ewma_rtt_ms.round() as u64,
                    "transport": st.active_transport.map(|t| format!("{t:?}")),
                    "direct_path": format!("{:?}", st.direct_path),
                    "rx_bytes": st.rx_bytes,
                    "rx_video_frames": st.rx_video_frames,
                })).await;
                if !ok {
                    break;
                }
            }
            ws_opt = ws_rx.next() => {
                let Some(Ok(msg)) = ws_opt else {
                    break;
                };
                match msg {
                    Message::Text(txt) => {
                        let Ok(cmd) = serde_json::from_str::<ViewerClientCmd>(txt.as_ref()) else {
                            debug!("ignored invalid viewer command");
                            continue;
                        };
                        match cmd {
                            ViewerClientCmd::Touch { points } => {
                                let pts: Vec<TouchPoint> = points
                                    .into_iter()
                                    .take(10)
                                    .map(|p| TouchPoint {
                                        id: p.id,
                                        phase: parse_touch_phase(&p.phase),
                                        x: p.x,
                                        y: p.y,
                                    })
                                    .collect();
                                if !pts.is_empty() {
                                    let _ = handle.try_send_control(core_proto::FramePayload::TouchEvent(TouchEvent { points: pts }));
                                }
                            }
                            ViewerClientCmd::MouseAbs { x, y } => {
                                let _ = handle.try_send_control(core_proto::FramePayload::MouseMoveAbs(MouseMoveAbs { x, y }));
                            }
                            ViewerClientCmd::MouseBtn { button, pressed } => {
                                let _ = handle.try_send_control(core_proto::FramePayload::MouseButton(MouseButtonEvent {
                                    button: parse_mouse_button(&button),
                                    pressed,
                                }));
                            }
                            ViewerClientCmd::MouseWheel { dx, dy } => {
                                let _ = handle.try_send_control(core_proto::FramePayload::MouseWheel(MouseWheel { dx, dy }));
                            }
                            ViewerClientCmd::Key { scancode, vk, pressed, modifiers } => {
                                let _ = handle.try_send_control(core_proto::FramePayload::KeyEvent(KeyEvent {
                                    scancode,
                                    vk,
                                    pressed,
                                    modifiers,
                                }));
                            }
                            ViewerClientCmd::Unicode { text } => {
                                if !text.is_empty() {
                                    let _ = handle.send_unicode_text(text).await;
                                }
                            }
                            ViewerClientCmd::Clipboard { text } => {
                                let h = seq_hash_counter;
                                seq_hash_counter = seq_hash_counter.wrapping_add(1);
                                let _ = handle.send_clipboard(ClipboardSync { seq_hash: h, text }).await;
                            }
                            ViewerClientCmd::SystemAction { action, credential } => {
                                let sa = match action.as_str() {
                                    "lock" => Some(SystemAction::LockScreen),
                                    "unlock" => credential.filter(|s| !s.is_empty()).map(|c| SystemAction::UnlockScreen { credential: c }),
                                    "restart" => Some(SystemAction::Restart),
                                    "shutdown" => Some(SystemAction::Shutdown),
                                    "query_lock" => Some(SystemAction::QueryLockState),
                                    _ => None,
                                };
                                if let Some(a) = sa {
                                    let _ = handle.send_system_action(a).await;
                                }
                            }
                            ViewerClientCmd::DisplayConfig { target_width, target_height, fps, privacy_screen, virtual_display } => {
                                let dc = DisplayConfig {
                                    target_width: if target_width >= 2 { target_width } else { 1920 },
                                    target_height: if target_height >= 2 { target_height } else { 1080 },
                                    fps: fps.clamp(1, 120),
                                    privacy_screen,
                                    virtual_display,
                                };
                                if dc.validate().is_ok() {
                                    let _ = handle.send_display_config(dc).await;
                                }
                            }
                            ViewerClientCmd::QualityConfig { max_bitrate_kbps, min_bitrate_kbps } => {
                                let qc = QualityConfig {
                                    max_bitrate_kbps,
                                    min_bitrate_kbps: min_bitrate_kbps.min(max_bitrate_kbps),
                                    prefer_codec: VideoCodec::H264,
                                };
                                if qc.validate().is_ok() {
                                    let _ = handle.send_quality_config(qc).await;
                                }
                            }
                            ViewerClientCmd::RequestIdr => {
                                let _ = handle.request_idr(core_proto::IdrReason::Recovery).await;
                            }
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        }
    }

    warn!(room_id = %room_id, "closing web viewer session");
    let _ = handle.disconnect().await;
    session_task.abort();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_param_parser_and_ws_binary_framing_roundtrip() {
        let params = parse_query_params("room_id=mob-abc%201&host_id_pub_hex=aa&token=t%2B1");
        assert_eq!(params.get("room_id").map(String::as_str), Some("mob-abc 1"));
        assert_eq!(params.get("host_id_pub_hex").map(String::as_str), Some("aa"));
        assert_eq!(params.get("token").map(String::as_str), Some("t+1"));

        let vc = encode_ws_video_config(VideoCodec::H264, 720, 1600, 60, &[0, 0, 0, 1, 0x67]);
        assert_eq!(vc[0], WS_BIN_VIDEO_CONFIG);
        assert_eq!(vc[1], 0);
        assert_eq!(u16::from_be_bytes([vc[2], vc[3]]), 720);
        assert_eq!(u16::from_be_bytes([vc[4], vc[5]]), 1600);
        assert_eq!(vc[6], 60);
        assert_eq!(&vc[7..], &[0, 0, 0, 1, 0x67]);

        let vf = encode_ws_video_frame(0x0102_0304_0506_0708, true, &[0, 0, 0, 1, 0x65]);
        assert_eq!(vf[0], WS_BIN_VIDEO_FRAME);
        assert_eq!(vf[1], 1);
        assert_eq!(u64::from_be_bytes(vf[2..10].try_into().unwrap()), 0x0102_0304_0506_0708);
        assert_eq!(&vf[10..], &[0, 0, 0, 1, 0x65]);
    }
}
