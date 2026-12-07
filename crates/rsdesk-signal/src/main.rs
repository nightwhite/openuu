use std::net::SocketAddr;

use rsdesk_signal::webauthn::WebAuthnConfig;
use rsdesk_signal::{AppState, SignalConfig, build_router};

fn split_csv_env(name: &str) -> Vec<String> {
    std::env::var(name)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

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
    let turn_urls = split_csv_env("RSDESK_TURN_URLS");
    let turn_shared_secret = std::env::var("RSDESK_TURN_SECRET")
        .ok()
        .filter(|s| !s.is_empty());
    let turn_ttl_secs = std::env::var("RSDESK_TURN_TTL")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3600);

    let database_url = match std::env::var("RSDESK_DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => url.trim().to_string(),
        _ => {
            eprintln!(
                "FATAL: RSDESK_DATABASE_URL is not set.\n\
                 rsdesk-signal requires PostgreSQL (embedded SQLite storage was removed).\n\
                 Example: RSDESK_DATABASE_URL=postgres://USER@db-host:5432/rsdesk_signal"
            );
            std::process::exit(2);
        }
    };
    if std::env::var_os("RSDESK_DATA_DIR").is_some() {
        eprintln!(
            "warning: RSDESK_DATA_DIR is ignored by rsdesk-signal (server state now lives in PostgreSQL)"
        );
    }
    let rp_id = std::env::var("RSDESK_RP_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let rp_origins = split_csv_env("RSDESK_RP_ORIGINS");
    let apple_app_ids = split_csv_env("RSDESK_APPLE_APP_IDS");
    let android_package_name =
        std::env::var("RSDESK_ANDROID_PACKAGE_NAME").unwrap_or_else(|_| "dev.rsdesk.app".into());
    let android_cert_sha256 = split_csv_env("RSDESK_ANDROID_CERT_SHA256");
    let allow_legacy_mode = matches!(
        std::env::var("RSDESK_ALLOW_LEGACY_MODE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    );
    let trust_proxy_headers = matches!(
        std::env::var("RSDESK_TRUST_PROXY_HEADERS")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    );

    let state = AppState::new(SignalConfig {
        bind_addr,
        stun_urls,
        turn_urls,
        turn_shared_secret,
        turn_ttl_secs,
        database_url,
        webauthn: WebAuthnConfig {
            rp_id,
            rp_origins,
            apple_app_ids,
            android_package_name,
            android_cert_sha256,
        },
        allow_legacy_mode,
        trust_proxy_headers,
    })
    .await?;
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    axum::serve(
        listener,
        build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}
