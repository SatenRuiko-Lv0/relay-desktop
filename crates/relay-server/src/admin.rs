use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use core_proto::MAX_RELAY_TOKEN_LEN;
use serde::{Deserialize, Serialize};
use serde_json::json;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tracing::{debug, warn};

use crate::config::{generate_hex_token_256, RelayConfig};
use crate::hub::{AuthFailLimiter, RelayHub};

const MAX_HTTP_REQ_BYTES: usize = 64 * 1024;
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ADMIN_CONNS: usize = 32;
const MAX_ADMIN_AUTH_FAILS_PER_IP: usize = 10;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_uri: Option<String>,
    pub kicked_sessions: usize,
}

pub async fn run_admin_server(
    listener: TcpListener,
    state: Arc<AdminState>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let conn_sem = Arc::new(Semaphore::new(MAX_ADMIN_CONNS));
    let auth_limiter = Arc::new(Mutex::new(AuthFailLimiter::new(MAX_ADMIN_AUTH_FAILS_PER_IP)));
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
                let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                    debug!(peer = %peer, "dropping admin connection due to concurrency cap");
                    drop(stream);
                    continue;
                };
                let state = Arc::clone(&state);
                let limiter = Arc::clone(&auth_limiter);
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(err) = handle_admin_conn(stream, peer.ip(), state, limiter).await {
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
    let mut content_length_opt: Option<usize> = None;
    for h in req.headers.iter() {
        let name = h.name.to_ascii_lowercase();
        let val = std::str::from_utf8(h.value).unwrap_or("").trim().to_string();
        if name == "content-length" {
            if content_length_opt.is_some() {
                anyhow::bail!("duplicate Content-Length header");
            }
            let parsed: usize = val.parse().context("invalid Content-Length")?;
            content_length_opt = Some(parsed);
        }
        headers.push((name, val));
    }
    let content_length = content_length_opt.unwrap_or(0);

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

async fn handle_admin_conn(
    mut stream: TcpStream,
    peer_ip: IpAddr,
    state: Arc<AdminState>,
    auth_limiter: Arc<Mutex<AuthFailLimiter>>,
) -> Result<()> {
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

    if auth_limiter.lock().unwrap().is_limited(peer_ip, Instant::now()) {
        return write_json_response(
            &mut stream,
            429,
            "Too Many Requests",
            &json!({"ok": false, "error": "too many failed admin auth attempts"}),
        )
        .await;
    }

    let expected_secret = {
        let cfg = state.config.lock().unwrap();
        cfg.admin_secret.clone()
    };
    if !is_authorized(&req.headers, &expected_secret) {
        auth_limiter.lock().unwrap().record_failure(peer_ip, Instant::now());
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

            // Persist relay.toml and commit live hub token under cfg_arc lock so concurrent
            // rotate-token requests can never invert disk vs memory token state.
            let cfg_arc = Arc::clone(&state.config);
            let hub_for_persist = Arc::clone(&state.hub);
            let cfg_path = state.config_path.clone();
            let token_for_persist = next_token.clone();
            let persist_res = tokio::task::spawn_blocking(move || -> Result<(String, Option<String>)> {
                let mut cfg = cfg_arc.lock().unwrap();
                let mut next_cfg = if let Some(ref path) = cfg_path {
                    match RelayConfig::load(path) {
                        Ok(disk) => disk,
                        Err(_) => cfg.clone(),
                    }
                } else {
                    cfg.clone()
                };
                next_cfg.relay_token = token_for_persist.clone();
                let cfg_uri = next_cfg.to_cfg_uri()?;
                let key_uri = next_cfg.to_key_uri().ok();
                if let Some(ref path) = cfg_path {
                    next_cfg.write_atomic(path)?;
                }
                cfg.relay_token = token_for_persist.clone();
                hub_for_persist.set_token(token_for_persist);
                Ok((cfg_uri, key_uri))
            })
            .await;

            let (cfg_uri, key_uri) = match persist_res {
                Ok(Ok(v)) => v,
                Ok(Err(err)) => {
                    warn!(error = %err, "failed to persist rotated relay_token; keeping previous live token");
                    return write_json_response(
                        &mut stream,
                        500,
                        "Internal Server Error",
                        &json!({"ok": false, "error": format!("failed to persist relay config: {err}")}),
                    )
                    .await;
                }
                Err(err) => {
                    warn!(error = %err, "rotate-token persist task failed");
                    return write_json_response(
                        &mut stream,
                        500,
                        "Internal Server Error",
                        &json!({"ok": false, "error": format!("persist task failed: {err}")}),
                    )
                    .await;
                }
            };

            let kicked_sessions = if payload.kick_existing {
                state.hub.kick_all()
            } else {
                0
            };

            write_json_response(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "relay_token": next_token,
                    "cfg_uri": cfg_uri,
                    "key_uri": key_uri,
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
    let mut stream = tokio::time::timeout(HTTP_IO_TIMEOUT, TcpStream::connect(host_port))
        .await
        .with_context(|| format!("timed out connecting to admin endpoint {host_port}"))?
        .with_context(|| format!("failed to connect to admin endpoint {host_port}"))?;

    let body = serde_json::to_vec(&json!({
        "new_token": new_token,
        "kick_existing": kick_existing,
    }))?;
    let req = format!(
        "POST /admin/rotate-token HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {admin_secret}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    tokio::time::timeout(HTTP_IO_TIMEOUT, async {
        stream.write_all(req.as_bytes()).await?;
        stream.write_all(&body).await?;
        stream.flush().await
    })
    .await
    .context("timed out sending admin rotate-token request")??;

    let mut raw = Vec::new();
    tokio::time::timeout(
        HTTP_IO_TIMEOUT,
        stream.take((MAX_HTTP_REQ_BYTES + 1) as u64).read_to_end(&mut raw),
    )
    .await
    .context("timed out reading admin rotate-token response")??;
    if raw.len() > MAX_HTTP_REQ_BYTES {
        anyhow::bail!("admin rotate-token response exceeded {MAX_HTTP_REQ_BYTES} bytes");
    }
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
