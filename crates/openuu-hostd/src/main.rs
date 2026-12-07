fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use openuu_hostd::bridge_ipc::SubprocessSystemBridge;
use openuu_hostd::runtime::{
    load_or_create_host_identity, open_daemon_ledger, serve_control_socket,
};
use openuu_hostd::webrtc_peer::run_signaling_loop;
use openuu_hostd::{HostDaemon, HostDaemonConfig};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut data_dir = std::env::var_os("OPENUU_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join("Library/Application Support/openuu"))
                .unwrap_or_else(|| PathBuf::from("./openuu-data"))
        });
    // One-time migration: pre-rename installs kept host identity, account
    // binding and the daemon ledger under the RSDesk data directory. Move it
    // over so upgrades do not silently reset the device to a fresh identity.
    if std::env::var_os("OPENUU_DATA_DIR").is_none() {
        if let Some(home) = std::env::var_os("HOME") {
            let legacy_dir = PathBuf::from(&home).join("Library/Application Support/RSDesk");
            if legacy_dir.is_dir() && !data_dir.exists() {
                if let Err(e) = std::fs::rename(&legacy_dir, &data_dir) {
                    eprintln!(
                        "openuu-hostd: could not migrate legacy data dir {legacy_dir:?}: {e}; copying instead"
                    );
                    if copy_dir_recursive(&legacy_dir, &data_dir).is_ok() {
                        // keep the legacy copy in place; removal is the user's call
                    }
                }
            }
        }
    }
    // migrate local sqlite ledger name if the directory was moved with the old file inside
    let legacy_db = data_dir.join("rsdesk.sqlite");
    let new_db = data_dir.join("openuu.sqlite");
    if legacy_db.exists() && !new_db.exists() {
        let _ = std::fs::rename(&legacy_db, &new_db);
    }
    let exe_dir = std::env::current_exe()?
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let bridge_bin = std::env::var_os("OPENUU_BRIDGE_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| exe_dir.join("openuu-bridge-host"));
    let helper_bin = std::env::var_os("OPENUU_HELPER_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| exe_dir.join("openuu-helper"));

    let mut ledger = open_daemon_ledger(&data_dir)?;
    let identity = load_or_create_host_identity(&data_dir)?;

    let force_legacy_env = matches!(
        std::env::var("OPENUU_FORCE_LEGACY_ENV")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    );
    let mut config = HostDaemonConfig {
        data_dir: data_dir.clone(),
        signal_url: std::env::var("OPENUU_SERVER_URL")
            .unwrap_or_else(|_| "ws://127.0.0.1:8443/ws".into()),
        host_id: std::env::var("OPENUU_HOST_ID").unwrap_or_else(|_| "mac-local".into()),
        host_name: std::env::var("OPENUU_HOST_NAME").unwrap_or_else(|_| "My Mac".into()),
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

    let daemon = Arc::new(Mutex::new(HostDaemon::new(ledger, identity, bridge)));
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
            } else if was_account_bound && !force_legacy_env {
                // Account was unbound or self-revoked: pause signaling until user re-binds.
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
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        }
    });

    serve_control_socket(&sock_path, daemon, config).await?;
    Ok(())
}
