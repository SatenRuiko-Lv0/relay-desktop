use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sim_net::config::{HopConfig, LegConfig, SimNetConfig, DEFAULT_MAX_QUEUE_BYTES};
use sim_net::start_sim_net;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

async fn http_call(addr: SocketAddr, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let body_bytes = body
        .map(|v| serde_json::to_vec(v).unwrap())
        .unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body_bytes.len()
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    if !body_bytes.is_empty() {
        stream.write_all(&body_bytes).await.unwrap();
    }
    stream.flush().await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw);
    let code = text
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let json_str = text.split("\r\n\r\n").nth(1).unwrap_or("{}");
    let val: Value = serde_json::from_str(json_str).unwrap_or_else(|_| json!({}));
    (code, val)
}

async fn spawn_tcp_echo() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    match s.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if s.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });
    addr
}

async fn spawn_udp_echo() -> SocketAddr {
    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = sock.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65535];
        loop {
            match sock.recv_from(&mut buf).await {
                Ok((n, peer)) => {
                    let _ = sock.send_to(&buf[..n], peer).await;
                }
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                Err(_) => break,
            }
        }
    });
    addr
}

fn ephemeral_sim_config(tcp_up: SocketAddr, udp_up: SocketAddr, hops_a: Vec<HopConfig>) -> SimNetConfig {
    let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut legs = BTreeMap::new();
    legs.insert(
        "leg_a".to_string(),
        LegConfig {
            tcp_listen: SocketAddr::new(lo, 0),
            tcp_upstream: tcp_up,
            udp_listen: SocketAddr::new(lo, 0),
            udp_upstream: udp_up,
            hops: hops_a,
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
    SimNetConfig {
        ctrl_listen: SocketAddr::new(lo, 0),
        legs,
    }
}

#[tokio::test]
async fn presets_and_http_control_api_validation() {
    let tcp_up = spawn_tcp_echo().await;
    let udp_up = spawn_udp_echo().await;
    let cfg = ephemeral_sim_config(tcp_up, udp_up, vec![HopConfig::default()]);
    let running = start_sim_net(cfg).await.unwrap();

    let (code, health) = http_call(running.ctrl_addr, "GET", "/health", None).await;
    assert_eq!(code, 200);
    assert_eq!(health["ok"], true);

    // Preset jp_hairpin
    let (code, _) = http_call(
        running.ctrl_addr,
        "POST",
        "/sim-net/preset",
        Some(&json!({"preset": "jp_hairpin"})),
    )
    .await;
    assert_eq!(code, 200);
    let (code, st) = http_call(running.ctrl_addr, "GET", "/status", None).await;
    assert_eq!(code, 200);
    assert_eq!(st["legs"]["leg_a"]["rtt_ms"], 35.0);
    assert_eq!(st["legs"]["leg_b"]["bandwidth_kbps"], 50000);

    // Preset tw_jp_us
    let (code, _) = http_call(
        running.ctrl_addr,
        "POST",
        "/sim-net/preset",
        Some(&json!({"preset": "tw_jp_us"})),
    )
    .await;
    assert_eq!(code, 200);
    let (_, st2) = http_call(running.ctrl_addr, "GET", "/sim-net/status", None).await;
    assert_eq!(st2["legs"]["leg_a"]["rtt_ms"], 45.0);
    assert_eq!(st2["legs"]["leg_b"]["rtt_ms"], 130.0);
    assert_eq!(st2["legs"]["leg_b"]["hops"].as_array().unwrap().len(), 2);

    // Bad inputs return 400
    let (bad1, _) = http_call(
        running.ctrl_addr,
        "POST",
        "/link",
        Some(&json!({"leg": "leg_a", "loss_pct": 150.0})),
    )
    .await;
    assert_eq!(bad1, 400);

    let (bad2, _) = http_call(
        running.ctrl_addr,
        "POST",
        "/sim-net/config",
        Some(&json!({"leg": "unknown_leg", "rtt_ms": 10.0})),
    )
    .await;
    assert_eq!(bad2, 400);

    let (bad3, _) = http_call(
        running.ctrl_addr,
        "POST",
        "/sim-net/preset",
        Some(&json!({"preset": "invalid_preset"})),
    )
    .await;
    assert_eq!(bad3, 400);

    let (bad4, _) = http_call(
        running.ctrl_addr,
        "POST",
        "/cut",
        Some(&json!({"duration_s": -1.0})),
    )
    .await;
    assert_eq!(bad4, 400);

    // Reset restores clean
    let (res_code, _) = http_call(running.ctrl_addr, "POST", "/reset", None).await;
    assert_eq!(res_code, 200);
    let (_, st3) = http_call(running.ctrl_addr, "GET", "/status", None).await;
    assert_eq!(st3["legs"]["leg_a"]["rtt_ms"], 0.0);

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn tcp_multi_hop_rtt_and_fifo_integrity() {
    let tcp_up = spawn_tcp_echo().await;
    let udp_up = spawn_udp_echo().await;
    let hops = vec![
        HopConfig {
            name: "hop-1".into(),
            rtt_ms: 30.0,
            jitter_ms: 4.0,
            bandwidth_kbps: 0,
            loss_pct: 0.0,
            udp_block: false,
            link_cut: false,
            max_queue_bytes: DEFAULT_MAX_QUEUE_BYTES,
            ..HopConfig::default()
        },
        HopConfig {
            name: "hop-2".into(),
            rtt_ms: 30.0,
            jitter_ms: 4.0,
            bandwidth_kbps: 0,
            loss_pct: 0.0,
            udp_block: false,
            link_cut: false,
            max_queue_bytes: DEFAULT_MAX_QUEUE_BYTES,
            ..HopConfig::default()
        },
    ];
    let cfg = ephemeral_sim_config(tcp_up, udp_up, hops);
    let running = start_sim_net(cfg).await.unwrap();
    let leg_a_tcp = running.leg_addrs["leg_a"].tcp_listen;

    let mut client = TcpStream::connect(leg_a_tcp).await.unwrap();
    let t0 = Instant::now();
    client.write_all(b"ping-rtt").await.unwrap();
    let mut rbuf = [0u8; 8];
    client.read_exact(&mut rbuf).await.unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(&rbuf, b"ping-rtt");
    assert!(elapsed_ms >= 45.0, "expected >=45ms RTT, got {elapsed_ms}ms");

    // Verify FIFO ordering across 32 sequential chunks
    for i in 0u32..32 {
        let payload = format!("chunk-{i:04}-payload!");
        client.write_all(payload.as_bytes()).await.unwrap();
        let mut back = vec![0u8; payload.len()];
        client.read_exact(&mut back).await.unwrap();
        assert_eq!(back, payload.as_bytes());
    }

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn tcp_bandwidth_cap_and_loss_stall_preserve_stream_bytes() {
    let tcp_up = spawn_tcp_echo().await;
    let udp_up = spawn_udp_echo().await;
    let hops = vec![HopConfig {
        name: "bw-loss".into(),
        rtt_ms: 20.0,
        jitter_ms: 0.0,
        bandwidth_kbps: 1000, // 1 Mbps => 64 KiB takes ~524 ms one way
        loss_pct: 5.0,
        udp_block: false,
        link_cut: false,
        max_queue_bytes: 32 * 1024,
        ..HopConfig::default()
    }];
    let cfg = ephemeral_sim_config(tcp_up, udp_up, hops);
    let running = start_sim_net(cfg).await.unwrap();
    let leg_a_tcp = running.leg_addrs["leg_a"].tcp_listen;

    let client = TcpStream::connect(leg_a_tcp).await.unwrap();
    let total_bytes = 64 * 1024usize;
    let sent: Vec<u8> = (0..total_bytes).map(|i| (i % 251) as u8).collect();
    let sent_clone = sent.clone();

    let (mut rd, mut wr) = client.into_split();
    let t0 = Instant::now();
    let writer = tokio::spawn(async move {
        wr.write_all(&sent_clone).await.unwrap();
    });
    let mut recvd = vec![0u8; total_bytes];
    rd.read_exact(&mut recvd).await.unwrap();
    writer.await.unwrap();
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // 0 corrupted or dropped bytes on TCP!
    assert_eq!(recvd, sent);
    assert!(
        elapsed_ms >= 350.0,
        "expected bandwidth-shaped echo >= 350ms, got {elapsed_ms}ms"
    );

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn udp_loss_and_udp_block_do_not_affect_tcp() {
    let tcp_up = spawn_tcp_echo().await;
    let udp_up = spawn_udp_echo().await;
    let hops = vec![HopConfig {
        name: "udp-loss".into(),
        rtt_ms: 2.0,
        jitter_ms: 0.0,
        bandwidth_kbps: 0,
        loss_pct: 40.0,
        udp_block: false,
        link_cut: false,
        max_queue_bytes: DEFAULT_MAX_QUEUE_BYTES,
        ..HopConfig::default()
    }];
    let cfg = ephemeral_sim_config(tcp_up, udp_up, hops);
    let running = start_sim_net(cfg).await.unwrap();
    let leg_a_udp = running.leg_addrs["leg_a"].udp_listen;
    let leg_a_tcp = running.leg_addrs["leg_a"].tcp_listen;

    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    sock.connect(leg_a_udp).await.unwrap();

    let mut received = 0usize;
    let mut buf = [0u8; 64];
    for i in 0u32..40 {
        let msg = format!("pkt-{i:02}");
        sock.send(msg.as_bytes()).await.unwrap();
        if let Ok(Ok(_)) =
            tokio::time::timeout(Duration::from_millis(60), sock.recv(&mut buf)).await
        {
            received += 1;
        }
    }
    assert!(received > 0 && received < 40, "expected partial UDP loss, got {received}/40");

    // Now block UDP via HTTP API
    let (code, _) = http_call(
        running.ctrl_addr,
        "POST",
        "/sim-net/config",
        Some(&json!({"leg": "leg_a", "udp_block": true})),
    )
    .await;
    assert_eq!(code, 200);

    let (probe_code, probe_json) = http_call(running.ctrl_addr, "GET", "/sim-net/udp-probe", None).await;
    assert_eq!(probe_code, 503);
    assert_eq!(probe_json["udp_blocked"], true);

    // 100% UDP dropped
    for i in 0u32..10 {
        let _ = sock.send(format!("blk-{i}").as_bytes()).await;
    }
    let udp_res = tokio::time::timeout(Duration::from_millis(120), sock.recv(&mut buf)).await;
    assert!(udp_res.is_err(), "expected 0 UDP replies when udp_block=true");

    // TCP on same leg unaffected!
    let mut tcp = TcpStream::connect(leg_a_tcp).await.unwrap();
    tcp.write_all(b"tcp-ok").await.unwrap();
    let mut tbuf = [0u8; 6];
    tcp.read_exact(&mut tbuf).await.unwrap();
    assert_eq!(&tbuf, b"tcp-ok");

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn link_cut_forcibly_drops_active_tcp_and_restore_recovers() {
    let tcp_up = spawn_tcp_echo().await;
    let udp_up = spawn_udp_echo().await;
    let cfg = ephemeral_sim_config(tcp_up, udp_up, vec![HopConfig::default()]);
    let running = start_sim_net(cfg).await.unwrap();
    let leg_a_tcp = running.leg_addrs["leg_a"].tcp_listen;

    let mut active_tcp = TcpStream::connect(leg_a_tcp).await.unwrap();
    active_tcp.write_all(b"hello").await.unwrap();
    let mut rbuf = [0u8; 5];
    active_tcp.read_exact(&mut rbuf).await.unwrap();
    assert_eq!(&rbuf, b"hello");

    // Timed link_cut = 0.4s -> active TCP socket must close immediately!
    let t_cut = Instant::now();
    let (code, _) = http_call(
        running.ctrl_addr,
        "POST",
        "/sim-net/cut",
        Some(&json!({"leg": "leg_a", "duration_s": 0.4})),
    )
    .await;
    assert_eq!(code, 200);

    let mut scratch = [0u8; 16];
    let eof_res = tokio::time::timeout(Duration::from_millis(300), active_tcp.read(&mut scratch))
        .await
        .expect("active TCP must close immediately on /cut");
    assert!(matches!(eof_res, Ok(0) | Err(_)));
    assert!(t_cut.elapsed() < Duration::from_millis(350));

    // Wait for auto-restore after 0.4s
    tokio::time::sleep(Duration::from_millis(550)).await;
    let (_, st_after) = http_call(running.ctrl_addr, "GET", "/status", None).await;
    assert_eq!(
        st_after["legs"]["leg_a"]["link_cut"], false,
        "expected link_cut=false after 400ms auto-restore, got: {st_after}"
    );
    let mut recovered_tcp = TcpStream::connect(leg_a_tcp).await.unwrap();
    recovered_tcp.write_all(b"after-cut").await.unwrap();
    let mut back = [0u8; 9];
    recovered_tcp.read_exact(&mut back).await.unwrap();
    assert_eq!(&back, b"after-cut");

    // Manual cut + restore
    let (c2, _) = http_call(
        running.ctrl_addr,
        "POST",
        "/cut",
        Some(&json!({"leg": "leg_a"})),
    )
    .await;
    assert_eq!(c2, 200);
    let mut dropped = [0u8; 8];
    let drop_res =
        tokio::time::timeout(Duration::from_millis(300), recovered_tcp.read(&mut dropped))
            .await
            .expect("manual /cut closes active TCP");
    assert!(matches!(drop_res, Ok(0) | Err(_)));

    let (r2, _) = http_call(
        running.ctrl_addr,
        "POST",
        "/restore",
        Some(&json!({"leg": "leg_a"})),
    )
    .await;
    assert_eq!(r2, 200);
    let mut post_restore = TcpStream::connect(leg_a_tcp).await.unwrap();
    post_restore.write_all(b"restored").await.unwrap();
    let mut rback = [0u8; 8];
    post_restore.read_exact(&mut rback).await.unwrap();
    assert_eq!(&rback, b"restored");

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

async fn spawn_tcp_verifying_sink(expected: Vec<u8>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let expected = expected.clone();
            tokio::spawn(async move {
                let mut recvd = Vec::with_capacity(expected.len());
                let mut buf = vec![0u8; 32 * 1024];
                loop {
                    match s.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => recvd.extend_from_slice(&buf[..n]),
                        Err(_) => return,
                    }
                }
                assert_eq!(recvd.len(), expected.len(), "sink byte count mismatch");
                assert_eq!(recvd, expected, "sink payload mismatch");
                let _ = s.write_all(b"DONE").await;
                let _ = s.shutdown().await;
            });
        }
    });
    addr
}

#[tokio::test]
async fn tcp_sustained_throughput_pipelined_under_rtt_and_accurate_bandwidth_cap() {
    let total_bytes = 1024 * 1024usize; // 1 MiB
    let payload: Vec<u8> = (0..total_bytes).map(|i| (i % 251) as u8).collect();
    let tcp_up = spawn_tcp_verifying_sink(payload.clone()).await;
    let udp_up = spawn_udp_echo().await;

    // 1) Nonzero RTT (80ms) + 8000 kbps: pipelining must sustain near 8000 kbps
    let hops_rtt = vec![HopConfig {
        name: "rtt-80-bw-8m".into(),
        rtt_ms: 80.0,
        jitter_ms: 0.0,
        bandwidth_kbps: 8000,
        loss_pct: 0.0,
        udp_block: false,
        link_cut: false,
        max_queue_bytes: DEFAULT_MAX_QUEUE_BYTES,
        ..HopConfig::default()
    }];
    let cfg = ephemeral_sim_config(tcp_up, udp_up, hops_rtt);
    let running = start_sim_net(cfg).await.unwrap();
    let leg_a_tcp = running.leg_addrs["leg_a"].tcp_listen;

    let stream = TcpStream::connect(leg_a_tcp).await.unwrap();
    let (mut rd, mut wr) = stream.into_split();
    let t0 = Instant::now();
    wr.write_all(&payload).await.unwrap();
    wr.shutdown().await.unwrap();
    let mut ack = [0u8; 4];
    rd.read_exact(&mut ack).await.unwrap();
    assert_eq!(&ack, b"DONE");
    let elapsed_s = t0.elapsed().as_secs_f64();
    let kbps = (total_bytes as f64 * 8.0) / elapsed_s / 1000.0;
    assert!(
        (5500.0..=9200.0).contains(&kbps),
        "expected pipelined ~8000 kbps under 80ms RTT, got {kbps:.1} kbps in {elapsed_s:.3}s"
    );

    // 2) Zero RTT + 2000 kbps + 0% loss: must sustain ~2000 kbps (not ~1383 kbps double-sleep)
    let (code, _) = http_call(
        running.ctrl_addr,
        "POST",
        "/sim-net/config",
        Some(&json!({
            "leg": "leg_a",
            "rtt_ms": 0.0,
            "jitter_ms": 0.0,
            "bandwidth_kbps": 2000,
            "loss_pct": 0.0
        })),
    )
    .await;
    assert_eq!(code, 200);

    let stream2 = TcpStream::connect(leg_a_tcp).await.unwrap();
    let (mut rd2, mut wr2) = stream2.into_split();
    let t1 = Instant::now();
    wr2.write_all(&payload).await.unwrap();
    wr2.shutdown().await.unwrap();
    let mut ack2 = [0u8; 4];
    rd2.read_exact(&mut ack2).await.unwrap();
    assert_eq!(&ack2, b"DONE");
    let elapsed_s2 = t1.elapsed().as_secs_f64();
    let kbps2 = (total_bytes as f64 * 8.0) / elapsed_s2 / 1000.0;
    assert!(
        (1750.0..=2200.0).contains(&kbps2),
        "expected ~2000 kbps (not double-slept ~1383 kbps), got {kbps2:.1} kbps in {elapsed_s2:.3}s"
    );

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn mid_stream_preset_and_reset_update_already_open_tcp_connections() {
    let tcp_up = spawn_tcp_echo().await;
    let udp_up = spawn_udp_echo().await;
    let cfg = ephemeral_sim_config(tcp_up, udp_up, vec![HopConfig::default()]);
    let running = start_sim_net(cfg).await.unwrap();
    let leg_b_tcp = running.leg_addrs["leg_b"].tcp_listen;

    // Open TCP connection on leg_b while preset is clean
    let mut conn = TcpStream::connect(leg_b_tcp).await.unwrap();
    let t0 = Instant::now();
    conn.write_all(b"ping-clean").await.unwrap();
    let mut buf = [0u8; 10];
    conn.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ping-clean");
    assert!(
        t0.elapsed() < Duration::from_millis(50),
        "clean RTT should be <50ms"
    );

    // Switch to cellular_weak (leg_b: 120ms RTT, 30ms jitter, 2000 kbps) WITHOUT closing conn
    let (c1, _) = http_call(
        running.ctrl_addr,
        "POST",
        "/sim-net/preset",
        Some(&json!({"preset": "cellular_weak"})),
    )
    .await;
    assert_eq!(c1, 200);

    let t1 = Instant::now();
    conn.write_all(b"ping-cell!").await.unwrap();
    conn.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ping-cell!");
    let cell_ms = t1.elapsed().as_secs_f64() * 1000.0;
    assert!(
        cell_ms >= 85.0,
        "already-open TCP socket must observe cellular_weak RTT (>=85ms), got {cell_ms:.1}ms"
    );

    // Switch to tw_jp_us (leg_b changes from 1-hop to 2-hop, 130ms RTT) WITHOUT closing conn
    let (c2, _) = http_call(
        running.ctrl_addr,
        "POST",
        "/sim-net/preset",
        Some(&json!({"preset": "tw_jp_us"})),
    )
    .await;
    assert_eq!(c2, 200);

    let t2 = Instant::now();
    conn.write_all(b"ping-2hop!").await.unwrap();
    conn.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ping-2hop!");
    let two_hop_ms = t2.elapsed().as_secs_f64() * 1000.0;
    assert!(
        two_hop_ms >= 95.0,
        "already-open TCP socket must switch to 2-hop tw_jp_us RTT (>=95ms), got {two_hop_ms:.1}ms"
    );

    // Reset back to clean (2-hop -> 1-hop) WITHOUT closing conn
    let (c3, _) = http_call(running.ctrl_addr, "POST", "/reset", None).await;
    assert_eq!(c3, 200);

    let t3 = Instant::now();
    conn.write_all(b"ping-rst!!").await.unwrap();
    conn.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ping-rst!!");
    let rst_ms = t3.elapsed().as_secs_f64() * 1000.0;
    assert!(
        rst_ms < 50.0,
        "already-open TCP socket must return to clean RTT (<50ms) after /reset, got {rst_ms:.1}ms"
    );

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn huge_f64_duration_and_zero_cut_return_400_without_panicking() {
    let tcp_up = spawn_tcp_echo().await;
    let udp_up = spawn_udp_echo().await;
    let cfg = ephemeral_sim_config(tcp_up, udp_up, vec![HopConfig::default()]);
    let running = start_sim_net(cfg).await.unwrap();

    for body in [
        json!({"duration_s": 1e100}),
        json!({"duration_s": 0.0}),
        json!({"duration_s": 86401.0}),
        json!({"duration_s": -0.5}),
    ] {
        let (code, resp) =
            http_call(running.ctrl_addr, "POST", "/sim-net/cut", Some(&body)).await;
        assert_eq!(code, 400, "expected 400 for {body}, got {code}: {resp}");
    }

    for body in [
        json!({"leg": "leg_a", "rtt_ms": 1e100}),
        json!({"leg": "leg_a", "jitter_ms": 1e100}),
        json!({"leg": "leg_a", "rtt_ms": 60001.0}),
        json!({"leg": "leg_a", "jitter_ms": 60001.0}),
    ] {
        let (code, resp) =
            http_call(running.ctrl_addr, "POST", "/sim-net/config", Some(&body)).await;
        assert_eq!(code, 400, "expected 400 for {body}, got {code}: {resp}");
    }

    let (probe_code, probe_resp) =
        http_call(running.ctrl_addr, "GET", "/sim-net/udp-probe", None).await;
    assert_eq!(probe_code, 200);
    assert_eq!(probe_resp["ok"], true);

    let (st_code, st_resp) = http_call(running.ctrl_addr, "GET", "/status", None).await;
    assert_eq!(st_code, 200);
    assert_eq!(st_resp["legs"]["leg_a"]["link_cut"], false);
    assert_eq!(st_resp["legs"]["leg_a"]["rtt_ms"], 0.0);

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn bulk_tcp_flow_does_not_hol_block_concurrent_sparse_flow_on_same_leg() {
    let tcp_up = spawn_tcp_echo().await;
    let udp_up = spawn_udp_echo().await;
    let hops = vec![HopConfig {
        name: "fq-2mbps".into(),
        rtt_ms: 0.0,
        jitter_ms: 0.0,
        bandwidth_kbps: 2000,
        loss_pct: 0.0,
        udp_block: false,
        link_cut: false,
        max_queue_bytes: DEFAULT_MAX_QUEUE_BYTES,
        ..HopConfig::default()
    }];
    let cfg = ephemeral_sim_config(tcp_up, udp_up, hops);
    let running = start_sim_net(cfg).await.unwrap();
    let leg_a_tcp = running.leg_addrs["leg_a"].tcp_listen;

    let bulk = TcpStream::connect(leg_a_tcp).await.unwrap();
    let mut sparse = TcpStream::connect(leg_a_tcp).await.unwrap();

    let bulk_bytes = 384 * 1024usize;
    let bulk_payload: Vec<u8> = (0..bulk_bytes).map(|i| (i % 251) as u8).collect();
    let bulk_expected = bulk_payload.clone();
    let (mut bulk_rd, mut bulk_wr) = bulk.into_split();

    let t_bulk = Instant::now();
    let bulk_writer = tokio::spawn(async move {
        for chunk in bulk_payload.chunks(32 * 1024) {
            bulk_wr.write_all(chunk).await.unwrap();
        }
        bulk_wr.shutdown().await.unwrap();
    });
    let bulk_reader = tokio::spawn(async move {
        let mut got = vec![0u8; bulk_bytes];
        bulk_rd.read_exact(&mut got).await.unwrap();
        assert_eq!(got, bulk_expected);
    });

    // Give bulk flow a head start to saturate its queue on leg_a.
    tokio::time::sleep(Duration::from_millis(50)).await;
    for i in 0..5u8 {
        let mut msg = [0u8; 64];
        msg[..4].copy_from_slice(b"ping");
        msg[4] = i;
        let t_ping = Instant::now();
        sparse.write_all(&msg).await.unwrap();
        let mut back = [0u8; 64];
        sparse.read_exact(&mut back).await.unwrap();
        assert_eq!(back, msg);
        let rtt = t_ping.elapsed();
        assert!(
            rtt < Duration::from_millis(120),
            "sparse TCP flow was HOL-blocked by concurrent bulk flow: {rtt:?}"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    bulk_writer.await.unwrap();
    bulk_reader.await.unwrap();
    let bulk_elapsed = t_bulk.elapsed();
    assert!(
        bulk_elapsed >= Duration::from_millis(1100),
        "bulk flow must remain capped at 2000 kbps (elapsed {bulk_elapsed:?})"
    );

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn dual_jp_proxy_and_softbank_presets_http_status_and_validation() {
    let tcp_up = spawn_tcp_echo().await;
    let udp_up = spawn_udp_echo().await;
    let cfg = ephemeral_sim_config(tcp_up, udp_up, vec![HopConfig::default()]);
    let running = start_sim_net(cfg).await.unwrap();

    // Verify dual_jp_proxy preset via HTTP
    let (code, resp) = http_call(
        running.ctrl_addr,
        "POST",
        "/sim-net/preset",
        Some(&json!({"preset": "dual_jp_proxy"})),
    )
    .await;
    assert_eq!(code, 200);
    assert_eq!(resp["legs"]["leg_a"]["rtt_ms"], 160.0);
    assert_eq!(resp["legs"]["leg_a"]["spike_rtt_ms"], 515);
    assert_eq!(resp["legs"]["leg_a"]["spike_duration_ms"], 450);
    assert_eq!(resp["legs"]["leg_a"]["tcp_fakeip_syn_ack_ms"], 11);
    assert_eq!(resp["legs"]["leg_a"]["tcp_cold_handshake_stall_ms"], 2400);
    assert_eq!(resp["legs"]["leg_b"]["rtt_ms"], 35.0);

    // Verify softbank_spike_heavy preset via HTTP
    let (code2, _) = http_call(
        running.ctrl_addr,
        "POST",
        "/sim-net/preset",
        Some(&json!({"preset": "softbank_spike_heavy"})),
    )
    .await;
    assert_eq!(code2, 200);
    let (st_code, st) = http_call(running.ctrl_addr, "GET", "/sim-net/status", None).await;
    assert_eq!(st_code, 200);
    assert_eq!(st["legs"]["leg_a"]["spike_rtt_ms"], 530);
    assert_eq!(st["legs"]["leg_a"]["reorder_pct"], 4.0);
    assert!(st["stats"]["udp_reordered_packets"].is_u64());
    assert!(st["stats"]["spike_events"].is_u64());
    assert!(st["stats"]["cold_handshake_stalls_injected"].is_u64());

    // Update new fields via /sim-net/config
    let (u_code, u_resp) = http_call(
        running.ctrl_addr,
        "POST",
        "/sim-net/config",
        Some(&json!({
            "leg": "leg_a",
            "spike_prob_pct": 12.5,
            "spike_rtt_ms": 500,
            "spike_duration_ms": 300,
            "reorder_pct": 2.5,
            "tcp_fakeip_syn_ack_ms": 9,
            "tcp_cold_handshake_stall_ms": 1900
        })),
    )
    .await;
    assert_eq!(u_code, 200);
    assert_eq!(u_resp["config"]["spike_prob_pct"], 12.5);
    assert_eq!(u_resp["config"]["tcp_cold_handshake_stall_ms"], 1900);

    // Reject out-of-range fields with 400
    for bad in [
        json!({"leg": "leg_a", "spike_prob_pct": 105.0}),
        json!({"leg": "leg_a", "reorder_pct": -0.5}),
        json!({"leg": "leg_a", "spike_rtt_ms": 70000}),
        json!({"leg": "leg_a", "tcp_cold_handshake_stall_ms": 70000}),
    ] {
        let (bad_code, _) =
            http_call(running.ctrl_addr, "POST", "/sim-net/config", Some(&bad)).await;
        assert_eq!(bad_code, 400, "expected 400 for {bad}");
    }

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn tcp_fakeip_syn_ack_and_cold_stall_applied_once_per_connection() {
    let tcp_up = spawn_tcp_echo().await;
    let udp_up = spawn_udp_echo().await;
    let hops = vec![HopConfig {
        name: "fakeip-cold".into(),
        rtt_ms: 10.0,
        jitter_ms: 0.0,
        tcp_fakeip_syn_ack_ms: 12,
        tcp_cold_handshake_stall_ms: 260,
        ..HopConfig::default()
    }];
    let cfg = ephemeral_sim_config(tcp_up, udp_up, hops);
    let running = start_sim_net(cfg).await.unwrap();
    let leg_a_tcp = running.leg_addrs["leg_a"].tcp_listen;

    // 1. Local TCP connect() succeeds fast (FakeIP SYN-ACK illusion),
    //    while first handshake echo incurs fakeip + cold_stall + rtt (~282ms).
    let t_conn = Instant::now();
    let mut stream = TcpStream::connect(leg_a_tcp).await.unwrap();
    let connect_ms = t_conn.elapsed().as_secs_f64() * 1000.0;
    assert!(
        connect_ms < 80.0,
        "local FakeIP TCP connect must succeed fast, took {connect_ms:.1}ms"
    );

    let t_first = Instant::now();
    stream.write_all(b"RPR1-hello").await.unwrap();
    let mut rbuf = [0u8; 10];
    stream.read_exact(&mut rbuf).await.unwrap();
    assert_eq!(&rbuf, b"RPR1-hello");
    let first_ms = t_first.elapsed().as_secs_f64() * 1000.0;
    assert!(
        first_ms >= 240.0,
        "first TCP handshake exchange must incur cold stall, got {first_ms:.1}ms"
    );

    // 2. Subsequent chunks on the SAME established TCP connection must NOT incur cold_stall_ms!
    for i in 0..3u8 {
        let t_next = Instant::now();
        let msg = [b'A' + i; 16];
        stream.write_all(&msg).await.unwrap();
        let mut back = [0u8; 16];
        stream.read_exact(&mut back).await.unwrap();
        assert_eq!(back, msg);
        let next_ms = t_next.elapsed().as_secs_f64() * 1000.0;
        assert!(
            next_ms < 80.0,
            "subsequent frame on established TCP must not incur cold stall, got {next_ms:.1}ms"
        );
    }

    let (_, st) = http_call(running.ctrl_addr, "GET", "/sim-net/status", None).await;
    assert_eq!(st["stats"]["cold_handshake_stalls_injected"], 1);

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn udp_reordering_and_spike_burst_telemetry() {
    let tcp_up = spawn_tcp_echo().await;
    let udp_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp_up = udp_sock.local_addr().unwrap();
    let (seq_tx, mut seq_rx) = tokio::sync::mpsc::unbounded_channel::<u32>();
    tokio::spawn(async move {
        let mut buf = [0u8; 64];
        loop {
            match udp_sock.recv_from(&mut buf).await {
                Ok((4, _)) => {
                    let seq = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
                    let _ = seq_tx.send(seq);
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                Err(_) => break,
            }
        }
    });

    let hops = vec![HopConfig {
        name: "softbank-reorder-spike".into(),
        rtt_ms: 20.0,
        jitter_ms: 0.0,
        bandwidth_kbps: 0,
        loss_pct: 0.0,
        spike_prob_pct: 100.0,
        spike_rtt_ms: 180,
        spike_duration_ms: 250,
        reorder_pct: 100.0,
        ..HopConfig::default()
    }];
    let cfg = ephemeral_sim_config(tcp_up, udp_up, hops);
    let running = start_sim_net(cfg).await.unwrap();
    running.state.reseed(2026);
    let leg_a_udp = running.leg_addrs["leg_a"].udp_listen;

    let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    sock.connect(leg_a_udp).await.unwrap();

    // Send 8 sequentially numbered datagrams closely spaced
    let t0 = Instant::now();
    for seq in 0u32..8 {
        sock.send(&seq.to_be_bytes()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }

    let mut received = Vec::new();
    for _ in 0..8 {
        let seq = tokio::time::timeout(Duration::from_millis(800), seq_rx.recv())
            .await
            .expect("udp collector timeout")
            .unwrap();
        received.push(seq);
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // Must observe one-way spike delay (>= 70ms for 180ms RTT) and genuine out-of-order arrivals
    assert!(
        elapsed_ms >= 70.0,
        "expected one-way spike delay >= 70ms, got {elapsed_ms:.1}ms"
    );
    let mut sorted = received.clone();
    sorted.sort();
    assert_eq!(sorted, (0u32..8).collect::<Vec<_>>());
    assert_ne!(
        received, sorted,
        "expected out-of-order UDP delivery under reorder_pct=100, got {received:?}"
    );

    let (_, st) = http_call(running.ctrl_addr, "GET", "/sim-net/status", None).await;
    assert!(st["stats"]["udp_reordered_packets"].as_u64().unwrap() >= 3);
    assert!(st["stats"]["spike_events"].as_u64().unwrap() >= 1);

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}

#[tokio::test]
async fn link_cut_aborts_tcp_during_cold_handshake_stall() {
    let tcp_up = spawn_tcp_echo().await;
    let udp_up = spawn_udp_echo().await;
    let hops = vec![HopConfig {
        name: "long-cold-stall".into(),
        tcp_fakeip_syn_ack_ms: 10,
        tcp_cold_handshake_stall_ms: 3000,
        ..HopConfig::default()
    }];
    let cfg = ephemeral_sim_config(tcp_up, udp_up, hops);
    let running = start_sim_net(cfg).await.unwrap();
    let leg_a_tcp = running.leg_addrs["leg_a"].tcp_listen;

    let mut stream = TcpStream::connect(leg_a_tcp).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let t_cut = Instant::now();
    let (code, _) = http_call(
        running.ctrl_addr,
        "POST",
        "/sim-net/cut",
        Some(&json!({"leg": "leg_a"})),
    )
    .await;
    assert_eq!(code, 200);

    let mut buf = [0u8; 8];
    let res = tokio::time::timeout(Duration::from_millis(300), stream.read(&mut buf))
        .await
        .expect("cut must abort cold-stalled TCP immediately");
    assert!(matches!(res, Ok(0) | Err(_)));
    assert!(t_cut.elapsed() < Duration::from_millis(300));

    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
}
