use std::net::SocketAddr;

use axum::serve::ListenerExt as _;
use openuu_core::env::{env_flag, env_var, env_var_os, split_csv_env_compat};
use openuu_core::service::valid_service_key;
use openuu_server::webauthn::WebAuthnConfig;
use openuu_server::{AppState, SignalConfig, build_private_router, build_router, relays_over_udp};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // A malformed or empty setting must never silently start a public router.
    let service_key = match std::env::var("OPENUU_SERVICE_KEY") {
        Ok(key) if valid_service_key(&key) => Some(key),
        Err(std::env::VarError::NotPresent) => None,
        _ => anyhow::bail!("invalid OPENUU_SERVICE_KEY"),
    };
    let bind_addr: SocketAddr = env_var("OPENUU_SERVER_BIND")
        .unwrap_or_else(|| "0.0.0.0:8443".into())
        .parse()?;
    let stun_urls = env_var("OPENUU_STUN_URLS")
        .unwrap_or_else(|| "stun:stun.l.google.com:19302".into())
        .split(',')
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.trim().to_string())
        .collect();
    let turn_urls = split_csv_env_compat("OPENUU_TURN_URLS");
    let turn_shared_secret = env_var("OPENUU_TURN_SECRET").filter(|s| !s.is_empty());
    let turn_ttl_secs = env_var("OPENUU_TURN_TTL")
        .and_then(|s| s.parse().ok())
        .unwrap_or(3600);
    if turn_shared_secret.is_none() || !turn_urls.iter().any(|url| relays_over_udp(url)) {
        eprintln!(
            "warning: no UDP TURN relay is configured, so Macs that cannot reach each other directly will not connect.\n\
             Set OPENUU_TURN_SECRET and include turn:<host>:3478?transport=udp in OPENUU_TURN_URLS."
        );
    }

    let database_url = match env_var("OPENUU_DATABASE_URL") {
        Some(url) if !url.trim().is_empty() => url.trim().to_string(),
        _ => {
            eprintln!(
                "FATAL: OPENUU_DATABASE_URL is not set.\n\
                 openuu-server requires PostgreSQL (embedded SQLite storage was removed).\n\
                 Example: OPENUU_DATABASE_URL=postgresql://USER@db-host:5432/openuu_server"
            );
            std::process::exit(2);
        }
    };
    if env_var_os("OPENUU_DATA_DIR").is_some() {
        eprintln!(
            "warning: OPENUU_DATA_DIR is ignored by openuu-server (server state now lives in PostgreSQL)"
        );
    }
    let rp_id = env_var("OPENUU_RP_ID")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let rp_origins = split_csv_env_compat("OPENUU_RP_ORIGINS");
    let apple_app_ids = split_csv_env_compat("OPENUU_APPLE_APP_IDS");
    // Empty/unset must reach the assetlinks builder as empty: unconfigured
    // used to mean the pre-rename default package, and the builder keeps both
    // spellings associated in that case.
    let android_package_name = env_var("OPENUU_ANDROID_PACKAGE_NAME").unwrap_or_default();
    let android_cert_sha256 = split_csv_env_compat("OPENUU_ANDROID_CERT_SHA256");
    // Private deployments never need the unguarded legacy flag. In particular,
    // losing the key must fail startup instead of enabling public registration.
    let private_service = env_flag("OPENUU_PRIVATE_SERVICE");
    if private_service && service_key.is_none() {
        anyhow::bail!("OPENUU_PRIVATE_SERVICE requires OPENUU_SERVICE_KEY");
    }
    let allow_legacy_mode = private_service
        || if service_key.is_some() {
            std::env::var("OPENUU_ALLOW_LEGACY_MODE").as_deref() == Ok("1")
        } else {
            env_flag("OPENUU_ALLOW_LEGACY_MODE")
        };
    let trust_proxy_headers = env_flag("OPENUU_TRUST_PROXY_HEADERS");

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
    let router = match service_key {
        Some(key) => build_private_router(state, key),
        None => build_router(state),
    };
    // The relay carries keystrokes of remote shells. Waiting to fill a packet
    // would delay each of them.
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await?
        .tap_io(|stream| {
            let _ = stream.set_nodelay(true);
        });
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}
