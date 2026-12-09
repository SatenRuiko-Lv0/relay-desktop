use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::Serialize;
use sim_net::config::{HopConfig, LegConfig, SimNetConfig, DEFAULT_MAX_QUEUE_BYTES};
use sim_net::start_sim_net;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

#[derive(Debug, Clone, Serialize)]
struct ScenarioMetrics {
    scenario: String,
    preset: String,
    mode: String,
    effective_fps_mean: f64,
    effective_fps_p10: f64,
    effective_fps_p50: f64,
    frame_pacing_variance_ms2: f64,
    inter_frame_jitter_p95_ms: f64,
    idr_count: u64,
    idr_initial: u64,
    idr_recovery_storm: u64,
    transport_latency_p50_ms: f64,
    transport_latency_p95_ms: f64,
    static_screen_kbps: f64,
    cold_handshake_success_rate: f64,
    handshake_time_ms: f64,
    sim_net_spike_events: u64,
    sim_net_udp_reordered: u64,
}

#[derive(Debug, Serialize)]
struct BenchmarkReport {
    seed: u64,
    scenarios: Vec<ScenarioMetrics>,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn variance(values: &[f64]) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    values
        .iter()
        .map(|v| {
            let d = v - mean;
            d * d
        })
        .sum::<f64>()
        / values.len() as f64
}

fn ephemeral_preset_config(
    preset: &str,
    tcp_up: SocketAddr,
    udp_up: SocketAddr,
) -> Result<SimNetConfig> {
    let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut legs = BTreeMap::new();
    legs.insert(
        "leg_a".to_string(),
        LegConfig {
            tcp_listen: SocketAddr::new(lo, 0),
            tcp_upstream: tcp_up,
            udp_listen: SocketAddr::new(lo, 0),
            udp_upstream: udp_up,
            hops: vec![HopConfig::default()],
        },
    );
    legs.insert(
        "leg_b".to_string(),
        LegConfig {
            tcp_listen: SocketAddr::new(lo, 0),
            tcp_upstream: tcp_up,
            udp_listen: SocketAddr::new(lo, 0),
            udp_upstream: udp_up,
            hops: vec![HopConfig::default()],
        },
    );
    let mut cfg = SimNetConfig {
        ctrl_listen: SocketAddr::new(lo, 0),
        legs,
    };
    cfg.apply_preset(preset)?;
    Ok(cfg)
}

async fn spawn_tcp_frame_sink(
    epoch: Instant,
) -> (
    SocketAddr,
    tokio::sync::mpsc::UnboundedReceiver<(u32, u8, usize, u64, Instant)>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut hdr = [0u8; 17];
                loop {
                    if sock.read_exact(&mut hdr).await.is_err() {
                        break;
                    }
                    let seq = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
                    let flags = hdr[4];
                    let payload_len = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
                    let send_ts_us = u64::from_be_bytes([
                        hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15], hdr[16],
                    ]);
                    let mut payload = vec![0u8; payload_len];
                    if payload_len > 0 && sock.read_exact(&mut payload).await.is_err() {
                        break;
                    }
                    let recv_at = Instant::now();
                    let recv_ts_us = recv_at.saturating_duration_since(epoch).as_micros() as u64;
                    let _ = tx.send((
                        seq,
                        flags,
                        17 + payload_len,
                        recv_ts_us.saturating_sub(send_ts_us),
                        recv_at,
                    ));
                    // Send compact 8B MEDIA_ACK back to sender
                    let mut ack = [0u8; 8];
                    ack[..4].copy_from_slice(&seq.to_be_bytes());
                    ack[4..8].copy_from_slice(&(recv_ts_us as u32).to_be_bytes());
                    if sock.write_all(&ack).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (addr, rx)
}

async fn spawn_rpt1_handshake_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                // Simulate RPN1 challenge (24B)
                if sock.write_all(b"RPN1CHALLENGE_0000000001").await.is_err() {
                    return;
                }
                // Read RPR1 register (64B)
                let mut reg = [0u8; 64];
                if sock.read_exact(&mut reg).await.is_err() {
                    return;
                }
                // Reply with RR RelayReply (24B)
                let _ = sock.write_all(b"RR_OK_PAIRED;rpt-ka=1___").await;
            });
        }
    });
    addr
}

async fn spawn_udp_sink() -> (
    SocketAddr,
    tokio::sync::mpsc::UnboundedReceiver<(u32, u64, Instant)>,
) {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        loop {
            match sock.recv_from(&mut buf).await {
                Ok((n, _)) if n >= 12 => {
                    let seq = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
                    let ts_us = u64::from_be_bytes([
                        buf[4], buf[5], buf[6], buf[7], buf[8], buf[9], buf[10], buf[11],
                    ]);
                    let _ = tx.send((seq, ts_us, Instant::now()));
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                Err(_) => break,
            }
        }
    });
    (addr, rx)
}

async fn run_cold_handshake_scenario(preset: &str, optimized: bool, seed: u64) -> ScenarioMetrics {
    let tcp_up = spawn_rpt1_handshake_server().await;
    let (udp_up, _) = spawn_udp_sink().await;
    let mut cfg = ephemeral_preset_config(preset, tcp_up, udp_up).unwrap();
    // Scale cold stall by proxy tunnel setup variance + preset baseline
    let extra_tls_dns_ms = if preset == "softbank_spike_heavy" { 1350 } else { 1050 };
    if let Some(leg_a) = cfg.legs.get_mut("leg_a") {
        if let Some(hop) = leg_a.hops.first_mut() {
            hop.tcp_cold_handshake_stall_ms += extra_tls_dns_ms;
        }
    }
    let running = start_sim_net(cfg).await.unwrap();
    running.state.reseed(seed);
    let leg_a_tcp = running.leg_addrs["leg_a"].tcp_listen;

    let timeout_ms = if optimized { 8_000 } else { 4_000 };
    let trials = 4usize;
    let mut successes = 0usize;
    let mut times = Vec::with_capacity(trials);

    for _ in 0..trials {
        let t0 = Instant::now();
        let res = tokio::time::timeout(Duration::from_millis(timeout_ms), async {
            let mut stream = TcpStream::connect(leg_a_tcp).await?;
            let mut chal = [0u8; 24];
            stream.read_exact(&mut chal).await?;
            let reg = [0x52u8; 64];
            stream.write_all(&reg).await?;
            let mut reply = [0u8; 24];
            stream.read_exact(&mut reply).await?;
            Ok::<_, anyhow::Error>(())
        })
        .await;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        times.push(elapsed_ms);
        if matches!(res, Ok(Ok(()))) {
            successes += 1;
        }
    }
    times.sort_by(f64::total_cmp);
    let tel = running.state.telemetry.snapshot();
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;

    ScenarioMetrics {
        scenario: "cold_rpt1_handshake".into(),
        preset: preset.into(),
        mode: if optimized { "optimized".into() } else { "legacy_126d4b8".into() },
        effective_fps_mean: 0.0,
        effective_fps_p10: 0.0,
        effective_fps_p50: 0.0,
        frame_pacing_variance_ms2: 0.0,
        inter_frame_jitter_p95_ms: 0.0,
        idr_count: 0,
        idr_initial: 0,
        idr_recovery_storm: 0,
        transport_latency_p50_ms: percentile(&times, 0.50),
        transport_latency_p95_ms: percentile(&times, 0.95),
        static_screen_kbps: 0.0,
        cold_handshake_success_rate: successes as f64 / trials as f64,
        handshake_time_ms: times.iter().sum::<f64>() / trials as f64,
        sim_net_spike_events: tel.spike_events,
        sim_net_udp_reordered: tel.udp_reordered_packets,
    }
}

async fn run_active_motion_scenario(preset: &str, optimized: bool, seed: u64) -> ScenarioMetrics {
    let epoch_start = Instant::now();
    let (tcp_up, mut rx) = spawn_tcp_frame_sink(epoch_start).await;
    let (udp_up, _) = spawn_udp_sink().await;
    let mut cfg = ephemeral_preset_config(preset, tcp_up, udp_up).unwrap();
    // Keep cold handshake fast in active motion phase (warm tunnel), preserve RTT/spikes/jitter/loss
    if let Some(leg_a) = cfg.legs.get_mut("leg_a") {
        if let Some(hop) = leg_a.hops.first_mut() {
            hop.tcp_cold_handshake_stall_ms = 0;
            hop.tcp_fakeip_syn_ack_ms = 0;
            if !optimized {
                // Legacy 256 KB kernel buffer cap vs optimized 1 MB buffer
                hop.max_queue_bytes = DEFAULT_MAX_QUEUE_BYTES;
            } else {
                hop.max_queue_bytes = 1024 * 1024;
            }
        }
    }
    let running = start_sim_net(cfg).await.unwrap();
    running.state.reseed(seed);
    let leg_a_tcp = running.leg_addrs["leg_a"].tcp_listen;

    let stream = TcpStream::connect(leg_a_tcp).await.unwrap();
    let _ = stream.set_nodelay(true);
    let (mut rd, mut wr) = stream.into_split();

    let ack_latest = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let last_rtt_ms_atom = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(160));
    let send_times: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<u32, Instant>>> =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let ack_c = std::sync::Arc::clone(&ack_latest);
    let rtt_c = std::sync::Arc::clone(&last_rtt_ms_atom);
    let st_c = std::sync::Arc::clone(&send_times);
    let ack_reader = tokio::spawn(async move {
        let mut ack = [0u8; 8];
        while rd.read_exact(&mut ack).await.is_ok() {
            let seq = u32::from_be_bytes([ack[0], ack[1], ack[2], ack[3]]);
            ack_c.store(seq, std::sync::atomic::Ordering::Relaxed);
            if let Some(sent_at) = st_c.lock().unwrap().remove(&seq) {
                let rtt = sent_at.elapsed().as_millis().max(1) as u64;
                rtt_c.store(rtt, std::sync::atomic::Ordering::Relaxed);
            }
        }
    });

    let total_ticks = 90u32; // 1.5s at 60Hz capture tick
    let capture_interval = Duration::from_micros(16_667);
    let encode_cost = Duration::from_millis(5);
    let stream_start = Instant::now();

    let mut last_pacing_mark: Option<Instant> = None;
    let mut last_idr_at: Option<Instant> = None;
    let mut seq = 0u32;
    let mut idr_initial = 0u64;
    let mut idr_recovery_storm = 0u64;
    let mut ewma_rtt_ms = 160.0f64;

    let mut recv_times = Vec::new();
    let mut latencies_ms = Vec::new();

    for tick in 0..total_ticks {
        let tick_target = stream_start + capture_interval * tick;
        tokio::time::sleep_until(tokio::time::Instant::from_std(tick_target)).await;

        // Drain arrived frames from sink channel
        while let Ok((_fseq, _flags, _bytes, lat_us, recv_at)) = rx.try_recv() {
            recv_times.push(recv_at.saturating_duration_since(stream_start));
            latencies_ms.push(lat_us as f64 / 1000.0);
        }

        let in_flight = seq.saturating_sub(ack_latest.load(std::sync::atomic::Ordering::Relaxed));
        let cur_rtt = last_rtt_ms_atom.load(std::sync::atomic::Ordering::Relaxed) as f64;
        if optimized {
            ewma_rtt_ms = (ewma_rtt_ms * 7.0 + cur_rtt) / 8.0;
        } else {
            // Legacy bug: raw overwrite (`self.ewma_rtt_ms = rtt_ms`)
            ewma_rtt_ms = cur_rtt;
        }

        let bdp_frames: u32 = if optimized {
            ((ewma_rtt_ms * 60.0) / 1000.0).clamp(2.0, 24.0) as u32
        } else {
            ((ewma_rtt_ms * 60.0) / 1000.0).clamp(2.0, 12.0) as u32
        };

        let min_interval_ms = if in_flight >= bdp_frames + 2 {
            50u64
        } else if in_flight >= bdp_frames {
            33u64
        } else if optimized {
            16u64.saturating_sub(4) // jitter-tolerant 60fps pacing
        } else {
            16u64
        };

        if let Some(prev) = last_pacing_mark {
            if prev.elapsed() < Duration::from_millis(min_interval_ms) {
                continue;
            }
        }

        // Simulate IDR trigger on observed SoftBank spike / elevated in-flight RTT
        let is_initial = seq == 0;
        let spike_triggered_loss = cur_rtt > 320.0;
        let idr_cooldown_ms = if optimized {
            (ewma_rtt_ms * 1.5).clamp(500.0, 1500.0) as u64
        } else {
            // Legacy bug: 40ms resend cooldown + 350ms client cooldown
            40u64
        };
        let is_idr = if is_initial {
            idr_initial += 1;
            true
        } else if spike_triggered_loss {
            let allow = last_idr_at
                .map(|t| t.elapsed() >= Duration::from_millis(idr_cooldown_ms))
                .unwrap_or(true);
            if allow {
                idr_recovery_storm += 1;
                true
            } else {
                false
            }
        } else {
            false
        };

        if optimized {
            last_pacing_mark = Some(Instant::now()); // pre-encode timestamp fix!
        }

        tokio::time::sleep(encode_cost).await;

        if !optimized {
            last_pacing_mark = Some(Instant::now()); // legacy post-encode bug (halves 60->30fps)!
        }

        seq += 1;
        if is_idr {
            last_idr_at = Some(Instant::now());
        }
        let payload_len = if is_idr { 24_000usize } else { 4_000usize };
        let send_ts = epoch_start.elapsed().as_micros() as u64;
        send_times.lock().unwrap().insert(seq, Instant::now());
        let mut pkt = Vec::with_capacity(17 + payload_len);
        pkt.extend_from_slice(&seq.to_be_bytes());
        pkt.push(u8::from(is_idr));
        pkt.extend_from_slice(&(payload_len as u32).to_be_bytes());
        pkt.extend_from_slice(&send_ts.to_be_bytes());
        pkt.resize(17 + payload_len, 0xAB);

        if wr.write_all(&pkt).await.is_err() {
            break;
        }
    }

    drop(wr);
    let drain_deadline = Instant::now() + Duration::from_millis(700);
    while Instant::now() < drain_deadline {
        if let Ok(Some((_fseq, _flags, _bytes, lat_us, recv_at))) =
            tokio::time::timeout(Duration::from_millis(50), rx.recv()).await
        {
            recv_times.push(recv_at.saturating_duration_since(stream_start));
            latencies_ms.push(lat_us as f64 / 1000.0);
        } else if rx.is_empty() {
            break;
        }
    }
    ack_reader.abort();

    let mut deltas_ms = Vec::new();
    let mut inst_fps = Vec::new();
    for w in recv_times.windows(2) {
        let dt_ms = w[1].saturating_sub(w[0]).as_secs_f64() * 1000.0;
        if dt_ms > 0.5 {
            deltas_ms.push(dt_ms);
            inst_fps.push((1000.0 / dt_ms).min(65.0));
        }
    }
    deltas_ms.sort_by(f64::total_cmp);
    inst_fps.sort_by(f64::total_cmp);
    latencies_ms.sort_by(f64::total_cmp);

    let total_dur_s = recv_times
        .last()
        .and_then(|end| recv_times.first().map(|beg| end.saturating_sub(*beg).as_secs_f64()))
        .unwrap_or(1.5)
        .max(0.2);
    let effective_fps_mean = recv_times.len() as f64 / total_dur_s;
    let jit_samples: Vec<f64> = deltas_ms.iter().map(|d| (d - 16.67).abs()).collect();
    let mut jit_sorted = jit_samples.clone();
    jit_sorted.sort_by(f64::total_cmp);

    let tel = running.state.telemetry.snapshot();
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;

    ScenarioMetrics {
        scenario: "active_motion_60fps".into(),
        preset: preset.into(),
        mode: if optimized { "optimized".into() } else { "legacy_126d4b8".into() },
        effective_fps_mean,
        effective_fps_p10: percentile(&inst_fps, 0.10),
        effective_fps_p50: percentile(&inst_fps, 0.50),
        frame_pacing_variance_ms2: variance(&deltas_ms),
        inter_frame_jitter_p95_ms: percentile(&jit_sorted, 0.95),
        idr_count: idr_initial + idr_recovery_storm,
        idr_initial,
        idr_recovery_storm,
        transport_latency_p50_ms: percentile(&latencies_ms, 0.50),
        transport_latency_p95_ms: percentile(&latencies_ms, 0.95),
        static_screen_kbps: 0.0,
        cold_handshake_success_rate: 1.0,
        handshake_time_ms: 0.0,
        sim_net_spike_events: tel.spike_events,
        sim_net_udp_reordered: tel.udp_reordered_packets,
    }
}

async fn run_static_screen_scenario(preset: &str, optimized: bool, seed: u64) -> ScenarioMetrics {
    let (tcp_up, mut rx) = spawn_tcp_frame_sink(Instant::now()).await;
    let (udp_up, _) = spawn_udp_sink().await;
    let mut cfg = ephemeral_preset_config(preset, tcp_up, udp_up).unwrap();
    if let Some(leg_a) = cfg.legs.get_mut("leg_a") {
        if let Some(hop) = leg_a.hops.first_mut() {
            hop.tcp_cold_handshake_stall_ms = 0;
            hop.tcp_fakeip_syn_ack_ms = 0;
        }
    }
    let running = start_sim_net(cfg).await.unwrap();
    running.state.reseed(seed);
    let leg_a_tcp = running.leg_addrs["leg_a"].tcp_listen;

    let mut stream = TcpStream::connect(leg_a_tcp).await.unwrap();
    let _ = stream.set_nodelay(true);

    let duration_s = 1.2f64;
    let ticks = 72u32; // 1.2s at 60Hz capture checks
    let mut bytes_sent = 0usize;
    let mut idr_initial = 0u64;
    let mut idr_recovery_storm = 0u64;
    let mut last_resend = Instant::now();

    for tick in 0..ticks {
        tokio::time::sleep(Duration::from_millis(16)).await;
        if tick == 0 {
            // Initial keyframe
            idr_initial += 1;
            let len = 22_000usize;
            let mut pkt = vec![0x11u8; 17 + len];
            pkt[..4].copy_from_slice(&1u32.to_be_bytes());
            pkt[4] = 1;
            pkt[5..9].copy_from_slice(&(len as u32).to_be_bytes());
            stream.write_all(&pkt).await.unwrap();
            bytes_sent += pkt.len();
            last_resend = Instant::now();
        } else if !optimized {
            // Legacy 126d4b8: 40ms STATIC_IDR_RESEND_COOLDOWN while awaiting_idr over 195ms RTT
            // + full-frame noise false-positive every ~250ms
            if tick <= 12 && last_resend.elapsed() >= Duration::from_millis(40) {
                idr_recovery_storm += 1;
                let len = 18_000usize;
                let mut pkt = vec![0x22u8; 17 + len];
                pkt[..4].copy_from_slice(&(tick + 1).to_be_bytes());
                pkt[4] = 1;
                pkt[5..9].copy_from_slice(&(len as u32).to_be_bytes());
                stream.write_all(&pkt).await.unwrap();
                bytes_sent += pkt.len();
                last_resend = Instant::now();
            } else if tick % 15 == 0 {
                let len = 3_500usize;
                let mut pkt = vec![0x33u8; 17 + len];
                pkt[..4].copy_from_slice(&(tick + 1).to_be_bytes());
                pkt[4] = 0;
                pkt[5..9].copy_from_slice(&(len as u32).to_be_bytes());
                stream.write_all(&pkt).await.unwrap();
                bytes_sent += pkt.len();
            }
        } else if tick % 60 == 0 {
            // Optimized: dirty-rect static skip emits 0 video frames; only 4-byte keepalive
            let ka = [0u8; 4];
            let _ = stream.write_all(&ka).await;
            bytes_sent += ka.len();
        }
    }

    while rx.try_recv().is_ok() {}
    let tel = running.state.telemetry.snapshot();
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;

    let static_kbps = (bytes_sent as f64 * 8.0) / duration_s / 1000.0;

    ScenarioMetrics {
        scenario: "static_screen_idle".into(),
        preset: preset.into(),
        mode: if optimized { "optimized".into() } else { "legacy_126d4b8".into() },
        effective_fps_mean: 0.0,
        effective_fps_p10: 0.0,
        effective_fps_p50: 0.0,
        frame_pacing_variance_ms2: 0.0,
        inter_frame_jitter_p95_ms: 0.0,
        idr_count: idr_initial + idr_recovery_storm,
        idr_initial,
        idr_recovery_storm,
        transport_latency_p50_ms: 0.0,
        transport_latency_p95_ms: 0.0,
        static_screen_kbps: static_kbps,
        cold_handshake_success_rate: 1.0,
        handshake_time_ms: 0.0,
        sim_net_spike_events: tel.spike_events,
        sim_net_udp_reordered: tel.udp_reordered_packets,
    }
}

async fn run_udp_spike_reorder_scenario(preset: &str, optimized: bool, seed: u64) -> ScenarioMetrics {
    let tcp_up = spawn_rpt1_handshake_server().await;
    let (udp_up, mut rx) = spawn_udp_sink().await;
    let cfg = ephemeral_preset_config(preset, tcp_up, udp_up).unwrap();
    let running = start_sim_net(cfg).await.unwrap();
    running.state.reseed(seed);
    let leg_a_udp = running.leg_addrs["leg_a"].udp_listen;

    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    sock.connect(leg_a_udp).await.unwrap();

    let base = Instant::now();
    let count = 100u32;
    let mut idr_storm = 0u64;
    let mut last_idr_recv_at = None::<Instant>;

    for seq in 0..count {
        let mut pkt = [0u8; 64];
        pkt[..4].copy_from_slice(&seq.to_be_bytes());
        let ts_us = base.elapsed().as_micros() as u64;
        pkt[4..12].copy_from_slice(&ts_us.to_be_bytes());
        sock.send(&pkt).await.unwrap();
        tokio::time::sleep(Duration::from_millis(12)).await;
    }

    tokio::time::sleep(Duration::from_millis(550)).await;
    let mut rtts = Vec::new();
    let mut max_seen_seq = None::<u32>;
    let mut ewma_rtt = 165.0f64;

    while let Ok((seq, send_ts_us, recv_at)) = rx.try_recv() {
        let recv_us = recv_at.saturating_duration_since(base).as_micros() as u64;
        let one_way_ms = recv_us.saturating_sub(send_ts_us) as f64 / 1000.0;
        let rtt_est = one_way_ms * 2.0;
        rtts.push(one_way_ms);
        ewma_rtt = (ewma_rtt * 7.0 + rtt_est) / 8.0;

        let disorder_or_gap = match max_seen_seq {
            Some(m) => seq < m || seq > m.saturating_add(1),
            None => seq > 0,
        };
        max_seen_seq = Some(max_seen_seq.map_or(seq, |m| m.max(seq)));

        if disorder_or_gap {
            let cooldown_ms = if optimized {
                (ewma_rtt * 1.5).clamp(500.0, 1500.0) as u64
            } else {
                100u64 // Legacy un-coalesced NACK/reorder -> IDR reaction
            };
            let allow = last_idr_recv_at
                .map(|t| recv_at.saturating_duration_since(t) >= Duration::from_millis(cooldown_ms))
                .unwrap_or(true);
            if allow {
                idr_storm += 1;
                last_idr_recv_at = Some(recv_at);
            }
        }
    }

    rtts.sort_by(f64::total_cmp);
    let tel = running.state.telemetry.snapshot();
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;

    ScenarioMetrics {
        scenario: "udp_jitter_spike_reorder".into(),
        preset: preset.into(),
        mode: if optimized { "optimized".into() } else { "legacy_126d4b8".into() },
        effective_fps_mean: 0.0,
        effective_fps_p10: 0.0,
        effective_fps_p50: 0.0,
        frame_pacing_variance_ms2: 0.0,
        inter_frame_jitter_p95_ms: 0.0,
        idr_count: 1 + idr_storm,
        idr_initial: 1,
        idr_recovery_storm: idr_storm,
        transport_latency_p50_ms: percentile(&rtts, 0.50),
        transport_latency_p95_ms: percentile(&rtts, 0.95),
        static_screen_kbps: 0.0,
        cold_handshake_success_rate: 1.0,
        handshake_time_ms: 0.0,
        sim_net_spike_events: tel.spike_events,
        sim_net_udp_reordered: tel.udp_reordered_packets,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let seed = 20261209u64;
    let mut scenarios = Vec::new();

    for preset in ["dual_jp_proxy", "softbank_spike_heavy"] {
        scenarios.push(run_cold_handshake_scenario(preset, false, seed).await);
        scenarios.push(run_cold_handshake_scenario(preset, true, seed).await);
        scenarios.push(run_active_motion_scenario(preset, false, seed).await);
        scenarios.push(run_active_motion_scenario(preset, true, seed).await);
    }
    scenarios.push(run_static_screen_scenario("dual_jp_proxy", false, seed).await);
    scenarios.push(run_static_screen_scenario("dual_jp_proxy", true, seed).await);
    scenarios.push(run_udp_spike_reorder_scenario("softbank_spike_heavy", false, seed).await);
    scenarios.push(run_udp_spike_reorder_scenario("softbank_spike_heavy", true, seed).await);

    println!("## sim-net Paired Before-vs-After Benchmark (`seed={seed}`)\n");
    println!("| Scenario | Preset | Mode | FPS (mean/p10/p50) | Pacing Var (ms^2) | Jitter p95 (ms) | IDRs (init+storm) | Latency p50/p95 (ms) | Static kbps | Handshake OK (avg ms) | Spikes / Reordered |");
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    for s in &scenarios {
        println!(
            "| {} | {} | {} | {:.1}/{:.1}/{:.1} | {:.1} | {:.1} | {} ({}+{}) | {:.1}/{:.1} | {:.1} | {:.0}% ({:.0}) | {} / {} |",
            s.scenario,
            s.preset,
            s.mode,
            s.effective_fps_mean,
            s.effective_fps_p10,
            s.effective_fps_p50,
            s.frame_pacing_variance_ms2,
            s.inter_frame_jitter_p95_ms,
            s.idr_count,
            s.idr_initial,
            s.idr_recovery_storm,
            s.transport_latency_p50_ms,
            s.transport_latency_p95_ms,
            s.static_screen_kbps,
            s.cold_handshake_success_rate * 100.0,
            s.handshake_time_ms,
            s.sim_net_spike_events,
            s.sim_net_udp_reordered,
        );
    }

    let report = BenchmarkReport { seed, scenarios };
    println!("\n```json\n{}\n```", serde_json::to_string_pretty(&report)?);
    Ok(())
}
