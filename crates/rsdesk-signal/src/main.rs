use std::net::SocketAddr;

use rsdesk_signal::{AppState, SignalConfig, build_router};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let bind_addr: SocketAddr = std::env::var("RSDESK_SIGNAL_BIND")
        .unwrap_or_else(|_| "0.0.0.0:8443".into())
        .parse()?;
    let stun_urls = std::env::var("RSDESK_STUN_URLS")
        .unwrap_or_else(|_| "stun:stun.l.google.com:19302".into())
        .split(',')
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .collect();
    let turn_urls = std::env::var("RSDESK_TURN_URLS")
        .unwrap_or_default()
        .split(',')
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .collect();
    let turn_shared_secret = std::env::var("RSDESK_TURN_SECRET")
        .ok()
        .filter(|s| !s.is_empty());
    let turn_ttl_secs = std::env::var("RSDESK_TURN_TTL")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3600);

    let state = AppState::new(SignalConfig {
        bind_addr,
        stun_urls,
        turn_urls,
        turn_shared_secret,
        turn_ttl_secs,
    });
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    axum::serve(listener, build_router(state)).await?;
    Ok(())
}
