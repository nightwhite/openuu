//! One-time migration of the pre-rename data directory.
//!
//! Pre-rename installs kept account state, keys and the daemon ledger under
//! `~/Library/Application Support/RSDesk`. Both `openuu-hostd` and the nsh
//! extension read the renamed `…/openuu` directory now, so the migration lives
//! here in the shared crate: whichever component starts first performs it, and
//! the marker makes it run at most once.

use std::path::{Path, PathBuf};

/// Marker file dropped into the legacy data directory once its contents have
/// been migrated, so the migration never runs twice — re-copying would
/// resurrect account material the user deleted by signing out.
pub const MIGRATION_MARKER: &str = ".openuu-migrated";

/// The pre-rename data directory inside `home`.
pub fn legacy_data_dir(home: &Path) -> PathBuf {
    home.join("Library/Application Support/RSDesk")
}

/// The current data directory inside `home`.
pub fn default_data_dir_in(home: &Path) -> PathBuf {
    home.join("Library/Application Support/openuu")
}

/// The shared host and controller data directory for this platform.
pub fn default_data_dir() -> PathBuf {
    if let Some(path) = crate::env::env_var_os("OPENUU_DATA_DIR") {
        return PathBuf::from(path);
    }
    #[cfg(windows)]
    {
        windows_data_dir(
            std::env::var_os("LOCALAPPDATA"),
            std::env::var_os("USERPROFILE"),
        )
        .expect("LOCALAPPDATA or USERPROFILE is required to locate the Windows data directory")
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .map(|home| default_data_dir_in(&PathBuf::from(home)))
            .unwrap_or_else(|| PathBuf::from("./openuu-data"))
    }
}

#[cfg(any(windows, test))]
fn windows_data_dir(
    local: Option<std::ffi::OsString>,
    profile: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    local
        .filter(|path| !path.is_empty())
        .map(|path| PathBuf::from(path).join("openuu"))
        .or_else(|| {
            profile
                .filter(|path| !path.is_empty())
                .map(|path| PathBuf::from(path).join("AppData/Local/openuu"))
        })
}

/// Account-owned files that sign-out deletes. When wiping local state these
/// must be removed from BOTH the current and the legacy directory — the
/// migration copies rather than moves, so pre-rename installs can still hold
/// them in the legacy directory.
pub const ACCOUNT_STATE_FILE: &str = "account_state.json";
pub const MASTER_SEED_FILE: &str = "master_identity.seed";
pub const CONTROLLER_SEED_FILE: &str = "controller_ed25519.seed";

/// Wipe the account-owned files in one directory, zeroing secret seeds before
/// unlinking. Mirrors the wipe logic in the nsh extension so both directories
/// are cleaned identically.
///
/// The files are wiped under their cross-process locks, so another openuu
/// process cannot re-create one of them between two wipes. The lock files
/// themselves are persistent and are never removed.
pub fn wipe_account_files_in(dir: &Path) {
    if !dir.is_dir() {
        return;
    }
    let names = [ACCOUNT_STATE_FILE, MASTER_SEED_FILE, CONTROLLER_SEED_FILE];
    // Take every lock first, in a fixed order, so the whole wipe is one
    // indivisible step for the other processes that share this directory.
    let mut locks = Vec::new();
    for name in names {
        let path = dir.join(name);
        match crate::file_lock::FileLock::acquire_with_timeout(
            &crate::file_lock::lock_path_for(&path),
            std::time::Duration::from_secs(5),
        ) {
            Ok(lock) => locks.push(Some(lock)),
            Err(e) => {
                eprintln!(
                    "openuu: could not lock {} before wiping it: {e}",
                    path.display()
                );
                locks.push(None);
            }
        }
    }
    for (name, _lock) in names.iter().zip(locks.iter()) {
        let p = dir.join(name);
        if !p.exists() {
            continue;
        }
        if name.ends_with(".seed") {
            // Overwrite the secret before unlinking it. On Windows the file
            // holds a protected blob rather than the raw seed, and this
            // truncates it; either way nothing readable is left behind.
            let _ = std::fs::write(&p, [0u8; 32]);
        }
        let _ = std::fs::remove_file(&p);
    }
    drop(locks);
}

/// Wipe the active account and, for the default data directory only, the
/// legacy copy that can be migrated into it. A custom data directory is an
/// independent account and must not erase the user's default legacy data.
pub fn wipe_account_files_everywhere(data_dir: &Path) {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    wipe_account_files_for_home(data_dir, home.as_deref());
}

fn wipe_account_files_for_home(data_dir: &Path, home: Option<&Path>) {
    wipe_account_files_in(data_dir);
    if let Some(home) = home.filter(|home| data_dir == default_data_dir_in(home)) {
        let legacy = legacy_data_dir(home);
        if legacy.is_dir() {
            wipe_account_files_in(&legacy);
        }
    }
}

/// Copy only the entries `src` has and `dst` lacks, leaving existing files in
/// `dst` untouched; directories that already exist in `dst` are still merged
/// entry-by-entry so a previously interrupted copy completes instead of being
/// treated as done. Returns false when anything could not be copied, so the
/// caller does not mark the migration as done and the next start retries it.
fn copy_missing_entries(src: &Path, dst: &Path) -> bool {
    if let Err(e) = std::fs::create_dir_all(dst) {
        eprintln!("openuu: could not create data dir {dst:?}: {e}");
        return false;
    }
    let entries = match std::fs::read_dir(src) {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("openuu: could not read legacy data dir {src:?}: {e}");
            return false;
        }
    };
    let mut complete = true;
    for entry in entries {
        // An enumeration error means entries were missed — never treat the
        // copy as complete, or the missed files would never be retried.
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                eprintln!("openuu: could not enumerate an entry of {src:?}: {e}");
                complete = false;
                continue;
            }
        };
        let target = dst.join(entry.file_name());
        let ty = match entry.file_type() {
            Ok(ty) => ty,
            Err(e) => {
                eprintln!("openuu: could not stat legacy entry {target:?}: {e}");
                complete = false;
                continue;
            }
        };
        if ty.is_dir() {
            // Merge into existing directories: a partially copied subdirectory
            // must be completed, not skipped.
            if !copy_missing_entries(&entry.path(), &target) {
                complete = false;
            }
        } else if ty.is_file() {
            if target.exists() {
                continue;
            }
            if let Err(e) = std::fs::copy(entry.path(), &target) {
                eprintln!("openuu: could not copy legacy file {target:?}: {e}");
                complete = false;
            }
        }
        // Sockets/FIFOs/device nodes are runtime state: skipping them is not
        // an incompleteness, so `complete` stays true.
    }
    complete
}

/// Migrate the pre-rename data directory into `data_dir` if it exists and has
/// not been migrated yet. A no-op when there is nothing to migrate, when the
/// user pointed the data dir elsewhere, or when the marker says it already
/// happened. Returns true when the migration is complete (or unneeded), false
/// when it should be retried on the next start.
///
/// Both `openuu-hostd` and the nsh extension call this on startup: whichever
/// runs first performs the copy, and concurrent runs are safe because the
/// copy never overwrites existing files.
pub fn migrate_legacy_data_dir(data_dir: &Path) -> bool {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return true;
    };
    let legacy_dir = legacy_data_dir(&home);
    let default_dir = default_data_dir_in(&home);
    // An explicitly relocated data dir is never written to.
    if data_dir != default_dir {
        return true;
    }
    let migrated_marker = legacy_dir.join(MIGRATION_MARKER);
    if !legacy_dir.is_dir() || migrated_marker.exists() {
        return true;
    }
    let copied = if !data_dir.exists() {
        match std::fs::rename(&legacy_dir, data_dir) {
            Ok(()) => true,
            Err(e) => {
                eprintln!(
                    "openuu: could not rename legacy data dir {legacy_dir:?}: {e}; copying instead"
                );
                copy_missing_entries(&legacy_dir, data_dir)
            }
        }
    } else {
        copy_missing_entries(&legacy_dir, data_dir)
    };
    if copied {
        // The marker is written only after a complete copy so a partial copy
        // is retried on the next start. A failed marker write is not fatal:
        // the copy is idempotent, so the next start simply re-verifies it.
        if let Err(e) = std::fs::write(&migrated_marker, b"migrated\n") {
            eprintln!("openuu: could not write the migration marker {migrated_marker:?}: {e}");
        }
    }
    copied
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wiping_a_custom_account_does_not_touch_the_default_legacy_account() {
        let home = std::env::temp_dir().join(format!(
            "openuu-wipe-test-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let legacy = legacy_data_dir(&home);
        let custom = home.join("custom-account");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::create_dir_all(&custom).unwrap();
        std::fs::write(legacy.join(ACCOUNT_STATE_FILE), b"legacy").unwrap();
        std::fs::write(custom.join(ACCOUNT_STATE_FILE), b"custom").unwrap();

        wipe_account_files_for_home(&custom, Some(&home));
        assert!(!custom.join(ACCOUNT_STATE_FILE).exists());
        assert_eq!(
            std::fs::read(legacy.join(ACCOUNT_STATE_FILE)).unwrap(),
            b"legacy"
        );

        let default = default_data_dir_in(&home);
        std::fs::create_dir_all(&default).unwrap();
        std::fs::write(default.join(ACCOUNT_STATE_FILE), b"default").unwrap();
        wipe_account_files_for_home(&default, Some(&home));
        assert!(!default.join(ACCOUNT_STATE_FILE).exists());
        assert!(!legacy.join(ACCOUNT_STATE_FILE).exists());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn windows_data_dir_uses_the_user_profile_when_local_appdata_is_missing() {
        let profile = Some(std::ffi::OsString::from("profile"));
        assert_eq!(
            windows_data_dir(Some("local".into()), profile.clone()),
            Some(PathBuf::from("local/openuu"))
        );
        assert_eq!(
            windows_data_dir(Some("".into()), profile),
            Some(PathBuf::from("profile/AppData/Local/openuu"))
        );
        assert_eq!(windows_data_dir(None, None), None);
    }

    #[test]
    fn copy_missing_entries_skips_sockets_and_merges_subdirs() {
        let tmp = std::env::temp_dir().join(format!("openuu-mig-test-{}", std::process::id()));
        let src = tmp.join("src");
        let dst = tmp.join("dst");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("account_state.json"), b"{}").unwrap();
        std::fs::write(src.join("sub/inner.txt"), b"inner").unwrap();
        #[cfg(unix)]
        {
            // A Unix socket must be skipped without making the copy incomplete.
            let sock = src.join("hostd.sock");
            let _listener = std::os::unix::net::UnixListener::bind(sock).unwrap();
        }
        std::fs::create_dir_all(dst.join("sub")).unwrap();
        // Pre-existing entries win; missing ones are copied.
        std::fs::write(dst.join("sub/inner.txt"), b"existing").unwrap();

        assert!(copy_missing_entries(&src, &dst));
        let migrated_state = std::fs::read(dst.join("account_state.json")).unwrap();
        assert_eq!(migrated_state, b"{}");
        let kept_inner = std::fs::read(dst.join("sub/inner.txt")).unwrap();
        assert_eq!(kept_inner, b"existing");
        assert!(!dst.join("hostd.sock").exists());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn copy_missing_entries_completes_interrupted_subdir_copy() {
        let tmp = std::env::temp_dir().join(format!("openuu-mig-test2-{}", std::process::id()));
        let src = tmp.join("src");
        let dst = tmp.join("dst");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("sub/a.txt"), b"a").unwrap();
        std::fs::write(src.join("sub/b.txt"), b"b").unwrap();
        // Simulate the interrupted first run: sub exists in dst with only one file.
        std::fs::create_dir_all(dst.join("sub")).unwrap();
        std::fs::write(dst.join("sub/a.txt"), b"a").unwrap();

        assert!(copy_missing_entries(&src, &dst));
        assert_eq!(std::fs::read(dst.join("sub/b.txt")).unwrap(), b"b");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
