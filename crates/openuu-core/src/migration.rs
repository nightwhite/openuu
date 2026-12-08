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
pub fn wipe_account_files_in(dir: &Path) {
    for name in [ACCOUNT_STATE_FILE, MASTER_SEED_FILE, CONTROLLER_SEED_FILE] {
        let p = dir.join(name);
        if p.exists() {
            if name.ends_with(".seed") {
                let _ = std::fs::write(&p, [0u8; 32]);
            }
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Wipe account files from the current data dir AND the legacy pre-rename dir.
/// The legacy copy is only wiped when it exists and a migration marker is
/// present or the directory is the genuine pre-rename layout — i.e. whenever
/// the user actually migrated from it; a never-migrated fresh install has no
/// legacy directory at all.
pub fn wipe_account_files_everywhere(data_dir: &Path) {
    wipe_account_files_in(data_dir);
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        let legacy = legacy_data_dir(&home);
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
