use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use core_client::{HostHandle, TrustStoreRepository};
use core_proto::{DisplayConfig, RelayEndpointConfig};
use qrcode::QrCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tracing::{debug, warn};

use crate::control::{ControlDispatcher, InputRecord};
use crate::display::{DisplayManager, DisplayState};
use crate::error::HostError;
use crate::flow::HostFlowBridge;

const MAX_HTTP_REQ_BYTES: usize = 128 * 1024;
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Shared host state exposed to the localhost HTTP/IPC server and WebUI.
pub struct HostIpcState {
    pub room_id: String,
    pub ui_shell_alive: AtomicBool,
    pub active_sessions: AtomicUsize,
    pub tray_pid: Mutex<Option<u32>>,
    pub trust_repo: Arc<dyn TrustStoreRepository>,
    pub host_handle: Option<HostHandle>,
    pub relay_config: Option<RelayEndpointConfig>,
    pub display_mgr: Arc<dyn DisplayManager>,
    pub dispatcher: Arc<ControlDispatcher>,
    pub flow: Arc<Mutex<HostFlowBridge>>,
    pub capture_reconfigure_tx: watch::Sender<(u16, u16, u8)>,
    pub media_epoch: Arc<AtomicU64>,
    pub need_video_config_flag: Arc<AtomicBool>,
    pub force_idr_flag: Arc<AtomicBool>,
    pub static_capture: Arc<AtomicBool>,
    pub encoded_frames: Arc<AtomicU64>,
    pub skipped_frames: Arc<AtomicU64>,
}

#[derive(Debug, Deserialize)]
struct CreatePairingReq {
    #[serde(default)]
    ttl_s: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct RevokeDeviceReq {
    device_id: String,
}

#[derive(Debug, Deserialize)]
struct RegisterUiReq {
    #[serde(default)]
    pid: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct UpdateCaptureReq {
    static_mode: bool,
}

#[derive(Debug, Deserialize)]
struct UpdateDisplayReq {
    #[serde(default)]
    target_width: Option<u16>,
    #[serde(default)]
    target_height: Option<u16>,
    #[serde(default)]
    fps: Option<u8>,
    #[serde(default)]
    privacy_screen: Option<bool>,
    #[serde(default)]
    virtual_display: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct HostStateSnapshot {
    pub room_id: String,
    pub ui_shell_alive: bool,
    pub ui_shell_pid: Option<u32>,
    pub active_sessions: usize,
    pub forced_idr_count: u64,
    pub encoded_frames: u64,
    pub skipped_frames: u64,
    pub flow_state: &'static str,
    pub bitrate_kbps: u32,
    pub display_config: DisplayState,
    pub quality_config: QualityConfigJson,
    pub clipboard_text: String,
    pub received_inputs: Vec<InputRecord>,
}

#[derive(Debug, Serialize)]
pub struct QualityConfigJson {
    pub max_bitrate_kbps: u32,
    pub min_bitrate_kbps: u32,
    pub prefer_codec: u8,
}

impl HostIpcState {
    pub fn snapshot(&self) -> HostStateSnapshot {
        let (forced_idr_count, flow_state, bitrate_kbps, qc) = {
            let flow = self.flow.lock().unwrap();
            (
                flow.forced_idr_count(),
                flow.state_label().as_str(),
                flow.target_bitrate_kbps(),
                flow.quality_config(),
            )
        };
        HostStateSnapshot {
            room_id: self.room_id.clone(),
            ui_shell_alive: self.ui_shell_alive.load(Ordering::Acquire),
            ui_shell_pid: *self.tray_pid.lock().unwrap(),
            active_sessions: self.active_sessions.load(Ordering::Acquire),
            forced_idr_count,
            encoded_frames: self.encoded_frames.load(Ordering::Acquire),
            skipped_frames: self.skipped_frames.load(Ordering::Acquire),
            flow_state,
            bitrate_kbps,
            display_config: self.display_mgr.current(),
            quality_config: QualityConfigJson {
                max_bitrate_kbps: qc.max_bitrate_kbps,
                min_bitrate_kbps: qc.min_bitrate_kbps,
                prefer_codec: qc.prefer_codec as u8,
            },
            clipboard_text: self.dispatcher.clipboard_text(),
            received_inputs: self.dispatcher.received_inputs(),
        }
    }
}

pub async fn run_ipc_server(
    listener: TcpListener,
    state: Arc<HostIpcState>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), HostError> {
    loop {
        tokio::select! {
            biased;
            res = shutdown.changed() => {
                if res.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(v) => v,
                    Err(err) => {
                        warn!(error = %err, "IPC accept error");
                        continue;
                    }
                };
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    if let Err(err) = handle_http_conn(stream, state).await {
                        debug!(peer = %peer, error = %err, "IPC connection error");
                    }
                });
            }
        }
    }
    Ok(())
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    body: Vec<u8>,
}

async fn read_http_request(stream: &mut TcpStream) -> Result<Option<ParsedHttpRequest>, HostError> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let mut header_end = None;

    while header_end.is_none() {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(HostError::Ipc(
                "unexpected EOF while reading HTTP headers".into(),
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > MAX_HTTP_REQ_BYTES {
            return Err(HostError::Ipc("HTTP request too large".into()));
        }
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = Some(pos + 4);
        }
    }

    let hdr_end = header_end.unwrap();
    let mut headers_buf = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers_buf);
    let status = req
        .parse(&buf[..hdr_end])
        .map_err(|e| HostError::Ipc(format!("malformed HTTP request: {e}")))?;
    if !status.is_complete() {
        return Err(HostError::Ipc("incomplete HTTP headers".into()));
    }

    let method = req
        .method
        .ok_or_else(|| HostError::Ipc("missing HTTP method".into()))?
        .to_string();
    let raw_path = req
        .path
        .ok_or_else(|| HostError::Ipc("missing HTTP path".into()))?;
    let path = raw_path.split('?').next().unwrap_or(raw_path).to_string();

    let mut content_length: usize = 0;
    for h in req.headers.iter() {
        if h.name.eq_ignore_ascii_case("content-length") {
            let val = std::str::from_utf8(h.value).unwrap_or("").trim();
            content_length = val
                .parse()
                .map_err(|_| HostError::Ipc("invalid Content-Length".into()))?;
        }
    }
    if content_length > MAX_HTTP_REQ_BYTES {
        return Err(HostError::Ipc("HTTP body too large".into()));
    }

    let mut body = buf[hdr_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(HostError::Ipc("unexpected EOF while reading HTTP body".into()));
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);

    Ok(Some(ParsedHttpRequest { method, path, body }))
}

async fn write_response(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> Result<(), HostError> {
    let head = format!(
        "HTTP/1.1 {status_code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}

async fn write_json(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    value: &serde_json::Value,
) -> Result<(), HostError> {
    let body = serde_json::to_vec(value)
        .map_err(|e| HostError::Ipc(format!("failed to serialize JSON: {e}")))?;
    write_response(stream, status_code, reason, "application/json", &body).await
}

fn render_ascii_qr(data: &str) -> String {
    match QrCode::new(data.as_bytes()) {
        Ok(code) => code
            .render::<char>()
            .quiet_zone(false)
            .module_dimensions(2, 1)
            .build(),
        Err(_) => String::new(),
    }
}

async fn handle_http_conn(mut stream: TcpStream, state: Arc<HostIpcState>) -> Result<(), HostError> {
    let req = match tokio::time::timeout(HTTP_READ_TIMEOUT, read_http_request(&mut stream)).await {
        Ok(Ok(Some(r))) => r,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(err)) => {
            let _ = write_json(
                &mut stream,
                400,
                "Bad Request",
                &json!({"ok": false, "error": err.to_string()}),
            )
            .await;
            return Ok(());
        }
        Err(_) => {
            let _ = write_json(
                &mut stream,
                408,
                "Request Timeout",
                &json!({"ok": false, "error": "HTTP request timeout"}),
            )
            .await;
            return Ok(());
        }
    };

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") => {
            write_response(
                &mut stream,
                200,
                "OK",
                "text/html; charset=utf-8",
                WEBUI_HTML.as_bytes(),
            )
            .await
        }
        ("GET", "/health") => write_json(&mut stream, 200, "OK", &json!({"ok": true})).await,
        ("GET", "/host/state") => {
            let snap = state.snapshot();
            let val = serde_json::to_value(snap)
                .map_err(|e| HostError::Ipc(format!("serialize snapshot failed: {e}")))?;
            write_json(&mut stream, 200, "OK", &val).await
        }
        ("GET", "/host/devices") => {
            let devices: Vec<serde_json::Value> = if let Some(ref handle) = state.host_handle {
                handle
                    .list_trusted_devices()
                    .into_iter()
                    .map(|d| {
                        json!({
                            "device_id": d.device_id,
                            "device_name": d.device_name,
                            "revoked": d.revoked,
                            "paired_at": d.paired_at,
                        })
                    })
                    .collect()
            } else {
                let store = state.trust_repo.load_trust_store()?;
                store
                    .list()
                    .into_iter()
                    .map(|d| {
                        json!({
                            "device_id": d.device_id,
                            "device_name": d.device_name,
                            "revoked": d.revoked,
                            "paired_at": d.paired_at,
                        })
                    })
                    .collect()
            };
            write_json(&mut stream, 200, "OK", &json!({"devices": devices})).await
        }
        ("POST", "/host/pairing/create") => {
            let mut requested_ttl_s: Option<f64> = None;
            if !req.body.is_empty() {
                let parsed: Result<CreatePairingReq, _> = serde_json::from_slice(&req.body);
                match parsed {
                    Ok(p) => {
                        if let Some(ttl) = p.ttl_s {
                            if !ttl.is_finite() || ttl <= 0.0 {
                                return write_json(
                                    &mut stream,
                                    400,
                                    "Bad Request",
                                    &json!({"ok": false, "error": "ttl_s must be positive"}),
                                )
                                .await;
                            }
                            requested_ttl_s = Some(ttl);
                        }
                    }
                    Err(err) => {
                        return write_json(
                            &mut stream,
                            400,
                            "Bad Request",
                            &json!({"ok": false, "error": format!("invalid JSON: {err}")}),
                        )
                        .await;
                    }
                }
            }

            let Some(ref handle) = state.host_handle else {
                return write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({"ok": false, "error": "host session manager not configured with relay_cfg"}),
                )
                .await;
            };
            let Some(ref relay_cfg) = state.relay_config else {
                return write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({"ok": false, "error": "relay_cfg not configured"}),
                )
                .await;
            };

            let default_ttl_ms = core_proto::DEFAULT_PAIRING_TTL_MS;
            let ttl_ms = requested_ttl_s
                .map(|s| (s * 1000.0).ceil().clamp(1.0, (86_400_000u64 * 365) as f64) as u64)
                .unwrap_or(default_ttl_ms);
            let actual_now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let anchored_now_ms = if ttl_ms <= default_ttl_ms {
                actual_now_ms.saturating_sub(default_ttl_ms - ttl_ms)
            } else {
                actual_now_ms.saturating_add(ttl_ms - default_ttl_ms)
            };

            match handle.create_pairing_session_at(relay_cfg.clone(), anchored_now_ms) {
                Ok((pair_uri, bundle)) => {
                    let qr_ascii = render_ascii_qr(&pair_uri);
                    write_json(
                        &mut stream,
                        200,
                        "OK",
                        &json!({
                            "ok": true,
                            "pairing_code": bundle.pairing_code,
                            "pair_uri": pair_uri,
                            "qr_ascii": qr_ascii,
                        }),
                    )
                    .await
                }
                Err(err) => {
                    write_json(
                        &mut stream,
                        500,
                        "Internal Server Error",
                        &json!({"ok": false, "error": err.to_string()}),
                    )
                    .await
                }
            }
        }
        ("POST", "/host/devices/revoke") => {
            let parsed: RevokeDeviceReq = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(err) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": format!("invalid JSON: {err}")}),
                    )
                    .await;
                }
            };
            let device_id = parsed.device_id.trim().to_string();
            let revoked = if device_id.is_empty() {
                false
            } else if let Some(ref handle) = state.host_handle {
                handle.revoke_device(&device_id).await?
            } else {
                let mut store = state.trust_repo.load_trust_store()?;
                let changed = store.revoke(&device_id);
                if changed {
                    state.trust_repo.save_trust_store(&store)?;
                }
                changed
            };
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "revoked": revoked,
                    "device_id": device_id,
                }),
            )
            .await
        }
        ("POST", "/host/ui/register") => {
            let pid = if req.body.is_empty() {
                None
            } else {
                match serde_json::from_slice::<RegisterUiReq>(&req.body) {
                    Ok(v) => v.pid,
                    Err(err) => {
                        return write_json(
                            &mut stream,
                            400,
                            "Bad Request",
                            &json!({"ok": false, "error": format!("invalid JSON: {err}")}),
                        )
                        .await;
                    }
                }
            };
            *state.tray_pid.lock().unwrap() = pid;
            state.ui_shell_alive.store(true, Ordering::Release);
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({"ok": true, "ui_shell_alive": true}),
            )
            .await
        }
        ("POST", "/host/ui/kill") => {
            if !req.body.is_empty() && serde_json::from_slice::<serde_json::Value>(&req.body).is_err() {
                return write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({"ok": false, "error": "invalid JSON"}),
                )
                .await;
            }
            let pid = state.tray_pid.lock().unwrap().take();
            if let Some(pid) = pid {
                #[cfg(windows)]
                {
                    let _ = std::process::Command::new("taskkill")
                        .args(["/PID", &pid.to_string(), "/F"])
                        .output();
                }
                #[cfg(not(windows))]
                let _ = pid;
            }
            state.ui_shell_alive.store(false, Ordering::Release);
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({"ok": true, "ui_shell_alive": false}),
            )
            .await
        }
        ("POST", "/host/display") => {
            let req_body: UpdateDisplayReq = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(err) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": format!("invalid JSON: {err}")}),
                    )
                    .await;
                }
            };
            let cur = state.display_mgr.current();
            let cfg = DisplayConfig {
                target_width: req_body.target_width.unwrap_or(cur.target_width),
                target_height: req_body.target_height.unwrap_or(cur.target_height),
                fps: req_body.fps.unwrap_or(cur.fps),
                privacy_screen: req_body.privacy_screen.unwrap_or(cur.privacy_screen),
                virtual_display: req_body.virtual_display.unwrap_or(cur.virtual_display),
            };
            let next = match state.display_mgr.apply_config(cfg) {
                Ok(s) => s,
                Err(err) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": err.to_string()}),
                    )
                    .await;
                }
            };
            if next.target_width != cur.target_width
                || next.target_height != cur.target_height
                || next.fps != cur.fps
            {
                state.media_epoch.fetch_add(1, Ordering::AcqRel);
                state.need_video_config_flag.store(true, Ordering::Release);
                let _ = state
                    .capture_reconfigure_tx
                    .send((next.target_width, next.target_height, next.fps));
                state.force_idr_flag.store(true, Ordering::Release);
            }
            let dc_val = serde_json::to_value(next)
                .map_err(|e| HostError::Ipc(format!("serialize display_config failed: {e}")))?;
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({"ok": true, "display_config": dc_val}),
            )
            .await
        }
        ("POST", "/host/capture") => {
            let parsed: UpdateCaptureReq = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(err) => {
                    return write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": format!("invalid JSON: {err}")}),
                    )
                    .await;
                }
            };
            state
                .static_capture
                .store(parsed.static_mode, Ordering::Release);
            write_json(
                &mut stream,
                200,
                "OK",
                &json!({"ok": true, "static_mode": parsed.static_mode}),
            )
            .await
        }
        _ => {
            write_json(
                &mut stream,
                404,
                "Not Found",
                &json!({"ok": false, "error": format!("unknown route {} {}", req.method, req.path)}),
            )
            .await
        }
    }
}

const WEBUI_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>Windows Host Control Panel</title>
<style>
  :root { --bg: #0f172a; --card: #1e293b; --text: #f8fafc; --muted: #94a3b8; --accent: #38bdf8; --danger: #ef4444; --ok: #22c55e; }
  body { margin: 0; font-family: system-ui, -apple-system, Segoe UI, sans-serif; background: var(--bg); color: var(--text); padding: 24px; }
  .wrap { max-width: 880px; margin: 0 auto; display: grid; gap: 16px; }
  .card { background: var(--card); border-radius: 10px; padding: 16px 20px; border: 1px solid #334155; }
  h1, h2 { margin: 0 0 12px 0; font-weight: 600; }
  .row { display: flex; flex-wrap: wrap; gap: 12px; align-items: center; }
  .pill { padding: 4px 10px; border-radius: 999px; font-size: 13px; background: #0f172a; color: var(--accent); }
  button { background: var(--accent); color: #0f172a; border: 0; padding: 8px 14px; border-radius: 6px; font-weight: 600; cursor: pointer; }
  button.danger { background: var(--danger); color: white; }
  button.secondary { background: #334155; color: var(--text); }
  pre { background: #020617; padding: 12px; border-radius: 6px; overflow-x: auto; font-size: 12px; line-height: 1.15; }
  table { width: 100%; border-collapse: collapse; font-size: 14px; }
  th, td { text-align: left; padding: 8px; border-bottom: 1px solid #334155; }
</style>
</head>
<body>
<div class="wrap">
  <div class="card">
    <h1>Windows Host Daemon</h1>
    <div class="row" id="summary">Loading...</div>
  </div>
  <div class="card">
    <h2>First-Time Pairing (R3)</h2>
    <div class="row">
      <button onclick="createPairing()">Generate One-Time Pairing Code</button>
    </div>
    <div id="pairBox" style="margin-top:12px;"></div>
  </div>
  <div class="card">
    <h2>Display &amp; Privacy Screen</h2>
    <div class="row">
      <button onclick="togglePrivacy(true)">Enable Privacy Blackout</button>
      <button class="secondary" onclick="togglePrivacy(false)">Disable Privacy Blackout</button>
    </div>
    <div id="dispBox" style="margin-top:8px;color:var(--muted);font-size:14px;"></div>
  </div>
  <div class="card">
    <h2>Trusted Devices</h2>
    <table>
      <thead><tr><th>Device ID</th><th>Name</th><th>Status</th><th>Action</th></tr></thead>
      <tbody id="devBody"></tbody>
    </table>
  </div>
</div>
<script>
function makePill(text) {
  const span = document.createElement('span');
  span.className = 'pill';
  span.textContent = text;
  return span;
}
async function refresh() {
  try {
    const [stRes, devRes] = await Promise.all([fetch('/host/state'), fetch('/host/devices')]);
    const st = await stRes.json();
    const dv = await devRes.json();
    const summaryEl = document.getElementById('summary');
    summaryEl.replaceChildren(
      makePill(`Room: ${st.room_id}`),
      makePill(`Sessions: ${st.active_sessions}`),
      makePill(`Flow: ${st.flow_state}`),
      makePill(`Bitrate: ${st.bitrate_kbps} kbps`),
      makePill(`UI Shell: ${st.ui_shell_alive ? 'Alive' : 'Detached'}`)
    );
    const dc = st.display_config;
    document.getElementById('dispBox').textContent =
      `${dc.target_width}x${dc.target_height} @ ${dc.fps}Hz | Privacy: ${dc.privacy_screen} | Virtual: ${dc.virtual_display}`;
    const body = document.getElementById('devBody');
    body.replaceChildren();
    for (const d of (dv.devices || [])) {
      const tr = document.createElement('tr');
      const tdId = document.createElement('td');
      const codeEl = document.createElement('code');
      codeEl.textContent = String(d.device_id ?? '');
      tdId.appendChild(codeEl);

      const tdName = document.createElement('td');
      tdName.textContent = String(d.device_name ?? '');

      const tdStatus = document.createElement('td');
      tdStatus.textContent = d.revoked ? 'Revoked' : 'Active';

      const tdAction = document.createElement('td');
      if (d.revoked) {
        tdAction.textContent = '-';
      } else {
        const btn = document.createElement('button');
        btn.className = 'danger';
        btn.textContent = 'Revoke';
        btn.addEventListener('click', () => revoke(String(d.device_id ?? '')));
        tdAction.appendChild(btn);
      }

      tr.append(tdId, tdName, tdStatus, tdAction);
      body.appendChild(tr);
    }
  } catch (e) {}
}
async function createPairing() {
  const r = await fetch('/host/pairing/create', { method: 'POST', headers: {'Content-Type':'application/json'}, body: '{}' });
  const j = await r.json();
  const box = document.getElementById('pairBox');
  if (!j.ok) { box.textContent = j.error || 'Failed'; return; }
  const p = document.createElement('p');
  p.append('Code: ');
  const strong = document.createElement('strong');
  strong.textContent = String(j.pairing_code ?? '');
  p.appendChild(strong);
  const uriPre = document.createElement('pre');
  uriPre.textContent = String(j.pair_uri ?? '');
  const nodes = [p, uriPre];
  if (j.qr_ascii) {
    const qrPre = document.createElement('pre');
    qrPre.textContent = String(j.qr_ascii);
    nodes.push(qrPre);
  }
  box.replaceChildren(...nodes);
}
async function revoke(id) {
  await fetch('/host/devices/revoke', { method: 'POST', headers: {'Content-Type':'application/json'}, body: JSON.stringify({device_id: id}) });
  refresh();
}
async function togglePrivacy(on) {
  await fetch('/host/display', { method: 'POST', headers: {'Content-Type':'application/json'}, body: JSON.stringify({privacy_screen: on}) });
  refresh();
}
refresh();
setInterval(refresh, 1500);
</script>
</body>
</html>
"#;
