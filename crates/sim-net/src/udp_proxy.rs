use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{debug, warn};

use crate::impairment::{Direction, LegRuntime, UdpSchedule};
use crate::telemetry::Telemetry;

const UDP_MAX_DGRAM: usize = 65_535;
const UDP_SESSION_IDLE_SECS: u64 = 60;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

struct ClientUdpSession {
    upstream_sock: Arc<UdpSocket>,
    last_active_sec: AtomicU64,
    stop_tx: watch::Sender<bool>,
}

pub async fn run_udp_proxy(
    listen_sock: Arc<UdpSocket>,
    upstream_addr: SocketAddr,
    leg: Arc<LegRuntime>,
    telemetry: Arc<Telemetry>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let sessions: Arc<Mutex<HashMap<SocketAddr, Arc<ClientUdpSession>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let sweep_sessions = Arc::clone(&sessions);
    let mut sweep_shutdown = shutdown.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(15));
        loop {
            tokio::select! {
                biased;
                res = sweep_shutdown.changed() => {
                    if res.is_err() || *sweep_shutdown.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    let cutoff = now_secs().saturating_sub(UDP_SESSION_IDLE_SECS);
                    let evicted: Vec<Arc<ClientUdpSession>> = {
                        let mut map = sweep_sessions.lock().unwrap();
                        let stale: Vec<SocketAddr> = map
                            .iter()
                            .filter(|(_, s)| s.last_active_sec.load(Ordering::Relaxed) < cutoff)
                            .map(|(k, _)| *k)
                            .collect();
                        stale.into_iter().filter_map(|k| map.remove(&k)).collect()
                    };
                    for sess in evicted {
                        let _ = sess.stop_tx.send(true);
                    }
                }
            }
        }
    });

    let mut buf = vec![0u8; UDP_MAX_DGRAM];
    loop {
        tokio::select! {
            biased;
            res = shutdown.changed() => {
                if res.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            recv_res = listen_sock.recv_from(&mut buf) => {
                let (len, client_addr) = match recv_res {
                    Ok(v) => v,
                    Err(e) if is_transient_udp_err(&e) => continue,
                    Err(e) => {
                        warn!(leg = %leg.name, error = %e, "udp listen recv_from error");
                        continue;
                    }
                };

                let session = match get_or_create_session(
                    &sessions,
                    client_addr,
                    upstream_addr,
                    &listen_sock,
                    &leg,
                    &telemetry,
                    shutdown.clone(),
                ).await {
                    Ok(s) => s,
                    Err(e) => {
                        debug!(error = %e, "failed to create udp session");
                        continue;
                    }
                };
                session.last_active_sec.store(now_secs(), Ordering::Relaxed);

                let payload = buf[..len].to_vec();
                let leg_c = Arc::clone(&leg);
                let tel_c = Arc::clone(&telemetry);
                let up_sock = Arc::clone(&session.upstream_sock);
                if let Ok(permit) = leg.udp_inflight.clone().try_acquire_owned() {
                    tokio::spawn(async move {
                        let _permit = permit;
                        forward_udp_through_hops(
                            payload,
                            Direction::Uplink,
                            &leg_c,
                            &tel_c,
                            |pkt| async move {
                                let _ = up_sock.send(&pkt).await;
                            },
                        )
                        .await;
                    });
                } else {
                    telemetry.packets_dropped.fetch_add(1, Ordering::Relaxed);
                    telemetry.bytes_dropped.fetch_add(len as u64, Ordering::Relaxed);
                }
            }
        }
    }

    Ok(())
}

async fn get_or_create_session(
    sessions: &Arc<Mutex<HashMap<SocketAddr, Arc<ClientUdpSession>>>>,
    client_addr: SocketAddr,
    upstream_addr: SocketAddr,
    listen_sock: &Arc<UdpSocket>,
    leg: &Arc<LegRuntime>,
    telemetry: &Arc<Telemetry>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<Arc<ClientUdpSession>> {
    if let Some(existing) = sessions.lock().unwrap().get(&client_addr).cloned() {
        return Ok(existing);
    }

    let bind_ip = if upstream_addr.is_ipv6() {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    } else {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    };
    let upstream_sock = Arc::new(UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?);
    upstream_sock.connect(upstream_addr).await?;

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let session = Arc::new(ClientUdpSession {
        upstream_sock: Arc::clone(&upstream_sock),
        last_active_sec: AtomicU64::new(now_secs()),
        stop_tx,
    });

    {
        let mut map = sessions.lock().unwrap();
        if let Some(existing) = map.get(&client_addr).cloned() {
            return Ok(existing);
        }
        map.insert(client_addr, Arc::clone(&session));
    }

    let listen_clone = Arc::clone(listen_sock);
    let leg_clone = Arc::clone(leg);
    let tel_clone = Arc::clone(telemetry);
    let sess_clone = Arc::clone(&session);
    let sessions_map = Arc::clone(sessions);

    tokio::spawn(async move {
        let mut buf = vec![0u8; UDP_MAX_DGRAM];
        loop {
            tokio::select! {
                biased;
                res = shutdown.changed() => {
                    if res.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                res = stop_rx.changed() => {
                    if res.is_err() || *stop_rx.borrow() {
                        break;
                    }
                }
                recv_res = upstream_sock.recv(&mut buf) => {
                    let len = match recv_res {
                        Ok(n) => n,
                        Err(e) if is_transient_udp_err(&e) => continue,
                        Err(_) => break,
                    };
                    sess_clone.last_active_sec.store(now_secs(), Ordering::Relaxed);
                    let payload = buf[..len].to_vec();
                    let leg_h = Arc::clone(&leg_clone);
                    let tel_h = Arc::clone(&tel_clone);
                    let ls = Arc::clone(&listen_clone);
                    if let Ok(permit) = leg_clone.udp_inflight.clone().try_acquire_owned() {
                        tokio::spawn(async move {
                            let _permit = permit;
                            forward_udp_through_hops(
                                payload,
                                Direction::Downlink,
                                &leg_h,
                                &tel_h,
                                |pkt| async move {
                                    let _ = ls.send_to(&pkt, client_addr).await;
                                },
                            )
                            .await;
                        });
                    } else {
                        tel_clone.packets_dropped.fetch_add(1, Ordering::Relaxed);
                        tel_clone.bytes_dropped.fetch_add(len as u64, Ordering::Relaxed);
                    }
                }
            }
        }
        let mut map = sessions_map.lock().unwrap();
        if map
            .get(&client_addr)
            .is_some_and(|cur| Arc::ptr_eq(cur, &sess_clone))
        {
            map.remove(&client_addr);
        }
    });

    Ok(session)
}

async fn forward_udp_through_hops<F, Fut>(
    payload: Vec<u8>,
    dir: Direction,
    leg: &LegRuntime,
    telemetry: &Telemetry,
    send_fn: F,
) where
    F: FnOnce(Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let hops = leg.hops_snapshot();
    let len = payload.len();
    let mut should_reorder = false;
    let mut max_jitter_ms = 0.0f64;
    for hop in hops {
        match hop.schedule_udp(dir, len, telemetry) {
            UdpSchedule::Drop(_) => return,
            UdpSchedule::Deliver {
                deliver_at,
                reorder,
            } => {
                should_reorder |= reorder;
                tokio::time::sleep_until(deliver_at).await;
                let cfg = hop.config();
                max_jitter_ms = max_jitter_ms.max(cfg.jitter_ms);
                if cfg.link_cut || cfg.udp_block {
                    if cfg.link_cut {
                        telemetry.link_cut_drops.fetch_add(1, Ordering::Relaxed);
                    } else {
                        telemetry.udp_blocked_drops.fetch_add(1, Ordering::Relaxed);
                    }
                    telemetry.packets_dropped.fetch_add(1, Ordering::Relaxed);
                    telemetry.bytes_dropped.fetch_add(len as u64, Ordering::Relaxed);
                    return;
                }
            }
        }
    }

    let coord = leg.udp_reorder_coord(dir);
    if should_reorder {
        if let Some(target_seq) = coord.try_claim_defer() {
            let max_wait = Duration::from_secs_f64(
                ((max_jitter_ms / 2.0 + 45.0) / 1000.0).clamp(0.04, 0.25),
            );
            let reordered = coord.wait_until_passed(target_seq, max_wait).await;
            if leg.is_cut() {
                telemetry.link_cut_drops.fetch_add(1, Ordering::Relaxed);
                telemetry.packets_dropped.fetch_add(1, Ordering::Relaxed);
                telemetry.bytes_dropped.fetch_add(len as u64, Ordering::Relaxed);
                return;
            }
            if reordered {
                telemetry
                    .udp_reordered_packets
                    .fetch_add(1, Ordering::Relaxed);
            }
            telemetry.packets_forwarded.fetch_add(1, Ordering::Relaxed);
            telemetry.bytes_forwarded.fetch_add(len as u64, Ordering::Relaxed);
            send_fn(payload).await;
            coord.mark_sent();
            return;
        }
    }

    telemetry.packets_forwarded.fetch_add(1, Ordering::Relaxed);
    telemetry.bytes_forwarded.fetch_add(len as u64, Ordering::Relaxed);
    send_fn(payload).await;
    coord.mark_sent();
}

/// Windows UDP sockets return `WSAECONNRESET` (10054 -> `ErrorKind::ConnectionReset`)
/// when an ICMP Port Unreachable arrives for a previous datagram.
pub fn is_transient_udp_err(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::Interrupted
    )
}
