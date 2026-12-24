use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use core_proto::MAX_RELAY_TOKEN_LEN;
use serde::{Deserialize, Serialize};
use serde_json::json;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tracing::{debug, warn};

use crate::config::{generate_hex_token_256, RelayConfig};
use crate::hub::RelayHub;

const MAX_HTTP_REQ_BYTES: usize = 64 * 1024;
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);

pub struct AdminState {
    pub hub: Arc<RelayHub>,
    pub config: Arc<Mutex<RelayConfig>>,
    pub config_path: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct RotateTokenRequest {
    new_token: Option<String>,
    #[serde(default)]
    kick_existing: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RotateTokenResponse {
    pub ok: bool,
    pub relay_token: String,
    pub cfg_uri: String,
    pub kicked_sessions: usize,
}

pub async fn run_admin_server(
    listener: TcpListener,
    state: Arc<AdminState>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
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
                        warn!(error = %err, "admin accept error");
                        continue;
                    }
                };
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    if let Err(err) = handle_admin_conn(stream, state).await {
                        debug!(peer = %peer, error = %err, "admin connection error");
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
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

async fn read_http_request(stream: &mut TcpStream) -> Result<Option<ParsedHttpRequest>> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let mut header_end = None;

    while header_end.is_none() {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            anyhow::bail!("unexpected EOF while reading HTTP headers");
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > MAX_HTTP_REQ_BYTES {
            anyhow::bail!("HTTP request too large");
        }
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = Some(pos + 4);
        }
    }

    let hdr_end = header_end.unwrap();
    let mut headers_buf = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers_buf);
    let status = req.parse(&buf[..hdr_end]).context("malformed HTTP request")?;
    if !status.is_complete() {
        anyhow::bail!("incomplete HTTP headers");
    }

    let method = req.method.context("missing method")?.to_string();
    let raw_path = req.path.context("missing path")?;
    let path = raw_path.split('?').next().unwrap_or(raw_path).to_string();

    let mut headers = Vec::with_capacity(req.headers.len());
    let mut content_length: usize = 0;
    for h in req.headers.iter() {
        let name = h.name.to_ascii_lowercase();
        let val = std::str::from_utf8(h.value).unwrap_or("").trim().to_string();
        if name == "content-length" {
            content_length = val.parse().context("invalid Content-Length")?;
        }
        headers.push((name, val));
    }

    if content_length > MAX_HTTP_REQ_BYTES {
        anyhow::bail!("HTTP body too large");
    }

    let mut body = buf[hdr_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            anyhow::bail!("unexpected EOF while reading HTTP body");
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);

    Ok(Some(ParsedHttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

async fn write_json_response(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    value: &serde_json::Value,
) -> Result<()> {
    let body = serde_json::to_vec(value)?;
    let head = format!(
        "HTTP/1.1 {status_code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await?;
    Ok(())
}

fn is_authorized(headers: &[(String, String)], expected_secret: &str) -> bool {
    if expected_secret.is_empty() {
        return false;
    }
    for (k, v) in headers {
        if k == "x-admin-secret" && bool::from(v.as_bytes().ct_eq(expected_secret.as_bytes())) {
            return true;
        }
        if k == "authorization" {
            if let Some(bearer) = v
                .strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
            {
                if bool::from(bearer.trim().as_bytes().ct_eq(expected_secret.as_bytes())) {
                    return true;
                }
            }
        }
    }
    false
}

async fn handle_admin_conn(mut stream: TcpStream, state: Arc<AdminState>) -> Result<()> {
    let req = match tokio::time::timeout(HTTP_READ_TIMEOUT, read_http_request(&mut stream)).await {
        Ok(Ok(Some(r))) => r,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(err)) => {
            let _ = write_json_response(
                &mut stream,
                400,
                "Bad Request",
                &json!({"ok": false, "error": err.to_string()}),
            )
            .await;
            return Ok(());
        }
        Err(_) => {
            let _ = write_json_response(
                &mut stream,
                408,
                "Request Timeout",
                &json!({"ok": false, "error": "HTTP request read timeout"}),
            )
            .await;
            return Ok(());
        }
    };

    if req.method == "GET" && req.path == "/health" {
        let geo = state.hub.geo_policy_status();
        let (transport_mode, noise_pub_hex) = {
            let cfg = state.config.lock().unwrap();
            let mode = if cfg.noise_only {
                "noise_udp_0rtt"
            } else {
                "legacy"
            };
            (mode, cfg.noise_pub_hex.clone())
        };
        return write_json_response(
            &mut stream,
            200,
            "OK",
            &json!({
                "ok": true,
                "transport": transport_mode,
                "noise_pub_hex": noise_pub_hex,
                "geo_policy_configured": geo.configured,
                "geo_policy_effective": geo.effective,
                "vps_region": geo.vps_region,
                "geo_blocked_total": geo.blocked_count,
            }),
        )
        .await;
    }

    let expected_secret = {
        let cfg = state.config.lock().unwrap();
        cfg.admin_secret.clone()
    };
    if !is_authorized(&req.headers, &expected_secret) {
        return write_json_response(
            &mut stream,
            401,
            "Unauthorized",
            &json!({"ok": false, "error": "missing or invalid admin_secret"}),
        )
        .await;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/admin/status") | ("GET", "/relay/status") => {
            let stats = state.hub.stats();
            write_json_response(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "stats": stats,
                }),
            )
            .await
        }
        ("GET", "/admin/config") | ("GET", "/relay/config") => {
            let cfg = state.config.lock().unwrap().clone();
            let endpoint = cfg.to_endpoint_config()?;
            let cfg_uri = endpoint.to_uri()?;
            let key_uri = cfg.to_key_uri().ok();
            write_json_response(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "room_id": cfg.default_room_id,
                    "wss_url": endpoint.wss_url,
                    "quic_addr": endpoint.quic_addr,
                    "relay_token": state.hub.current_token(),
                    "tls_sha256_hex": cfg.tls_sha256_hex,
                    "noise_pub_hex": cfg.noise_pub_hex,
                    "key_uri": key_uri,
                    "cfg_uri": cfg_uri,
                }),
            )
            .await
        }
        ("POST", "/admin/rotate-token") | ("POST", "/relay/rotate-token") => {
            let payload: RotateTokenRequest = if req.body.is_empty() {
                RotateTokenRequest {
                    new_token: None,
                    kick_existing: false,
                }
            } else {
                match serde_json::from_slice(&req.body) {
                    Ok(v) => v,
                    Err(err) => {
                        return write_json_response(
                            &mut stream,
                            400,
                            "Bad Request",
                            &json!({"ok": false, "error": format!("invalid JSON: {err}")}),
                        )
                        .await;
                    }
                }
            };

            let next_token = match payload.new_token {
                Some(t) => {
                    if t.is_empty() || t.len() > MAX_RELAY_TOKEN_LEN {
                        return write_json_response(
                            &mut stream,
                            400,
                            "Bad Request",
                            &json!({
                                "ok": false,
                                "error": format!("new_token length must be in 1..={MAX_RELAY_TOKEN_LEN}")
                            }),
                        )
                        .await;
                    }
                    t
                }
                None => generate_hex_token_256(),
            };

            state.hub.set_token(next_token.clone());
            let kicked_sessions = if payload.kick_existing {
                state.hub.kick_all()
            } else {
                0
            };

            let cfg_uri = {
                let mut cfg = state.config.lock().unwrap();
                cfg.relay_token = next_token.clone();
                if let Some(ref path) = state.config_path {
                    cfg.write_atomic(path)?;
                }
                cfg.to_cfg_uri()?
            };

            write_json_response(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "relay_token": next_token,
                    "cfg_uri": cfg_uri,
                    "kicked_sessions": kicked_sessions,
                }),
            )
            .await
        }
        _ => {
            write_json_response(
                &mut stream,
                404,
                "Not Found",
                &json!({"ok": false, "error": format!("unknown route {} {}", req.method, req.path)}),
            )
            .await
        }
    }
}

/// Calls `POST /admin/rotate-token` on a live `relay-server` admin HTTP endpoint.
pub async fn call_remote_rotate_token(
    admin_base_url: &str,
    admin_secret: &str,
    new_token: Option<&str>,
    kick_existing: bool,
) -> Result<RotateTokenResponse> {
    let trimmed = admin_base_url.trim().trim_end_matches('/');
    let host_port = trimmed
        .strip_prefix("http://")
        .unwrap_or(trimmed);
    let mut stream = TcpStream::connect(host_port)
        .await
        .with_context(|| format!("failed to connect to admin endpoint {host_port}"))?;

    let body = serde_json::to_vec(&json!({
        "new_token": new_token,
        "kick_existing": kick_existing,
    }))?;
    let req = format!(
        "POST /admin/rotate-token HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {admin_secret}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(req.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("malformed HTTP response from admin server")?
        + 4;
    let mut hdrs = [httparse::EMPTY_HEADER; 32];
    let mut resp = httparse::Response::new(&mut hdrs);
    resp.parse(&raw[..header_end])
        .context("failed to parse admin HTTP response")?;
    let code = resp.code.context("missing HTTP status code")?;
    let resp_body = &raw[header_end..];
    if code != 200 {
        let msg = String::from_utf8_lossy(resp_body);
        anyhow::bail!("admin rotate-token returned HTTP {code}: {msg}");
    }
    let parsed: RotateTokenResponse =
        serde_json::from_slice(resp_body).context("invalid rotate-token JSON response")?;
    Ok(parsed)
}
