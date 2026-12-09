use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tracing::{debug, warn};

use crate::config::MAX_CUT_DURATION_S;
use crate::impairment::{LegRuntime, LegUpdate, SimNetState};

const MAX_HTTP_REQ_BYTES: usize = 64 * 1024;
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Deserialize)]
struct LinkConfigRequest {
    #[serde(default = "default_leg_name")]
    leg: String,
    hop: Option<usize>,
    rtt_ms: Option<f64>,
    jitter_ms: Option<f64>,
    bandwidth_kbps: Option<u64>,
    loss_pct: Option<f64>,
    udp_block: Option<bool>,
    link_cut: Option<bool>,
    spike_prob_pct: Option<f32>,
    spike_rtt_ms: Option<u64>,
    spike_duration_ms: Option<u64>,
    reorder_pct: Option<f32>,
    tcp_fakeip_syn_ack_ms: Option<u64>,
    tcp_cold_handshake_stall_ms: Option<u64>,
}

fn default_leg_name() -> String {
    "leg_a".to_string()
}

#[derive(Debug, Deserialize)]
struct PresetRequest {
    preset: String,
}

#[derive(Debug, Deserialize)]
struct CutRequest {
    leg: Option<String>,
    duration_s: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct RestoreRequest {
    leg: Option<String>,
    #[serde(default)]
    udp_block: Option<bool>,
}

pub async fn run_control_http(
    listener: TcpListener,
    state: Arc<SimNetState>,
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
                        warn!(error = %err, "sim-net control http accept error");
                        continue;
                    }
                };
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    if let Err(err) = handle_http_conn(stream, state).await {
                        debug!(peer = %peer, error = %err, "sim-net control http conn error");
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

    let mut content_length: usize = 0;
    for h in req.headers.iter() {
        if h.name.eq_ignore_ascii_case("content-length") {
            let val = std::str::from_utf8(h.value).unwrap_or("").trim();
            content_length = val.parse().context("invalid Content-Length")?;
        }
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

    Ok(Some(ParsedHttpRequest { method, path, body }))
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

fn collect_legs_summary(state: &SimNetState) -> BTreeMap<String, crate::config::LegSummary> {
    state
        .legs
        .iter()
        .map(|(k, v)| (k.clone(), v.summary()))
        .collect()
}

fn target_legs(state: &SimNetState, leg_opt: Option<&str>) -> Result<Vec<Arc<LegRuntime>>> {
    match leg_opt {
        Some(name) => {
            let leg = state
                .legs
                .get(name)
                .cloned()
                .with_context(|| format!("unknown leg '{name}'"))?;
            Ok(vec![leg])
        }
        None => Ok(state.legs.values().cloned().collect()),
    }
}

async fn handle_http_conn(mut stream: TcpStream, state: Arc<SimNetState>) -> Result<()> {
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

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/health") => {
            write_json_response(&mut stream, 200, "OK", &json!({"ok": true})).await
        }
        ("GET", "/status") | ("GET", "/sim-net/status") => {
            let legs = collect_legs_summary(&state);
            let stats = state.telemetry.snapshot();
            write_json_response(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "legs": legs,
                    "stats": stats,
                }),
            )
            .await
        }
        ("GET", "/sim-net/udp-probe") => {
            let summaries = collect_legs_summary(&state);
            let blocked = summaries.values().any(|l| l.udp_block || l.link_cut);
            if blocked {
                state
                    .telemetry
                    .udp_blocked_probes
                    .fetch_add(1, Ordering::Relaxed);
                return write_json_response(
                    &mut stream,
                    503,
                    "Service Unavailable",
                    &json!({
                        "ok": false,
                        "udp_blocked": true,
                        "error": "UDP/QUIC blocked by sim-net",
                    }),
                )
                .await;
            }
            let rtt_ms: f64 = summaries.values().map(|l| l.rtt_ms).max_by(f64::total_cmp).unwrap_or(0.0);
            if rtt_ms > 0.0 && rtt_ms.is_finite() {
                let secs = (rtt_ms / 1000.0).clamp(0.0, 60.0);
                tokio::time::sleep(Duration::from_secs_f64(secs)).await;
            }
            write_json_response(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "udp_blocked": false,
                    "rtt_ms": rtt_ms,
                }),
            )
            .await
        }
        ("POST", "/link") | ("POST", "/sim-net/config") => {
            let parsed: LinkConfigRequest = match serde_json::from_slice(&req.body) {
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
            };
            let Some(leg_rt) = state.legs.get(&parsed.leg) else {
                return write_json_response(
                    &mut stream,
                    400,
                    "Bad Request",
                    &json!({"ok": false, "error": format!("unknown leg '{}'", parsed.leg)}),
                )
                .await;
            };
            let upd = LegUpdate {
                hop: parsed.hop,
                rtt_ms: parsed.rtt_ms,
                jitter_ms: parsed.jitter_ms,
                bandwidth_kbps: parsed.bandwidth_kbps,
                loss_pct: parsed.loss_pct,
                udp_block: parsed.udp_block,
                link_cut: parsed.link_cut,
                spike_prob_pct: parsed.spike_prob_pct,
                spike_rtt_ms: parsed.spike_rtt_ms,
                spike_duration_ms: parsed.spike_duration_ms,
                reorder_pct: parsed.reorder_pct,
                tcp_fakeip_syn_ack_ms: parsed.tcp_fakeip_syn_ack_ms,
                tcp_cold_handshake_stall_ms: parsed.tcp_cold_handshake_stall_ms,
            };
            match leg_rt.apply_update(&upd) {
                Ok(summary) => {
                    if parsed.udp_block == Some(true) {
                        state
                            .telemetry
                            .udp_blocked_probes
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    if parsed.link_cut == Some(true) {
                        state.telemetry.link_cuts.fetch_add(1, Ordering::Relaxed);
                    }
                    write_json_response(
                        &mut stream,
                        200,
                        "OK",
                        &json!({
                            "ok": true,
                            "leg": parsed.leg,
                            "config": summary,
                        }),
                    )
                    .await
                }
                Err(err) => {
                    write_json_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": err.to_string()}),
                    )
                    .await
                }
            }
        }
        ("POST", "/sim-net/preset") => {
            let parsed: PresetRequest = match serde_json::from_slice(&req.body) {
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
            };
            match state.apply_preset(&parsed.preset) {
                Ok(()) => {
                    let legs = collect_legs_summary(&state);
                    write_json_response(
                        &mut stream,
                        200,
                        "OK",
                        &json!({
                            "ok": true,
                            "preset": parsed.preset,
                            "legs": legs,
                        }),
                    )
                    .await
                }
                Err(err) => {
                    write_json_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": err.to_string()}),
                    )
                    .await
                }
            }
        }
        ("POST", "/cut") | ("POST", "/sim-net/cut") => {
            let parsed: CutRequest = if req.body.is_empty() {
                CutRequest {
                    leg: None,
                    duration_s: None,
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

            if let Some(d) = parsed.duration_s {
                if !d.is_finite() || d <= 0.0 || d > MAX_CUT_DURATION_S {
                    return write_json_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({
                            "ok": false,
                            "error": format!("duration_s must be finite and in (0.0, {MAX_CUT_DURATION_S}]")
                        }),
                    )
                    .await;
                }
            }

            let legs = match target_legs(&state, parsed.leg.as_deref()) {
                Ok(v) => v,
                Err(err) => {
                    return write_json_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": err.to_string()}),
                    )
                    .await;
                }
            };

            state.telemetry.link_cuts.fetch_add(1, Ordering::Relaxed);
            let mut gen_ids = Vec::with_capacity(legs.len());
            for leg in &legs {
                let gen_id = leg.set_cut(true);
                gen_ids.push((Arc::clone(leg), gen_id));
            }

            if let Some(dur_s) = parsed.duration_s {
                if dur_s > 0.0 {
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs_f64(dur_s)).await;
                        for (leg, gen_id) in gen_ids {
                            if leg.current_cut_generation() == gen_id {
                                leg.set_cut(false);
                            }
                        }
                    });
                }
            }

            write_json_response(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "duration_s": parsed.duration_s,
                }),
            )
            .await
        }
        ("POST", "/restore") | ("POST", "/sim-net/restore") => {
            let parsed: RestoreRequest = if req.body.is_empty() {
                RestoreRequest {
                    leg: None,
                    udp_block: None,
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

            let legs = match target_legs(&state, parsed.leg.as_deref()) {
                Ok(v) => v,
                Err(err) => {
                    return write_json_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": err.to_string()}),
                    )
                    .await;
                }
            };

            for leg in legs {
                let _ = leg.apply_update(&LegUpdate {
                    link_cut: Some(false),
                    udp_block: parsed.udp_block,
                    ..LegUpdate::default()
                });
            }

            write_json_response(
                &mut stream,
                200,
                "OK",
                &json!({"ok": true, "restored": true}),
            )
            .await
        }
        ("POST", "/reset") | ("POST", "/sim-net/reset") => {
            if let Err(err) = state.reset_all() {
                return write_json_response(
                    &mut stream,
                    500,
                    "Internal Server Error",
                    &json!({"ok": false, "error": err.to_string()}),
                )
                .await;
            }
            let legs = collect_legs_summary(&state);
            write_json_response(
                &mut stream,
                200,
                "OK",
                &json!({"ok": true, "legs": legs}),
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
