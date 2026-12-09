use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use sim_net::config::SimNetConfig;
use sim_net::start_sim_net;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "sim-net", version, about = "Multi-node weak-network L4 proxy simulator")]
struct Cli {
    /// Optional TOML config file (overrides --preset / listen flags if provided)
    #[arg(long)]
    config: Option<PathBuf>,
    /// Built-in preset: clean, jp_hairpin, tw_jp_us, cellular_weak, dual_jp_proxy, softbank_spike_heavy
    #[arg(long, default_value = "clean")]
    preset: String,
    #[arg(long, default_value = "127.0.0.1:19443")]
    leg_a_listen: SocketAddr,
    #[arg(long, default_value = "127.0.0.1:19445")]
    leg_b_listen: SocketAddr,
    #[arg(long, default_value = "127.0.0.1:9443")]
    upstream_wss: SocketAddr,
    #[arg(long, default_value = "127.0.0.1:9444")]
    upstream_quic: SocketAddr,
    #[arg(long, default_value = "127.0.0.1:19450")]
    ctrl_listen: SocketAddr,
}

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let cli = Cli::parse();
    let cfg = match cli.config {
        Some(path) => SimNetConfig::load(&path)?,
        None => SimNetConfig::from_preset(
            &cli.preset,
            cli.leg_a_listen,
            cli.leg_b_listen,
            cli.upstream_wss,
            cli.upstream_quic,
            cli.ctrl_listen,
        )?,
    };

    let running = start_sim_net(cfg).await?;
    println!("sim-net ready ctrl={}", running.ctrl_addr);
    for (name, addrs) in &running.leg_addrs {
        println!(
            "  {name}: tcp={} udp={}",
            addrs.tcp_listen, addrs.udp_listen
        );
    }

    tokio::signal::ctrl_c()
        .await
        .context("failed to listen for Ctrl+C")?;
    let _ = running.shutdown_tx.send(true);
    let _ = running.join_handle.await;
    Ok(())
}
