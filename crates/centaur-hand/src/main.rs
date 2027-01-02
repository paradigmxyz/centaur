//! `centaur-hand`: serve one Centaur hand.

use std::{net::SocketAddr, path::PathBuf};

use clap::Parser;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(about = "Serve a Centaur hand's workspace tools over HTTP")]
struct Cli {
    /// Address for the tool HTTP server.
    #[arg(
        long,
        env = "CENTAUR_HAND_LISTEN",
        default_value = "0.0.0.0:7070",
        value_name = "ADDR"
    )]
    listen: SocketAddr,
    /// Address for `GET /healthz`.
    #[arg(
        long,
        env = "CENTAUR_HAND_HEALTH_LISTEN",
        default_value = "0.0.0.0:7071",
        value_name = "ADDR"
    )]
    health_listen: SocketAddr,
    /// File holding the hand's bearer token.
    #[arg(
        long,
        env = "CENTAUR_HAND_TOKEN_FILE",
        default_value = "/var/run/centaur-hand/token",
        value_name = "PATH"
    )]
    token_file: PathBuf,
    /// Directory the workspace tools run in.
    #[arg(
        long,
        env = "CENTAUR_HAND_WORKSPACE",
        default_value = "/home/agent/workspace",
        value_name = "PATH"
    )]
    workspace: PathBuf,
    /// Shared multi-tenant iron-proxy URL to forward loopback proxy traffic to.
    #[arg(long, env = "CENTAUR_HAND_EGRESS_PROXY", value_name = "URL")]
    egress_proxy: Option<String>,
    /// Loopback address for the built-in HTTP proxy forwarder.
    #[arg(
        long,
        env = "CENTAUR_HAND_PROXY_LISTEN",
        default_value = "127.0.0.1:8080",
        value_name = "ADDR"
    )]
    proxy_listen: SocketAddr,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let cli = Cli::parse();
    let egress_proxy = cli
        .egress_proxy
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let config = centaur_hand::Config {
        listen: cli.listen,
        health_listen: cli.health_listen,
        token_file: cli.token_file,
        workspace: cli.workspace,
        egress_proxy,
        proxy_listen: cli.proxy_listen,
    };
    let mut hand = centaur_hand::start(config).await?;
    tokio::select! {
        signal = tokio::signal::ctrl_c() => signal?,
        reason = hand.stopped() => anyhow::bail!("hand stopped serving: {reason}"),
    }
    Ok(())
}
