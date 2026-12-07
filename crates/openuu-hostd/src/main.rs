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

/// Copy only the entries `src` has and `dst` lacks, leaving existing files in
/// `dst` untouched. Used when the destination directory already exists but was
/// created empty (or partially populated) before the migration ran. Returns
/// false when anything could not be copied, so the caller does not mark the
/// migration as done and the next start retries it.
fn copy_missing_entries(src: &std::path::Path, dst: &std::path::Path) -> bool {
    let entries = match std::fs::read_dir(src) {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("openuu-hostd: could not read legacy data dir {src:?}: {e}");
            return false;
        }
    };
    let mut complete = true;
    for entry in entries.flatten() {
        let target = dst.join(entry.file_name());
        if target.exists() {
            continue;
        }
        let ty = match entry.file_type() {
            Ok(ty) => ty,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        if ty.is_dir() {
            if let Err(e) = copy_dir_recursive(&entry.path(), &target) {
                eprintln!("openuu-hostd: could not copy legacy dir {target:?}: {e}");
                complete = false;
            }
        } else if let Err(e) = std::fs::copy(entry.path(), &target) {
            eprintln!("openuu-hostd: could not copy legacy file {target:?}: {e}");
            complete = false;
        }
    }
    complete
}

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Marker file dropped into the pre-rename data directory once its contents
/// have been migrated, so the migration never runs twice.
const MIGRATION_MARKER: &str = ".openuu-migrated";

use openuu_hostd::bridge_ipc::SubprocessSystemBridge;
use openuu_hostd::runtime::{
    load_or_create_host_identity, open_daemon_ledger, serve_control_socket,
};
use openuu_hostd::webrtc_peer::run_signaling_loop;
use openuu_hostd::{HostDaemon, HostDaemonConfig};

/// Read an OPENUU_* variable, falling back to the pre-rename RSDESK_* name so
/// deployments that have not updated their configuration keep working.
/// OPENUU_SERVER_* additionally maps to RSDESK_SIGNAL_* — that was the
/// pre-rename signal server's env namespace, and hostd's server URL lived
/// there (`RSDESK_SIGNAL_URL`).
fn env_var_os(name: &str) -> Option<std::ffi::OsString> {
    if let Some(v) = std::env::var_os(name) {
        return Some(v);
    }
    let legacy = name
        .strip_prefix("OPENUU_SERVER_")
        .map(|rest| format!("RSDESK_SIGNAL_{rest}"))
        .or_else(|| {
            name.strip_prefix("OPENUU_")
                .map(|rest| format!("RSDESK_{rest}"))
        })?;
    std::env::var_os(legacy)
}

fn env_var(name: &str) -> Option<String> {
    env_var_os(name).and_then(|v| v.into_string().ok())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let data_dir = env_var_os("OPENUU_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join("Library/Application Support/openuu"))
                .unwrap_or_else(|| PathBuf::from("./openuu-data"))
        });
    // One-time migration: pre-rename installs kept host identity, account
    // binding and the daemon ledger under the RSDesk data directory. Move it
    // over so upgrades do not silently reset the device to a fresh identity.
    //
    // The macOS LaunchAgent always exports OPENUU_DATA_DIR pointing at the
    // standard openuu location, so the migration must not be gated on that
    // variable being unset; it is gated on the target being the standard
    // location, so an explicitly relocated data dir is never written to.
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(&home);
        let legacy_dir = home.join("Library/Application Support/RSDesk");
        let default_dir = home.join("Library/Application Support/openuu");
        // The marker makes this genuinely one-time: without it every start
        // would re-copy the legacy files, resurrecting account material the
        // user deleted by signing out.
        let migrated_marker = legacy_dir.join(MIGRATION_MARKER);
        if legacy_dir.is_dir() && data_dir == default_dir && !migrated_marker.exists() {
            if !data_dir.exists() {
                if let Err(e) = std::fs::rename(&legacy_dir, &data_dir) {
                    eprintln!(
                        "openuu-hostd: could not migrate legacy data dir {legacy_dir:?}: {e}; copying instead"
                    );
                    // keep the legacy copy in place; removal is the user's call
                    // The marker is written only when the copy completed, so a
                    // partial copy is retried on the next start.
                    if copy_missing_entries(&legacy_dir, &data_dir)
                        && std::fs::write(&migrated_marker, b"migrated\n").is_err()
                    {
                        eprintln!(
                            "openuu-hostd: could not write the migration marker {migrated_marker:?}"
                        );
                    }
                }
            } else {
                // The target already exists (the app creates it before hostd
                // starts), so carry over only the entries it is missing.
                // The marker is written only when the copy completed, so a
                // partial copy is retried on the next start.
                if copy_missing_entries(&legacy_dir, &data_dir)
                    && std::fs::write(&migrated_marker, b"migrated\n").is_err()
                {
                    eprintln!(
                        "openuu-hostd: could not write the migration marker {migrated_marker:?}"
                    );
                }
            }
        }
    }
    // migrate local sqlite ledger name if the directory was moved with the old file inside;
    // the -wal/-shm sidecars must move with it or pages committed to the old
    // write-ahead log are lost.
    for suffix in ["", "-wal", "-shm"] {
        let legacy_db = data_dir.join(format!("rsdesk.sqlite{suffix}"));
        let new_db = data_dir.join(format!("openuu.sqlite{suffix}"));
        if legacy_db.exists() && !new_db.exists() {
            let _ = std::fs::rename(&legacy_db, &new_db);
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

    let force_legacy_env = matches!(
        env_var("OPENUU_FORCE_LEGACY_ENV")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    );
    let mut config = HostDaemonConfig {
        data_dir: data_dir.clone(),
        signal_url: env_var("OPENUU_SERVER_URL").unwrap_or_else(|| "ws://127.0.0.1:8443/ws".into()),
        host_id: env_var("OPENUU_HOST_ID").unwrap_or_else(|| "mac-local".into()),
        host_name: env_var("OPENUU_HOST_NAME").unwrap_or_else(|| "My Mac".into()),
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
