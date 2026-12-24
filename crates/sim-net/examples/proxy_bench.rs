//! Real end-to-end dual-proxy Raw TCP (`RPT1`) relay benchmark exercising the actual workspace
//! stack: `relay_server::tcp_relay::handle_raw_tcp_connection` + `sim_net::start_sim_net` +
//! `core_transport::DefaultTransportConnector` + E2EE `core_client::HostSessionManager` /
//! `core_client::ClientSession` + `host_windows::flow::HostFlowBridge`.
//!
//! Run:
//!   cargo run --release -p sim-net --example proxy_bench -- --duration-secs 20

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use core_client::{
    ClientCredential, ClientSession, HostSessionManager, InMemoryTrustStoreRepo, RelayHostAcceptor,
    SessionConfig, SessionEvent, SessionState, TrustStoreRepository,
};
use core_proto::{
    FlowConfig, IdentityKeypair, MediaAck, RelayEndpointConfig, TrustedDevice, VideoCodec,
    VideoConfig, VideoFrame,
};
use core_transport::{DefaultTransportConnector, NetworkRouteCache, TransportMode};
use host_windows::flow::HostFlowBridge;
use relay_server::hub::RelayHub;
use relay_server::tcp_relay::handle_raw_tcp_connection;
use sim_net::config::{HopConfig, LegConfig, SimNetConfig};
use sim_net::start_sim_net;
use tokio::net::TcpListener;

struct ScenarioSpec {
    name: &'static str,
    duration_secs: u64,
    host_hop: HopConfig,
    client_hop: HopConfig,
    assert_no_backoff_below_kbps: Option<u32>,
    assert_reaches_fps: Option<u8>,
}

fn percentile(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

async fn run_scenario(spec: ScenarioSpec) -> Result<()> {
    let token = "simnet-real-stack-bench-token-0123456789".to_string();
    let hub = RelayHub::new(token.clone());
    let relay_listener = TcpListener::bind("127.0.0.1:0").await?;
    let relay_addr = relay_listener.local_addr()?;

    let relay_hub = Arc::clone(&hub);
    let relay_task = tokio::spawn(async move {
        while let Ok((stream, _peer)) = relay_listener.accept().await {
            let h = Arc::clone(&relay_hub);
            tokio::spawn(async move {
                let _ = handle_raw_tcp_connection(stream, h).await;
            });
        }
    });

    let zero_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let mut legs = BTreeMap::new();
    legs.insert(
        "host".to_string(),
        LegConfig {
            tcp_listen: zero_addr,
            tcp_upstream: relay_addr,
            udp_listen: zero_addr,
            udp_upstream: relay_addr,
            hops: vec![spec.host_hop.clone()],
        },
    );
    legs.insert(
        "client".to_string(),
        LegConfig {
            tcp_listen: zero_addr,
            tcp_upstream: relay_addr,
            udp_listen: zero_addr,
            udp_upstream: relay_addr,
            hops: vec![spec.client_hop.clone()],
        },
    );
    let sim = start_sim_net(SimNetConfig {
        ctrl_listen: zero_addr,
        legs,
    })
    .await?;

    let host_proxy = sim.leg_addrs["host"].tcp_listen;
    let client_proxy = sim.leg_addrs["client"].tcp_listen;

    let host_ep = RelayEndpointConfig {
        wss_url: format!("ws://{host_proxy}/ws"),
        quic_addr: None,
        relay_token: token.clone(),
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };
    let client_ep = RelayEndpointConfig {
        wss_url: format!("ws://{client_proxy}/ws"),
        quic_addr: None,
        relay_token: token,
        tls_sha256: None,
        allow_insecure_local: true,
        noise_pub: None,
    };

    let host_id = IdentityKeypair::generate();
    let client_id = IdentityKeypair::generate();
    let room_id = format!("bench-{}", host_id.device_id());
    let trust_secret = [0x42u8; 32];

    let trust_repo: Arc<dyn TrustStoreRepository> = Arc::new(InMemoryTrustStoreRepo::new());
    let mut store = trust_repo.load_trust_store()?;
    store.upsert(TrustedDevice {
        device_id: client_id.device_id(),
        device_name: "BenchClient".into(),
        client_id_pub: client_id.public_bytes(),
        trust_secret,
        paired_at: 1,
        revoked: false,
    });
    trust_repo.save_trust_store(&store)?;

    let host_conn = Arc::new(DefaultTransportConnector::new(Arc::new(
        NetworkRouteCache::default(),
    )));
    let client_conn = Arc::new(DefaultTransportConnector::new(Arc::new(
        NetworkRouteCache::default(),
    )));
    let acceptor = Arc::new(RelayHostAcceptor::new(
        room_id.clone(),
        host_ep,
        host_conn,
        TransportMode::TcpRelay,
    ));
    let sess_cfg = SessionConfig {
        transport_mode: TransportMode::TcpRelay,
        enable_lan_probe: false,
        ..SessionConfig::default()
    };

    let (host_handle, mut host_events, host_task) = HostSessionManager::start(
        room_id.clone(),
        host_id.clone(),
        trust_repo,
        acceptor,
        sess_cfg.clone(),
    )?;

    // Let host finish standby registration before timing client connect.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let connect_started = Instant::now();
    let cred = ClientCredential {
        room_id,
        host_id_pub: host_id.public_bytes(),
        trust_secret,
        relay_config: client_ep,
        paired_at_sec: 1,
    };
    let (client_handle, mut client_events, client_task) =
        ClientSession::connect(cred, client_id, client_conn, sess_cfg)?;

    let mut host_ready = false;
    let mut client_ready = false;
    let ready_deadline = Instant::now() + Duration::from_secs(15);
    while !(host_ready && client_ready) {
        if Instant::now() >= ready_deadline {
            bail!("[{}] timed out waiting for E2EE TcpRelay session ready", spec.name);
        }
        tokio::select! {
            Some(ev) = host_events.recv() => {
                if matches!(ev, SessionEvent::PeerAuthenticated { .. }) {
                    host_ready = true;
                }
            }
            Some(ev) = client_events.recv() => {
                if matches!(ev, SessionEvent::StateChanged(SessionState::Connected { .. })) {
                    client_ready = true;
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    }
    let connect_ms = connect_started.elapsed().as_millis() as u64;

    let clock_epoch = Instant::now();
    let flow = Arc::new(Mutex::new(HostFlowBridge::new(FlowConfig::default())?));
    {
        let mut f = flow.lock().unwrap();
        f.reset_for_new_session();
        f.apply_transport_profile(false);
    }

    let rtt_samples = Arc::new(Mutex::new(Vec::<u64>::new()));
    let excess_samples = Arc::new(Mutex::new(Vec::<u64>::new()));
    let min_kbps = Arc::new(Mutex::new(u32::MAX));
    let max_fps_seen = Arc::new(Mutex::new(0u8));
    let extra_recovery_idrs = Arc::new(Mutex::new(0u64));
    let rx_frames = Arc::new(Mutex::new(0u64));
    let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));

    // Client receiver mirroring Phase-1 MediaPipeline 25 Hz coalesced receipt ACK (no depth==0 bypass).
    let client_stop = Arc::clone(&stop_flag);
    let client_rx_frames = Arc::clone(&rx_frames);
    let client_sender = client_handle.clone();
    let client_rx_task = tokio::spawn(async move {
        let mut last_ack_at: Option<Instant> = None;
        while !client_stop.load(std::sync::atomic::Ordering::Acquire) {
            match tokio::time::timeout(Duration::from_millis(100), client_events.recv()).await {
                Ok(Some(SessionEvent::VideoFrame { seq_id, frame, .. })) => {
                    *client_rx_frames.lock().unwrap() += 1;
                    let due = frame.is_idr
                        || last_ack_at.is_none_or(|t| t.elapsed() >= Duration::from_millis(40));
                    if due {
                        last_ack_at = Some(Instant::now());
                        let _ = client_sender
                            .send_media_ack(MediaAck {
                                last_decoded_seq: seq_id,
                                decode_ms: 3,
                                recv_queue_depth: 0,
                            })
                            .await;
                    }
                }
                Ok(None) => break,
                _ => {}
            }
        }
    });

    // Host event listener driving real HostFlowBridge on MediaAck and StatsUpdated.
    let host_stop = Arc::clone(&stop_flag);
    let host_flow_ev = Arc::clone(&flow);
    let host_rtts = Arc::clone(&rtt_samples);
    let host_excess = Arc::clone(&excess_samples);
    let host_min_kbps = Arc::clone(&min_kbps);
    let host_max_fps = Arc::clone(&max_fps_seen);
    let host_extra_idrs = Arc::clone(&extra_recovery_idrs);
    let host_ev_task = tokio::spawn(async move {
        let mut saw_initial_idr = false;
        while !host_stop.load(std::sync::atomic::Ordering::Acquire) {
            match tokio::time::timeout(Duration::from_millis(100), host_events.recv()).await {
                Ok(Some(SessionEvent::MediaAck(ack))) => {
                    let now_ms = clock_epoch.elapsed().as_millis() as u64;
                    let mut f = host_flow_ev.lock().unwrap();
                    let d = f.on_media_ack_at(ack, now_ms);
                    if f.raw_rtt_ms() > 0 {
                        host_rtts.lock().unwrap().push(f.raw_rtt_ms());
                        host_excess.lock().unwrap().push(f.excess_rtt_ms());
                    }
                    let mut mk = host_min_kbps.lock().unwrap();
                    *mk = (*mk).min(d.target_bitrate_kbps);
                    let mut mf = host_max_fps.lock().unwrap();
                    *mf = (*mf).max(f.target_fps());
                }
                Ok(Some(SessionEvent::StatsUpdated(st))) => {
                    let now_ms = clock_epoch.elapsed().as_millis() as u64;
                    let _ = host_flow_ev
                        .lock()
                        .unwrap()
                        .on_control_rtt_sample(st.last_rtt_ms, now_ms);
                }
                Ok(Some(SessionEvent::IdrRequested { .. })) => {
                    if saw_initial_idr {
                        *host_extra_idrs.lock().unwrap() += 1;
                    } else {
                        saw_initial_idr = true;
                    }
                }
                Ok(None) => break,
                _ => {}
            }
        }
    });

    let vcfg = VideoConfig {
        codec: VideoCodec::H264,
        width: 1600,
        height: 1000,
        fps: 30,
        extradata: vec![0, 0, 0, 1, 0x67, 0x4D, 0x00, 0x28, 0, 0, 0, 1, 0x68, 0xEE],
        is_dual_atlas: false,
    };
    let host_sess = host_handle.session().clone();
    host_sess.send_video_config(vcfg.clone()).await?;

    let stream_end = Instant::now() + Duration::from_secs(spec.duration_secs);
    let mut tx_frames = 0u64;
    let mut last_periodic = Instant::now();
    while Instant::now() < stream_end {
        if last_periodic.elapsed() >= Duration::from_millis(250) {
            last_periodic = Instant::now();
            let now_ms = clock_epoch.elapsed().as_millis() as u64;
            let _ = flow.lock().unwrap().on_periodic_tick(now_ms);
        }
        let (target_kbps, paced_fps, interval) = {
            let f = flow.lock().unwrap();
            let p = f.pre_encode_pacing(30, false);
            (
                f.target_bitrate_kbps(),
                f.target_fps().max(5),
                Duration::from_micros(p.min_interval_us),
            )
        };
        let is_idr = tx_frames == 0;
        let payload_len = if is_idr {
            28 * 1024
        } else {
            ((target_kbps as usize) * 1_000 / 8 / (paced_fps as usize)).clamp(1_024, 64 * 1024)
        };
        let mut data = vec![0xAAu8; payload_len];
        data[..5].copy_from_slice(if is_idr {
            &[0, 0, 0, 1, 0x65]
        } else {
            &[0, 0, 0, 1, 0x41]
        });
        let tick = Instant::now();
        // Periodically interleave VideoConfig to exercise non-video seq gaps on MediaSendCipher.
        if tx_frames > 0 && tx_frames.is_multiple_of(30) {
            let _ = host_sess.send_video_config(vcfg.clone()).await;
        }
        let metrics = host_sess
            .send_video_frame(VideoFrame { is_idr, data })
            .await?;
        let wire_seq = host_sess.stats().last_sent_video_seq;
        let now_ms = clock_epoch.elapsed().as_millis() as u64;
        let d_forced = {
            let mut f = flow.lock().unwrap();
            f.record_sent_video_frame_at(wire_seq, metrics.send_stall_ms, now_ms, true);
            let _ = f.take_pending_force_idr();
            f.state_label()
        };
        let _ = d_forced;
        tx_frames += 1;
        let elapsed = tick.elapsed();
        if elapsed < interval {
            tokio::time::sleep(interval - elapsed).await;
        }
    }

    tokio::time::sleep(Duration::from_millis(450)).await;
    stop_flag.store(true, std::sync::atomic::Ordering::Release);
    let _ = client_rx_task.await;
    let _ = host_ev_task.await;

    let mut rtts = rtt_samples.lock().unwrap().clone();
    rtts.sort_unstable();
    let mut excess = excess_samples.lock().unwrap().clone();
    excess.sort_unstable();
    let (final_kbps, final_fps, baseline_ms, final_in_flight, final_state) = {
        let f = flow.lock().unwrap();
        (
            f.target_bitrate_kbps(),
            f.target_fps(),
            f.baseline_rtt_ms(),
            f.in_flight_frames(),
            f.state_label(),
        )
    };
    let observed_min_kbps = *min_kbps.lock().unwrap();
    let observed_max_fps = *max_fps_seen.lock().unwrap();
    let observed_extra_idrs = *extra_recovery_idrs.lock().unwrap();
    let observed_rx = *rx_frames.lock().unwrap();

    println!(
        "[{}] connect={}ms tx={} rx={} state={} bitrate(min={} final={} kbps) fps(max={} final={}) rtt(base={} p50={} p95={} ms) excess(p50={} p95={} ms) in_flight={} extra_recovery_idrs={}",
        spec.name,
        connect_ms,
        tx_frames,
        observed_rx,
        final_state.as_str(),
        observed_min_kbps,
        final_kbps,
        observed_max_fps,
        final_fps,
        baseline_ms,
        percentile(&rtts, 0.50),
        percentile(&rtts, 0.95),
        percentile(&excess, 0.50),
        percentile(&excess, 0.95),
        final_in_flight,
        observed_extra_idrs,
    );

    let _ = client_handle.disconnect().await;
    host_handle.shutdown().await;
    let _ = client_task.await;
    let _ = host_task.await;
    let _ = sim.shutdown_tx.send(true);
    let _ = sim.join_handle.await;
    relay_task.abort();

    if observed_extra_idrs > 0 {
        bail!("[{}] unexpected extra recovery IDRs: {observed_extra_idrs}", spec.name);
    }
    if let Some(floor_kbps) = spec.assert_no_backoff_below_kbps {
        if observed_min_kbps < floor_kbps {
            bail!(
                "[{}] bitrate dropped to {observed_min_kbps} kbps (expected >= {floor_kbps} kbps)",
                spec.name
            );
        }
    }
    if let Some(want_fps) = spec.assert_reaches_fps {
        if observed_max_fps < want_fps {
            bail!(
                "[{}] FPS only reached {observed_max_fps} (expected >= {want_fps})",
                spec.name
            );
        }
    }
    if observed_rx * 10 < tx_frames * 8 {
        bail!("[{}] too few delivered frames: rx={observed_rx} tx={tx_frames}", spec.name);
    }
    Ok(())
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    let mut duration_secs = 15u64;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--duration-secs" {
            if let Some(val) = args.next() {
                duration_secs = val.parse().unwrap_or(15).max(6);
            }
        }
    }

    run_scenario(ScenarioSpec {
        name: "jp-dual-proxy-300ms-steady-clean",
        duration_secs,
        host_hop: HopConfig {
            name: "pc-to-jp-vps".into(),
            rtt_ms: 160.0,
            jitter_ms: 8.0,
            bandwidth_kbps: 10_000,
            tcp_cold_handshake_stall_ms: 1_200,
            ..HopConfig::default()
        },
        client_hop: HopConfig {
            name: "phone-to-jp-vps".into(),
            rtt_ms: 140.0,
            jitter_ms: 8.0,
            bandwidth_kbps: 10_000,
            ..HopConfig::default()
        },
        assert_no_backoff_below_kbps: Some(1_500),
        assert_reaches_fps: Some(30),
    })
    .await?;

    run_scenario(ScenarioSpec {
        name: "jp-dual-proxy-300ms-spikes-485ms",
        duration_secs,
        host_hop: HopConfig {
            name: "pc-to-jp-vps-spiky".into(),
            rtt_ms: 150.0,
            jitter_ms: 8.0,
            bandwidth_kbps: 10_000,
            spike_prob_pct: 12.0,
            spike_rtt_ms: 485,
            spike_duration_ms: 120,
            ..HopConfig::default()
        },
        client_hop: HopConfig {
            name: "phone-to-jp-vps".into(),
            rtt_ms: 140.0,
            jitter_ms: 8.0,
            bandwidth_kbps: 10_000,
            ..HopConfig::default()
        },
        assert_no_backoff_below_kbps: Some(1_200),
        assert_reaches_fps: Some(15),
    })
    .await?;

    run_scenario(ScenarioSpec {
        name: "jp-dual-proxy-300ms-tight-1800kbps",
        duration_secs,
        host_hop: HopConfig {
            name: "pc-to-jp-vps-tight".into(),
            rtt_ms: 160.0,
            jitter_ms: 10.0,
            bandwidth_kbps: 1_800,
            ..HopConfig::default()
        },
        client_hop: HopConfig {
            name: "phone-to-jp-vps-tight".into(),
            rtt_ms: 140.0,
            jitter_ms: 10.0,
            bandwidth_kbps: 1_800,
            ..HopConfig::default()
        },
        assert_no_backoff_below_kbps: None,
        assert_reaches_fps: None,
    })
    .await?;

    println!("ALL REAL E2E PROXY BENCH SCENARIOS PASSED.");
    Ok(())
}
