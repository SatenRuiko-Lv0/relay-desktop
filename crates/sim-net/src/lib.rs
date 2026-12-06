pub mod config;
pub mod control_http;
pub mod impairment;
pub mod tcp_proxy;
pub mod telemetry;
pub mod udp_proxy;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::watch;
use tracing::info;

use crate::config::SimNetConfig;
use crate::control_http::run_control_http;
use crate::impairment::SimNetState;
use crate::tcp_proxy::run_tcp_proxy;
use crate::udp_proxy::run_udp_proxy;

#[derive(Debug, Clone)]
pub struct BoundLegAddrs {
    pub tcp_listen: SocketAddr,
    pub udp_listen: SocketAddr,
}

pub struct RunningSimNet {
    pub ctrl_addr: SocketAddr,
    pub leg_addrs: BTreeMap<String, BoundLegAddrs>,
    pub state: Arc<SimNetState>,
    pub shutdown_tx: watch::Sender<bool>,
    pub join_handle: tokio::task::JoinHandle<()>,
}

pub async fn start_sim_net(cfg: SimNetConfig) -> Result<RunningSimNet> {
    cfg.validate()?;
    let state = SimNetState::new(cfg.clone());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let ctrl_listener = TcpListener::bind(cfg.ctrl_listen)
        .await
        .with_context(|| format!("failed to bind sim-net ctrl_listen {}", cfg.ctrl_listen))?;
    let ctrl_addr = ctrl_listener.local_addr()?;

    let mut leg_addrs = BTreeMap::new();
    let mut proxy_tasks = Vec::new();

    for (name, leg_cfg) in &cfg.legs {
        let leg_rt = Arc::clone(state.legs.get(name).expect("leg exists"));
        let tcp_listener = TcpListener::bind(leg_cfg.tcp_listen)
            .await
            .with_context(|| format!("failed to bind tcp_listen for leg '{name}'"))?;
        let bound_tcp = tcp_listener.local_addr()?;

        let udp_sock = Arc::new(
            UdpSocket::bind(leg_cfg.udp_listen)
                .await
                .with_context(|| format!("failed to bind udp_listen for leg '{name}'"))?,
        );
        let bound_udp = udp_sock.local_addr()?;

        leg_addrs.insert(
            name.clone(),
            BoundLegAddrs {
                tcp_listen: bound_tcp,
                udp_listen: bound_udp,
            },
        );

        let tcp_leg = Arc::clone(&leg_rt);
        let tcp_tel = Arc::clone(&state.telemetry);
        let tcp_rx = shutdown_rx.clone();
        let tcp_up = leg_cfg.tcp_upstream;
        proxy_tasks.push(tokio::spawn(async move {
            let _ = run_tcp_proxy(tcp_listener, tcp_up, tcp_leg, tcp_tel, tcp_rx).await;
        }));

        let udp_leg = Arc::clone(&leg_rt);
        let udp_tel = Arc::clone(&state.telemetry);
        let udp_rx = shutdown_rx.clone();
        let udp_up = leg_cfg.udp_upstream;
        proxy_tasks.push(tokio::spawn(async move {
            let _ = run_udp_proxy(udp_sock, udp_up, udp_leg, udp_tel, udp_rx).await;
        }));
    }

    let ctrl_state = Arc::clone(&state);
    let ctrl_rx = shutdown_rx;
    let ctrl_task = tokio::spawn(async move {
        let _ = run_control_http(ctrl_listener, ctrl_state, ctrl_rx).await;
    });

    let join_handle = tokio::spawn(async move {
        let _ = ctrl_task.await;
        for t in proxy_tasks {
            let _ = t.await;
        }
    });

    info!(ctrl = %ctrl_addr, legs = ?leg_addrs, "sim-net running");

    Ok(RunningSimNet {
        ctrl_addr,
        leg_addrs,
        state,
        shutdown_tx,
        join_handle,
    })
}
