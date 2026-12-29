use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use openuu_core::env::{env_var, env_var_os};
use openuu_core::migration::migrate_legacy_data_dir;
use openuu_core::service::private_host_id;
use openuu_hostd::bridge_ipc::SubprocessSystemBridge;
use openuu_hostd::network::{NetworkConfig, NetworkService, PROXY_PORT, system_addresses};
use openuu_hostd::runtime::{
    load_or_create_controller_identity, load_or_create_host_identity, open_daemon_ledger,
    serve_control_socket,
};
use openuu_hostd::webrtc_peer::run_signaling_loop;
use openuu_hostd::{HostDaemon, HostDaemonConfig};

/// launchd ends this process when sharing is turned off, the app is replaced, or the person logs out.
#[cfg(unix)]
fn settle_when_terminated(daemon: Arc<Mutex<HostDaemon>>) -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate())?;
    tokio::spawn(async move {
        terminate.recv().await;
        openuu_hostd::runtime::settle_before_exit(&daemon).await;
        std::process::exit(0);
    });
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let data_dir = openuu_core::migration::default_data_dir();
    // One-time migration: pre-rename installs kept host identity, account
    // binding and the daemon ledger under the RSDesk data directory. The
    // migration lives in openuu-core so the nsh extension performs the exact
    // same move — whichever component starts first migrates, once.
    migrate_legacy_data_dir(&data_dir);
    // Rename the ledger files. The -wal/-shm sidecars only make sense paired
    // with the main database they came from: renaming them independently
    // could graft a stale write-ahead log onto a newer openuu.sqlite, so they
    // move only when the main rsdesk.sqlite itself was renamed, and never
    // onto an existing file. Files that cannot be migrated are left in
    // place — sqlite ignores stray sidecars whose main db is absent.
    let legacy_main = data_dir.join("rsdesk.sqlite");
    let new_main = data_dir.join("openuu.sqlite");
    if legacy_main.exists() && !new_main.exists() {
        match std::fs::rename(&legacy_main, &new_main) {
            Ok(()) => {
                for suffix in ["-wal", "-shm"] {
                    let legacy_db = data_dir.join(format!("rsdesk.sqlite{suffix}"));
                    let new_db = data_dir.join(format!("openuu.sqlite{suffix}"));
                    if legacy_db.exists()
                        && !new_db.exists()
                        && let Err(e) = std::fs::rename(&legacy_db, &new_db)
                    {
                        eprintln!(
                            "openuu-hostd: could not rename {legacy_db:?}: {e}; the sidecar stays behind"
                        );
                    }
                }
            }
            Err(e) => {
                eprintln!(
                    "openuu-hostd: could not rename {legacy_main:?}: {e}; starting with the existing ledger"
                );
            }
        }
    }
    let exe_dir = std::env::current_exe()?
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let bridge_bin = env_var_os("OPENUU_BRIDGE_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| exe_dir.join("openuu-bridge-host"));
    let helper_bin = env_var_os("OPENUU_HELPER_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| exe_dir.join("openuu-helper"));

    let mut ledger = open_daemon_ledger(&data_dir)?;
    let identity = load_or_create_host_identity(&data_dir)?;

    let force_legacy_env = openuu_core::env::env_flag("OPENUU_FORCE_LEGACY_ENV");
    let (default_id, default_name) = if cfg!(windows) {
        ("windows-local", "My Windows PC")
    } else {
        ("mac-local", "My Mac")
    };
    let mut config = HostDaemonConfig {
        data_dir: data_dir.clone(),
        signal_url: env_var("OPENUU_SERVER_URL").unwrap_or_else(|| "ws://127.0.0.1:8443/ws".into()),
        host_id: env_var("OPENUU_HOST_ID").unwrap_or_else(|| default_id.into()),
        host_name: env_var("OPENUU_HOST_NAME").unwrap_or_else(|| default_name.into()),
        bridge_bin: bridge_bin.clone(),
        helper_bin: helper_bin.clone(),
    };
    if !force_legacy_env && let Ok(Some(binding)) = ledger.get_host_account_binding() {
        config.signal_url = binding.signal_url;
        config.host_id = binding.device_id;
        config.host_name = binding.display_name;
    }

    let bridge = Arc::new(SubprocessSystemBridge::spawn(&bridge_bin, &helper_bin)?);
    let media_tx = bridge.media_tx.clone();

    let recovered = HostDaemon::run_startup_recovery(&mut ledger, bridge.as_ref())?;
    if recovered > 0 {
        eprintln!("openuu-hostd recovered {recovered} unsettled desktop step(s) on startup");
    }

    let mut daemon = HostDaemon::new(ledger, identity, bridge);
    match start_network(&daemon, &config) {
        Ok(network) => daemon.network = Some(Arc::new(network)),
        Err(err) => eprintln!("trusted-device network is unavailable: {err:#}"),
    }
    // This service first starts when someone at the Mac sets sharing up, and again after the app is
    // replaced or at login. An answered question is not asked a second time.
    daemon.ask_local_network = openuu_hostd::local_network::ask;
    (daemon.ask_local_network)();
    let daemon = Arc::new(Mutex::new(daemon));
    let sock_path = data_dir.join("hostd.sock");

    let daemon_sig = Arc::clone(&daemon);
    let config_sig = config.clone();
    tokio::spawn(async move {
        let mut reload_rx = daemon_sig.lock().unwrap().account_reload_notify.subscribe();
        let mut was_account_bound = false;
        loop {
            let _ = reload_rx.borrow_and_update();
            let currently_bound = {
                let d = daemon_sig.lock().unwrap();
                let ledger = d.ledger.lock().unwrap();
                ledger.get_host_account_binding().ok().flatten().is_some()
            };
            if currently_bound {
                was_account_bound = true;
            } else if was_account_bound
                && !force_legacy_env
                && !config_sig
                    .data_dir
                    .join(openuu_core::service::SERVICE_FILE)
                    .exists()
            {
                // Account was unbound or self-revoked: pause signaling until user re-binds.
                let bridge = Arc::clone(&daemon_sig.lock().unwrap().bridge);
                let _ = bridge.set_keep_awake(false);
                if reload_rx.changed().await.is_err() {
                    break;
                }
                continue;
            }
            if let Err(err) = run_signaling_loop(
                Arc::clone(&daemon_sig),
                config_sig.clone(),
                media_tx.clone(),
            )
            .await
            {
                eprintln!("signaling reconnect: {err}");
            }
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => (),
                _ = reload_rx.changed() => (),
            }
        }
    });

    #[cfg(unix)]
    settle_when_terminated(Arc::clone(&daemon))?;
    serve_control_socket(&sock_path, daemon, config).await?;
    Ok(())
}

fn start_network(daemon: &HostDaemon, config: &HostDaemonConfig) -> anyhow::Result<NetworkService> {
    let host_id = private_host_id(&daemon.identity.public_key_bytes());
    NetworkService::start(
        NetworkConfig {
            data_dir: config.data_dir.clone(),
            name: config.private_name(&host_id),
            proxy_port: PROXY_PORT,
            addresses: system_addresses,
        },
        &daemon.identity,
        load_or_create_controller_identity(&config.data_dir)?,
        Arc::clone(&daemon.ledger),
    )
}
