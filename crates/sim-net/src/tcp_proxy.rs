use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::impairment::{Direction, HopRuntime, LegRuntime, TcpSchedule};
use crate::telemetry::Telemetry;

const TCP_READ_BUF: usize = 16 * 1024;
const HOP_CHAN_CAP: usize = 512;
static NEXT_TCP_FLOW_ID: AtomicU64 = AtomicU64::new(1);

struct FlowCleanupGuard {
    leg: Arc<LegRuntime>,
    flow_id: u64,
}

impl Drop for FlowCleanupGuard {
    fn drop(&mut self) {
        self.leg.release_tcp_flow(self.flow_id);
    }
}

struct ScheduledChunk {
    data: Bytes,
    deliver_at: Instant,
}

async fn wait_for_cut(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&c| c).await;
}

pub async fn run_tcp_proxy(
    listener: TcpListener,
    upstream_addr: SocketAddr,
    leg: Arc<LegRuntime>,
    telemetry: Arc<Telemetry>,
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
                let (client_stream, peer) = match accepted {
                    Ok(v) => v,
                    Err(err) => {
                        warn!(leg = %leg.name, error = %err, "tcp accept error");
                        continue;
                    }
                };
                if leg.is_cut() {
                    telemetry.link_cut_drops.fetch_add(1, Ordering::Relaxed);
                    drop(client_stream);
                    continue;
                }
                let _ = client_stream.set_nodelay(true);
                let leg = Arc::clone(&leg);
                let telemetry = Arc::clone(&telemetry);
                tokio::spawn(async move {
                    if let Err(err) = handle_tcp_conn(client_stream, upstream_addr, leg, telemetry).await {
                        debug!(peer = %peer, error = %err, "tcp proxy connection ended");
                    }
                });
            }
        }
    }
    Ok(())
}

async fn handle_tcp_conn(
    mut client_stream: TcpStream,
    upstream_addr: SocketAddr,
    leg: Arc<LegRuntime>,
    telemetry: Arc<Telemetry>,
) -> Result<()> {
    let mut cut_rx = leg.subscribe_cut();
    if *cut_rx.borrow() {
        let _ = client_stream.shutdown().await;
        return Ok(());
    }

    let hops_init = leg.hops_snapshot();
    let fakeip_syn_ack_ms: u64 = hops_init
        .iter()
        .map(|h| h.config().tcp_fakeip_syn_ack_ms)
        .sum();
    let cold_stall_ms: u64 = hops_init
        .iter()
        .map(|h| h.config().tcp_cold_handshake_stall_ms)
        .sum();

    if fakeip_syn_ack_ms > 0 {
        tokio::select! {
            biased;
            _ = wait_for_cut(&mut cut_rx) => {
                let _ = client_stream.shutdown().await;
                return Ok(());
            }
            _ = tokio::time::sleep(Duration::from_millis(fakeip_syn_ack_ms)) => {}
        }
    }

    let upstream_stream = tokio::select! {
        biased;
        _ = wait_for_cut(&mut cut_rx) => {
            let _ = client_stream.shutdown().await;
            return Ok(());
        }
        res = TcpStream::connect(upstream_addr) => res?,
    };
    let _ = upstream_stream.set_nodelay(true);

    if cold_stall_ms > 0 {
        telemetry
            .cold_handshake_stalls_injected
            .fetch_add(1, Ordering::Relaxed);
        tokio::select! {
            biased;
            _ = wait_for_cut(&mut cut_rx) => {
                let _ = client_stream.shutdown().await;
                return Ok(());
            }
            _ = tokio::time::sleep(Duration::from_millis(cold_stall_ms)) => {}
        }
    }

    struct ActiveConnGuard(Arc<Telemetry>);
    impl Drop for ActiveConnGuard {
        fn drop(&mut self) {
            self.0.active_tcp_conns.fetch_sub(1, Ordering::Relaxed);
        }
    }
    telemetry.active_tcp_conns.fetch_add(1, Ordering::Relaxed);
    let _active_conn_guard = ActiveConnGuard(Arc::clone(&telemetry));
    let flow_id = NEXT_TCP_FLOW_ID.fetch_add(1, Ordering::Relaxed);
    let _flow_guard = FlowCleanupGuard {
        leg: Arc::clone(&leg),
        flow_id,
    };
    let (client_read, client_write) = client_stream.into_split();
    let (upstream_read, upstream_write) = upstream_stream.into_split();

    let leg_u = Arc::clone(&leg);
    let tel_u = Arc::clone(&telemetry);
    let cut_u = leg.subscribe_cut();
    let uplink = tokio::spawn(async move {
        pump_direction(
            client_read,
            upstream_write,
            Direction::Uplink,
            flow_id,
            leg_u,
            tel_u,
            cut_u,
        )
        .await;
    });

    let leg_d = Arc::clone(&leg);
    let tel_d = Arc::clone(&telemetry);
    let cut_d = leg.subscribe_cut();
    let downlink = tokio::spawn(async move {
        pump_direction(
            upstream_read,
            client_write,
            Direction::Downlink,
            flow_id,
            leg_d,
            tel_d,
            cut_d,
        )
        .await;
    });

    let _ = tokio::join!(uplink, downlink);
    Ok(())
}

fn spawn_writer_egress(
    mut rx: mpsc::Receiver<ScheduledChunk>,
    mut writer: OwnedWriteHalf,
    mut cut_rx: watch::Receiver<bool>,
    telemetry: Arc<Telemetry>,
) -> JoinHandle<Option<OwnedWriteHalf>> {
    tokio::spawn(async move {
        loop {
            let item = tokio::select! {
                biased;
                _ = wait_for_cut(&mut cut_rx) => {
                    let _ = writer.shutdown().await;
                    return None;
                }
                msg = rx.recv() => match msg {
                    Some(m) => m,
                    None => return Some(writer),
                }
            };
            tokio::select! {
                biased;
                _ = wait_for_cut(&mut cut_rx) => {
                    let _ = writer.shutdown().await;
                    return None;
                }
                _ = tokio::time::sleep_until(item.deliver_at) => {}
            }
            let len = item.data.len();
            tokio::select! {
                biased;
                _ = wait_for_cut(&mut cut_rx) => {
                    let _ = writer.shutdown().await;
                    return None;
                }
                res = writer.write_all(&item.data) => {
                    if res.is_err() {
                        let _ = writer.shutdown().await;
                        return None;
                    }
                    telemetry.packets_forwarded.fetch_add(1, Ordering::Relaxed);
                    telemetry.bytes_forwarded.fetch_add(len as u64, Ordering::Relaxed);
                }
            }
        }
    })
}

fn spawn_stage_egress(
    mut rx: mpsc::Receiver<ScheduledChunk>,
    next_tx: mpsc::Sender<Bytes>,
    mut cut_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let item = tokio::select! {
                biased;
                _ = wait_for_cut(&mut cut_rx) => break,
                msg = rx.recv() => match msg {
                    Some(m) => m,
                    None => break,
                }
            };
            tokio::select! {
                biased;
                _ = wait_for_cut(&mut cut_rx) => break,
                _ = tokio::time::sleep_until(item.deliver_at) => {}
            }
            tokio::select! {
                biased;
                _ = wait_for_cut(&mut cut_rx) => break,
                res = next_tx.send(item.data) => {
                    if res.is_err() {
                        break;
                    }
                }
            }
        }
    })
}

fn spawn_hop_pipeline(
    hops: Vec<Arc<HopRuntime>>,
    dir: Direction,
    flow_id: u64,
    writer: OwnedWriteHalf,
    leg: &LegRuntime,
    telemetry: &Arc<Telemetry>,
) -> (
    mpsc::Sender<ScheduledChunk>,
    Vec<JoinHandle<()>>,
    JoinHandle<Option<OwnedWriteHalf>>,
) {
    let (first_tx, first_rx) = mpsc::channel::<ScheduledChunk>(HOP_CHAN_CAP);
    let mut stage_handles = Vec::new();

    if hops.len() <= 1 {
        let writer_handle =
            spawn_writer_egress(first_rx, writer, leg.subscribe_cut(), Arc::clone(telemetry));
        return (first_tx, stage_handles, writer_handle);
    }

    let num_hops = hops.len();
    let (stage_tx, mut prev_bytes_rx) = mpsc::channel::<Bytes>(HOP_CHAN_CAP);
    stage_handles.push(spawn_stage_egress(first_rx, stage_tx, leg.subscribe_cut()));

    for (idx, hop) in hops.into_iter().enumerate().skip(1) {
        let is_last = idx + 1 == num_hops;
        let (sched_tx, sched_rx) = mpsc::channel::<ScheduledChunk>(HOP_CHAN_CAP);
        let mut in_cut = leg.subscribe_cut();
        let tel = Arc::clone(telemetry);
        let mut in_rx = prev_bytes_rx;
        stage_handles.push(tokio::spawn(async move {
            loop {
                let chunk = tokio::select! {
                    biased;
                    _ = wait_for_cut(&mut in_cut) => break,
                    msg = in_rx.recv() => match msg {
                        Some(c) => c,
                        None => break,
                    }
                };
                let (deliver_at, backpressure) =
                    match hop.schedule_tcp_flow(dir, flow_id, chunk.len(), &tel) {
                    TcpSchedule::Cut => break,
                    TcpSchedule::Deliver {
                        deliver_at,
                        backpressure,
                    } => (deliver_at, backpressure),
                };
                tokio::select! {
                    biased;
                    _ = wait_for_cut(&mut in_cut) => break,
                    res = sched_tx.send(ScheduledChunk { data: chunk, deliver_at }) => {
                        if res.is_err() {
                            break;
                        }
                    }
                }
                if !backpressure.is_zero() {
                    tokio::select! {
                        biased;
                        _ = wait_for_cut(&mut in_cut) => break,
                        _ = tokio::time::sleep(backpressure) => {}
                    }
                }
            }
        }));

        if !is_last {
            let (next_tx, next_rx) = mpsc::channel::<Bytes>(HOP_CHAN_CAP);
            stage_handles.push(spawn_stage_egress(sched_rx, next_tx, leg.subscribe_cut()));
            prev_bytes_rx = next_rx;
        } else {
            let writer_handle =
                spawn_writer_egress(sched_rx, writer, leg.subscribe_cut(), Arc::clone(telemetry));
            return (first_tx, stage_handles, writer_handle);
        }
    }

    unreachable!("hops.len() >= 2 always returns from last hop")
}

async fn drain_pipeline(
    first_tx: mpsc::Sender<ScheduledChunk>,
    stage_handles: Vec<JoinHandle<()>>,
    writer_handle: JoinHandle<Option<OwnedWriteHalf>>,
) -> Option<OwnedWriteHalf> {
    drop(first_tx);
    for h in stage_handles {
        let _ = h.await;
    }
    writer_handle.await.ok().flatten()
}

async fn pump_direction(
    mut reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    dir: Direction,
    flow_id: u64,
    leg: Arc<LegRuntime>,
    telemetry: Arc<Telemetry>,
    mut cut_rx: watch::Receiver<bool>,
) {
    let mut writer_opt = Some(writer);
    let mut hops_gen_rx = leg.subscribe_hops_generation();
    let mut buf = vec![0u8; TCP_READ_BUF];

    'epoch: loop {
        let Some(writer) = writer_opt.take() else {
            break;
        };
        if *cut_rx.borrow() {
            let mut w = writer;
            let _ = w.shutdown().await;
            break;
        }

        let _ = *hops_gen_rx.borrow_and_update();
        let hops = leg.hops_snapshot();
        let hop0 = hops.first().cloned();
        let (first_tx, stage_handles, writer_handle) =
            spawn_hop_pipeline(hops, dir, flow_id, writer, &leg, &telemetry);

        let mut swap_topology = false;
        loop {
            if *cut_rx.borrow() {
                drain_pipeline(first_tx, stage_handles, writer_handle).await;
                break 'epoch;
            }
            if hops_gen_rx.has_changed().unwrap_or(false) {
                swap_topology = true;
                break;
            }

            let n = tokio::select! {
                biased;
                _ = wait_for_cut(&mut cut_rx) => {
                    drain_pipeline(first_tx, stage_handles, writer_handle).await;
                    break 'epoch;
                }
                res = hops_gen_rx.changed() => {
                    if res.is_ok() {
                        swap_topology = true;
                        break;
                    }
                    continue;
                }
                res = reader.read(&mut buf) => match res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                }
            };

            let chunk = Bytes::copy_from_slice(&buf[..n]);
            let (deliver_at, backpressure) = match hop0 {
                Some(ref h) => match h.schedule_tcp_flow(dir, flow_id, n, &telemetry) {
                    TcpSchedule::Cut => {
                        drain_pipeline(first_tx, stage_handles, writer_handle).await;
                        break 'epoch;
                    }
                    TcpSchedule::Deliver {
                        deliver_at,
                        backpressure,
                    } => (deliver_at, backpressure),
                },
                None => (Instant::now(), Duration::ZERO),
            };

            let sent_ok = tokio::select! {
                biased;
                _ = wait_for_cut(&mut cut_rx) => false,
                res = first_tx.send(ScheduledChunk { data: chunk, deliver_at }) => res.is_ok(),
            };
            if !sent_ok {
                drain_pipeline(first_tx, stage_handles, writer_handle).await;
                break 'epoch;
            }

            if !backpressure.is_zero() {
                tokio::select! {
                    biased;
                    _ = wait_for_cut(&mut cut_rx) => {
                        drain_pipeline(first_tx, stage_handles, writer_handle).await;
                        break 'epoch;
                    }
                    res = hops_gen_rx.changed() => {
                        if res.is_ok() {
                            swap_topology = true;
                            break;
                        }
                    }
                    _ = tokio::time::sleep(backpressure) => {}
                }
            }
        }

        writer_opt = drain_pipeline(first_tx, stage_handles, writer_handle).await;
        if !swap_topology {
            if let Some(mut w) = writer_opt.take() {
                let _ = w.shutdown().await;
            }
            break;
        }
    }
}
