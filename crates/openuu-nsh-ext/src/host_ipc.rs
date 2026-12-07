use std::io::{BufRead as _, BufReader, Write as _};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use serde_json::Value;

pub fn default_data_dir() -> PathBuf {
    // Fall back to the pre-rename variable so a deployment that has not updated
    // its configuration keeps using the same data directory.
    let dir = if let Some(dir) = openuu_core::env::env_var_os("OPENUU_DATA_DIR") {
        PathBuf::from(dir)
    } else if let Some(home) = std::env::var_os("HOME") {
        openuu_core::migration::default_data_dir_in(&PathBuf::from(home))
    } else {
        PathBuf::from("./openuu-data")
    };
    // The nsh extension is the component that actually reads the controller's
    // account_state.json and seeds, so it cannot wait for openuu-hostd to
    // perform the migration — a controller-only install never runs the
    // daemon. The migration is one-time behind a marker and idempotent, so
    // running it here on every resolution is cheap.
    openuu_core::migration::migrate_legacy_data_dir(&dir);
    dir
}

#[cfg(unix)]
pub fn call_hostd_in_dir(data_dir: &Path, op: Value) -> Result<String, String> {
    let sock_path = data_dir.join("hostd.sock");
    let mut stream = UnixStream::connect(&sock_path)
        .map_err(|e| format!("host daemon unavailable at {}: {e}", sock_path.display()))?;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .map_err(|e| e.to_string())?;
    let mut line = serde_json::to_string(&op).map_err(|e| e.to_string())?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|e| e.to_string())?;

    let mut reader = BufReader::new(stream);
    let mut reply = String::new();
    reader.read_line(&mut reply).map_err(|e| e.to_string())?;
    let trimmed = reply.trim();
    if trimmed.is_empty() {
        return Err("empty hostd response".into());
    }
    Ok(trimmed.to_string())
}

#[cfg(not(unix))]
pub fn call_hostd_in_dir(_data_dir: &Path, _op: Value) -> Result<String, String> {
    Err("host daemon UNIX socket is only available on macOS/Unix hosts".into())
}

#[cfg(unix)]
pub fn is_hostd_listening_in_dir(data_dir: &Path) -> bool {
    UnixStream::connect(data_dir.join("hostd.sock")).is_ok()
}

#[cfg(not(unix))]
pub fn is_hostd_listening_in_dir(_data_dir: &Path) -> bool {
    false
}

pub fn call_hostd(op: Value) -> Result<String, String> {
    call_hostd_in_dir(&default_data_dir(), op)
}
