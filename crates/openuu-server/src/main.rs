use std::net::SocketAddr;
use std::path::PathBuf;

use openuu_server::webauthn::WebAuthnConfig;
use openuu_server::{AppState, SignalConfig, build_router};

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
    let bind_addr: SocketAddr = std::env::var("OPENUU_SERVER_BIND")
        .unwrap_or_else(|_| "0.0.0.0:8443".into())
        .parse()?;
    let stun_urls = std::env::var("OPENUU_STUN_URLS")
        .unwrap_or_else(|_| "stun:stun.l.google.com:19302".into())
        .split(',')
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .collect();
    let turn_urls = split_csv_env("OPENUU_TURN_URLS");
    let turn_shared_secret = std::env::var("OPENUU_TURN_SECRET")
        .ok()
        .filter(|s| !s.is_empty());
    let turn_ttl_secs = std::env::var("OPENUU_TURN_TTL")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3600);

    let data_dir = std::env::var("OPENUU_DATA_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let rp_id = std::env::var("OPENUU_RP_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let rp_origins = split_csv_env("OPENUU_RP_ORIGINS");
    let apple_app_ids = split_csv_env("OPENUU_APPLE_APP_IDS");
    let android_package_name =
        std::env::var("OPENUU_ANDROID_PACKAGE_NAME").unwrap_or_else(|_| "dev.openuu.app".into());
    let android_cert_sha256 = split_csv_env("OPENUU_ANDROID_CERT_SHA256");
    let allow_legacy_mode = matches!(
        std::env::var("OPENUU_ALLOW_LEGACY_MODE")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    );
    let trust_proxy_headers = matches!(
        std::env::var("OPENUU_TRUST_PROXY_HEADERS")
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
        data_dir,
        webauthn: WebAuthnConfig {
            rp_id,
            rp_origins,
            apple_app_ids,
            android_package_name,
            android_cert_sha256,
        },
        allow_legacy_mode,
        trust_proxy_headers,
    })?;
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    axum::serve(
        listener,
        build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}
