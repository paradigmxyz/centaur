use std::{env, net::SocketAddr, time::Duration};

use centaur_pg_gateway::{Config, router};
use tracing::info;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let auth_token = env::var("PG_GATEWAY_AUTH_TOKEN")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .ok_or("PG_GATEWAY_AUTH_TOKEN must be set and non-empty")?;

    let mut config = Config::with_auth_token(auth_token);
    if let Some(secs) = parse_env::<u64>("PG_GATEWAY_DEFAULT_TIMEOUT_SECS") {
        config.default_timeout = Duration::from_secs(secs.max(1));
    }
    if let Some(secs) = parse_env::<u64>("PG_GATEWAY_MAX_TIMEOUT_SECS") {
        config.max_timeout = Duration::from_secs(secs.max(1));
    }
    if let Some(rows) = parse_env::<usize>("PG_GATEWAY_MAX_ROWS") {
        config.max_rows = rows.max(1);
    }
    if let Some(bytes) = parse_env::<usize>("PG_GATEWAY_MAX_RESPONSE_BYTES") {
        config.max_response_bytes = bytes.max(1024);
    }
    if let Some(concurrency) = parse_env::<usize>("PG_GATEWAY_MAX_CONCURRENCY") {
        config.max_concurrency = concurrency.max(1);
    }

    let bind: SocketAddr = env::var("BIND_ADDR")
        .unwrap_or_else(|_| "0.0.0.0:8080".to_owned())
        .parse()?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    info!(%bind, "centaur-pg-gateway listening");

    axum::serve(listener, router(config))
        .with_graceful_shutdown(shutdown())
        .await?;
    Ok(())
}

fn parse_env<T: std::str::FromStr>(name: &str) -> Option<T> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .and_then(|v| v.parse().ok())
}

async fn shutdown() {
    let _ = tokio::signal::ctrl_c().await;
}
