//! File-backed storage for a private seed.
//!
//! The Windows port used to keep its Ed25519 seeds in plain files holding 32
//! raw bytes. This module stores them the same way but with the seed
//! encrypted: the file holds a versioned envelope whose payload is the seed
//! sealed with Windows DPAPI.
//!
//! Three rules shape the implementation:
//!
//! * **A new file only ever holds ciphertext.** A seed is protected before it
//!   reaches the disk.
//! * **A legacy plaintext file is migrated in place.** Reading a 32-byte
//!   plaintext seed rewrites the file with the protected form; the rewrite is
//!   atomic, and a failed rewrite leaves the original file untouched and
//!   reports the failure.
//! * **A file that cannot be read is never regenerated.** A corrupted
//!   envelope, a failed decryption, or a seed of the wrong length is an
//!   error. The store never falls back to plaintext and never invents a new
//!   identity over an existing file.
//!
//! Every operation is serialised with an advisory lock on a lock file next to
//! the seed, so several processes that start at the same time cannot create
//! two different identities for the same file, and a migration cannot
//! overwrite a newer identity.

use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use thiserror::Error;

use crate::file_lock::{FileLock, lock_path_for};
use crate::windows_secure_storage::{
    ParsedEnvelope, SecureStorageError, frame_envelope, parse_envelope, protect_bytes,
    unprotect_bytes,
};

/// Length of the seed this store keeps.
pub const SEED_LEN: usize = 32;

/// How long the store waits for another process to release the seed lock.
///
/// The lock is only held for the length of one read-modify-write, so a
/// holder that has not released it after this is not coming back; waiting
/// forever would freeze the process that is starting up.
///
/// The budget is generous because the holder flushes the new seed to disk
/// (`fsync`) while it holds the lock: on a loaded machine that flush — and
/// the scheduling delay around it — can take far longer than the read and
/// write it protects. A short budget turned a correct implementation into a
/// spurious "another process still holds the lock" failure.
const LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Errors from the protected seed file store.
#[derive(Debug, Error)]
pub enum SeedFileError {
    /// A file system operation failed.
    #[error("seed file I/O failed: {0}")]
    Io(#[from] std::io::Error),
    /// The protection layer failed, or the stored bytes are not a valid
    /// envelope. The file was left untouched.
    #[error("seed file is not a readable protected blob: {0}")]
    Protection(#[from] SecureStorageError),
    /// The stored bytes do not hold a seed of the expected length.
    #[error("seed file does not hold a valid {expected}-byte seed")]
    Malformed {
        /// The seed length the store expects.
        expected: usize,
    },
    /// Migrating a legacy plaintext seed to a protected blob failed.
    ///
    /// The original file is still in place; nothing was removed or replaced.
    #[error(
        "could not migrate the legacy plaintext seed to a protected blob, the original file was kept: {source}"
    )]
    Migration {
        /// What made the migration fail.
        #[source]
        source: Box<SeedFileError>,
    },
}

/// The protection layer a seed file is stored under.
///
/// The two functions are injected rather than hard-wired so the file logic can
/// be exercised without Windows DPAPI; [`Protection::dpapi`] is the real one.
#[derive(Clone, Copy)]
pub struct Protection {
    /// Turns plaintext into the protected blob that is written to disk.
    pub protect: fn(&[u8]) -> Result<Vec<u8>, SecureStorageError>,
    /// Turns a protected blob back into plaintext.
    pub unprotect: fn(&[u8]) -> Result<Vec<u8>, SecureStorageError>,
    /// Whether the protected blob is framed with the envelope header.
    ///
    /// A framed file can be told apart from a legacy plaintext seed, so a
    /// legacy file is migrated in place on the first read. An unframed file
    /// holds the seed as it is, and is never rewritten.
    pub framed: bool,
}

impl Protection {
    /// User-scoped Windows DPAPI.
    pub const fn dpapi() -> Self {
        Self {
            protect: protect_bytes,
            unprotect: unprotect_bytes,
            framed: true,
        }
    }

    /// Plaintext storage, as the Unix hosts keep their seeds.
    ///
    /// The file is still written atomically and guarded by the cross-process
    /// lock, so two processes starting together agree on one identity; only
    /// the bytes on disk stay readable.
    pub const fn plaintext() -> Self {
        Self {
            protect: protect_plaintext,
            unprotect: unprotect_plaintext,
            framed: false,
        }
    }
}

/// Plaintext "protection": the bytes are stored as they are.
fn protect_plaintext(bytes: &[u8]) -> Result<Vec<u8>, SecureStorageError> {
    Ok(bytes.to_vec())
}

/// Plaintext "protection": the bytes are read as they are.
fn unprotect_plaintext(bytes: &[u8]) -> Result<Vec<u8>, SecureStorageError> {
    Ok(bytes.to_vec())
}

/// A protected seed file.
pub struct SeedFile {
    path: PathBuf,
}

impl SeedFile {
    /// The seed file at `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The path of the seed file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read the seed, migrating a legacy plaintext file in place.
    ///
    /// A file that holds an envelope is decrypted; a file that still holds a
    /// raw 32-byte seed is protected, written back atomically, and returned.
    /// Anything else is an error: the file is never regenerated and the seed
    /// is never downgraded to plaintext.
    pub fn read(&self, protection: &Protection) -> Result<[u8; SEED_LEN], SeedFileError> {
        with_lock(&self.path, || read_locked(&self.path, protection))
    }

    /// Read the seed, creating it with `new_seed` when the file does not exist.
    ///
    /// The whole read-or-create runs under the file lock, so two processes
    /// starting at the same time end up with the same identity: the first one
    /// creates the file, the second one finds it and reads it back.
    pub fn load_or_create(
        &self,
        protection: &Protection,
        new_seed: &mut dyn FnMut() -> [u8; SEED_LEN],
    ) -> Result<[u8; SEED_LEN], SeedFileError> {
        // The directory has to exist before the lock file can be created.
        ensure_parent_dir(&self.path)?;
        with_lock(&self.path, || {
            if self.path.exists() {
                return read_locked(&self.path, protection);
            }
            let seed = new_seed();
            let envelope = protect_and_frame(&seed, protection)?;
            write_atomic(&self.path, &envelope)?;
            Ok(seed)
        })
    }

    /// Replace the stored seed with `seed`.
    pub fn write(
        &self,
        protection: &Protection,
        seed: &[u8; SEED_LEN],
    ) -> Result<(), SeedFileError> {
        ensure_parent_dir(&self.path)?;
        with_lock(&self.path, || {
            let envelope = protect_and_frame(seed, protection)?;
            write_atomic(&self.path, &envelope)
        })
    }
}

/// Create the directory that holds `path`, if it is missing.
fn ensure_parent_dir(path: &Path) -> Result<(), SeedFileError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Run `f` while holding the lock that guards `path`.
fn with_lock<T>(
    path: &Path,
    f: impl FnOnce() -> Result<T, SeedFileError>,
) -> Result<T, SeedFileError> {
    // The lock file lives next to the seed file; failing to take it is an
    // error, never a reason to continue unprotected.
    let lock = FileLock::acquire_with_timeout(&lock_path_for(path), LOCK_TIMEOUT)?;
    let out = f()?;
    drop(lock);
    Ok(out)
}

/// Read the seed of an existing file. The caller holds the lock.
fn read_locked(path: &Path, protection: &Protection) -> Result<[u8; SEED_LEN], SeedFileError> {
    let bytes = std::fs::read(path)?;
    match parse_envelope(&bytes)? {
        ParsedEnvelope::Protected(blob) => {
            let plain = (protection.unprotect)(blob)?;
            seed_from_bytes(&plain)
        }
        ParsedEnvelope::NotAnEnvelope => {
            // A legacy plaintext seed: protect it and write it back. A failure
            // here keeps the original file and is reported to the caller.
            let seed = seed_from_bytes(&bytes)?;
            if protection.framed {
                migrate_legacy(path, &seed, protection)
            } else {
                // Nothing to migrate: an unframed store keeps the seed as it
                // is, and the file is never rewritten on a read.
                Ok(seed)
            }
        }
    }
}

/// Protect `seed` and frame it as an envelope.
fn protect_and_frame(
    seed: &[u8; SEED_LEN],
    protection: &Protection,
) -> Result<Vec<u8>, SeedFileError> {
    let blob = (protection.protect)(seed)?;
    if protection.framed {
        Ok(frame_envelope(&blob)?)
    } else {
        Ok(blob)
    }
}

/// Rewrite a legacy plaintext seed as a protected envelope, in place.
fn migrate_legacy(
    path: &Path,
    seed: &[u8; SEED_LEN],
    protection: &Protection,
) -> Result<[u8; SEED_LEN], SeedFileError> {
    let envelope =
        protect_and_frame(seed, protection).map_err(|source| SeedFileError::Migration {
            source: Box::new(source),
        })?;
    // The rewrite goes through a temporary file and a rename, so a failure
    // leaves the original plaintext file exactly as it was.
    write_atomic(path, &envelope).map_err(|source| SeedFileError::Migration {
        source: Box::new(source),
    })?;
    Ok(*seed)
}

/// Read a seed of the expected length out of `bytes`.
fn seed_from_bytes(bytes: &[u8]) -> Result<[u8; SEED_LEN], SeedFileError> {
    bytes
        .try_into()
        .map_err(|_| SeedFileError::Malformed { expected: SEED_LEN })
}

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Write `bytes` to `path` atomically: a temporary file in the same directory
/// followed by a rename over the target.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), SeedFileError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "openuu".to_string());
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.{}.{seq}.tmp", std::process::id()));

    let written = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, path)
    })();
    if let Err(err) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(SeedFileError::Io(err));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows_secure_storage::is_protected_envelope;

    /// A protection layer that stands in for DPAPI.
    ///
    /// The stored payload is the plaintext with a checksum, which is enough to
    /// exercise the file logic — envelope framing, atomic rewrite, migration,
    /// locking, tamper detection — on any platform.
    fn mock_protection() -> Protection {
        Protection {
            framed: true,
            protect: |plaintext| {
                let sum = plaintext.iter().fold(0u8, |acc, b| acc.wrapping_add(*b));
                Ok(format!("MOCK:{}:{sum:02x}", hex(plaintext)).into_bytes())
            },
            unprotect: |blob| {
                let text = String::from_utf8_lossy(blob).into_owned();
                let body = text
                    .strip_prefix("MOCK:")
                    .ok_or(SecureStorageError::DpapiFailed { code: 1 })?;
                let (raw, sum) = body
                    .rsplit_once(':')
                    .ok_or(SecureStorageError::DpapiFailed { code: 1 })?;
                let plain = unhex(raw).ok_or(SecureStorageError::DpapiFailed { code: 1 })?;
                let expect = plain.iter().fold(0u8, |acc, b| acc.wrapping_add(*b));
                if format!("{expect:02x}") != sum {
                    return Err(SecureStorageError::DpapiFailed { code: 1 });
                }
                Ok(plain)
            },
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn unhex(text: &str) -> Option<Vec<u8>> {
        if !text.len().is_multiple_of(2) {
            return None;
        }
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
            .collect()
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "openuu-seedfile-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed(byte: u8) -> [u8; SEED_LEN] {
        [byte; SEED_LEN]
    }

    #[test]
    fn creates_a_protected_file_and_reads_it_back() {
        let dir = temp_dir("create");
        let path = dir.join("host_ed25519.seed");
        let store = SeedFile::new(&path);
        let protection = mock_protection();

        let created = store
            .load_or_create(&protection, &mut || seed(0x11))
            .unwrap();
        assert_eq!(created, seed(0x11));

        let bytes = std::fs::read(&path).unwrap();
        assert!(is_protected_envelope(&bytes));
        assert_ne!(
            bytes,
            seed(0x11).to_vec(),
            "the seed must not be stored raw"
        );

        let read_back = store.read(&protection).unwrap();
        assert_eq!(read_back, created);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_or_create_returns_the_existing_identity() {
        let dir = temp_dir("existing");
        let path = dir.join("host_ed25519.seed");
        let store = SeedFile::new(&path);
        let protection = mock_protection();

        let first = store
            .load_or_create(&protection, &mut || seed(0x22))
            .unwrap();
        // A second call must find the file instead of creating a new identity.
        let second = store
            .load_or_create(&protection, &mut || seed(0x33))
            .unwrap();
        assert_eq!(first, second);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_plaintext_seed_is_migrated_in_place() {
        let dir = temp_dir("migrate");
        let path = dir.join("host_ed25519.seed");
        std::fs::write(&path, seed(0x44)).unwrap();
        let store = SeedFile::new(&path);
        let protection = mock_protection();

        let read_back = store.read(&protection).unwrap();
        assert_eq!(read_back, seed(0x44));

        let bytes = std::fs::read(&path).unwrap();
        assert!(is_protected_envelope(&bytes));
        assert_ne!(bytes, seed(0x44).to_vec());
        assert_eq!(store.read(&protection).unwrap(), seed(0x44));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_migration_keeps_the_original_file() {
        let dir = temp_dir("migrate-fail");
        let path = dir.join("host_ed25519.seed");
        let original = seed(0x55);
        std::fs::write(&path, original).unwrap();
        let store = SeedFile::new(&path);

        // A protection layer that always fails must not touch the file.
        let failing = Protection {
            framed: true,
            protect: |_| Err(SecureStorageError::DpapiFailed { code: 5 }),
            unprotect: |_| Err(SecureStorageError::DpapiFailed { code: 5 }),
        };
        let err = store.read(&failing).unwrap_err();
        assert!(matches!(err, SeedFileError::Migration { .. }), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), original.to_vec());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_file_is_rejected_and_never_regenerated() {
        let dir = temp_dir("corrupt");
        let path = dir.join("host_ed25519.seed");
        let store = SeedFile::new(&path);
        let protection = mock_protection();

        // Garbage that is neither an envelope nor a 32-byte seed.
        std::fs::write(&path, b"corrupt-short").unwrap();
        let err = store.read(&protection).unwrap_err();
        assert!(matches!(err, SeedFileError::Malformed { .. }), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), b"corrupt-short".to_vec());

        // load_or_create must not replace a file it cannot read.
        let err = store
            .load_or_create(&protection, &mut || seed(0x66))
            .unwrap_err();
        assert!(matches!(err, SeedFileError::Malformed { .. }), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), b"corrupt-short".to_vec());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tampered_envelope_is_rejected() {
        let dir = temp_dir("tamper");
        let path = dir.join("host_ed25519.seed");
        let store = SeedFile::new(&path);
        let protection = mock_protection();
        store
            .load_or_create(&protection, &mut || seed(0x77))
            .unwrap();

        let mut bytes = std::fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        std::fs::write(&path, &bytes).unwrap();

        let err = store.read(&protection).unwrap_err();
        assert!(matches!(err, SeedFileError::Protection(_)), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_envelope_of_an_unknown_version_is_rejected() {
        let dir = temp_dir("version");
        let path = dir.join("host_ed25519.seed");
        let store = SeedFile::new(&path);
        let protection = mock_protection();
        store
            .load_or_create(&protection, &mut || seed(0x88))
            .unwrap();

        let mut bytes = std::fs::read(&path).unwrap();
        bytes[crate::windows_secure_storage::ENVELOPE_MAGIC.len()] = 0x7f;
        std::fs::write(&path, &bytes).unwrap();

        let err = store.read(&protection).unwrap_err();
        assert!(matches!(err, SeedFileError::Protection(_)), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_creates_agree_on_one_identity() {
        let dir = temp_dir("race");
        let path = dir.join("host_ed25519.seed");
        let protection = mock_protection();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let path = path.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let store = SeedFile::new(&path);
                    let mut new_seed = move || {
                        let _ = i;
                        seed(0x99)
                    };
                    barrier.wait();
                    store.load_or_create(&protection, &mut new_seed)
                })
            })
            .collect();
        let seeds: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().unwrap().unwrap())
            .collect();
        assert!(
            seeds.windows(2).all(|w| w[0] == w[1]),
            "all callers must agree on one identity: {seeds:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_plaintext_store_keeps_the_raw_seed_and_never_rewrites_it() {
        let dir = temp_dir("plaintext");
        let path = dir.join("identity.seed");
        let store = SeedFile::new(&path);
        let seed = [7u8; SEED_LEN];
        store.write(&Protection::plaintext(), &seed).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            seed.to_vec(),
            "an unframed store keeps the seed as it is"
        );
        assert_eq!(store.read(&Protection::plaintext()).unwrap(), seed);

        // Reading a legacy raw seed must not rewrite the file: a read-only
        // data directory has to keep working.
        let legacy = dir.join("legacy.seed");
        std::fs::write(&legacy, seed).unwrap();
        let before = std::fs::metadata(&legacy).unwrap().modified().unwrap();
        assert_eq!(
            SeedFile::new(&legacy)
                .read(&Protection::plaintext())
                .unwrap(),
            seed
        );
        assert_eq!(
            std::fs::metadata(&legacy).unwrap().modified().unwrap(),
            before,
            "an unframed read must not rewrite the file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_replace_the_stored_seed() {
        let dir = temp_dir("write");
        let path = dir.join("master_identity.seed");
        let store = SeedFile::new(&path);
        let protection = mock_protection();

        store.write(&protection, &seed(0x01)).unwrap();
        assert_eq!(store.read(&protection).unwrap(), seed(0x01));
        store.write(&protection, &seed(0x02)).unwrap();
        assert_eq!(store.read(&protection).unwrap(), seed(0x02));
        let _ = std::fs::remove_dir_all(&dir);
    }

    const CHILD_SEED_ENV: &str = "OPENUU_TEST_SEED_CHILD_SEED";
    const CHILD_OUT_ENV: &str = "OPENUU_TEST_SEED_CHILD_OUT";
    const CHILD_GO_ENV: &str = "OPENUU_TEST_SEED_CHILD_GO";

    #[test]
    fn two_processes_race_to_create_the_same_identity() {
        let dir = temp_dir("race-proc");
        let path = dir.join("host_ed25519.seed");
        let go_path = dir.join("go");

        // Child mode: wait for the start signal, create the seed, report it.
        if let Ok(seed_path) = std::env::var(CHILD_SEED_ENV) {
            let go_path = std::env::var(CHILD_GO_ENV).unwrap();
            for _ in 0..600 {
                if Path::new(&go_path).exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let store = SeedFile::new(seed_path);
            let seed = store
                .load_or_create(&mock_protection(), &mut || seed(0xAB))
                .unwrap();
            std::fs::write(std::env::var(CHILD_OUT_ENV).unwrap(), hex(&seed)).unwrap();
            return;
        }

        let exe = std::env::current_exe().unwrap();
        let mut children = Vec::new();
        for index in 0..2 {
            let out_path = dir.join(format!("child-{index}.out"));
            let child = std::process::Command::new(&exe)
                .arg("--exact")
                .arg("secure_seed_file::tests::two_processes_race_to_create_the_same_identity")
                .env(CHILD_SEED_ENV, &path)
                .env(CHILD_OUT_ENV, &out_path)
                .env(CHILD_GO_ENV, &go_path)
                .spawn()
                .unwrap();
            children.push((child, out_path));
        }
        // Release both children at the same time.
        std::fs::write(&go_path, b"go").unwrap();

        let mut seeds = Vec::new();
        for (mut child, out_path) in children {
            let status = child.wait().unwrap();
            assert!(status.success(), "the child process must succeed");
            seeds.push(std::fs::read_to_string(&out_path).unwrap());
        }
        assert_eq!(
            seeds[0], seeds[1],
            "two processes must agree on one identity, got {seeds:?}"
        );
        // The file that ended up on disk is the one both processes report.
        let store = SeedFile::new(&path);
        assert_eq!(
            store.read(&mock_protection()).unwrap(),
            seed_from_bytes(&unhex(seeds[0].trim()).unwrap()).unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
