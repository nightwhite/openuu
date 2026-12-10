#[cfg(unix)]
use std::io::{BufRead as _, BufReader, Write as _};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use serde_json::Value;

pub fn default_data_dir() -> PathBuf {
    let dir = openuu_core::migration::default_data_dir();
    // The nsh extension is the component that actually reads the controller's
    // account_state.json and seeds, so it cannot wait for openuu-hostd to
    // perform the migration — a controller-only install never runs the
    // daemon. The migration is one-time behind a marker and idempotent, so
    // running it here on every resolution is cheap.
    openuu_core::migration::migrate_legacy_data_dir(&dir);
    dir
}

// ---------------------------------------------------------------------------
// Windows control endpoint: derived by the shared crate
// (openuu_core::host_ipc::windows_control_pipe_name) so the client and the
// daemon call the identical function and cannot drift.
// ---------------------------------------------------------------------------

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

/// Round-trip timeout, matching the Unix client's 3s read timeout.
#[cfg(windows)]
const HOSTD_IPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// CreateFileW's ERROR_PIPE_BUSY: every pipe instance is busy waiting for its
/// current client. Inlined (the value is a frozen Win32 contract).
#[cfg(windows)]
const ERROR_PIPE_BUSY: i32 = 231;

/// Zeroed byte-storage backed by u64 words: `Vec<u8>` guarantees only
/// 1-byte alignment, but these buffers are dereferenced as TOKEN_USER or
/// handed to FFI functions that treat them as aligned structs.
#[cfg(any(windows, test))]
fn zeroed_aligned_bytes(len: usize) -> Vec<u64> {
    vec![0u64; len.div_ceil(std::mem::size_of::<u64>())]
}

/// Reads a token's user SID into an aligned heap buffer, returning the
/// backing storage (which must outlive any use of the SID) plus the PSID.
#[cfg(windows)]
fn token_user_sid(
    htoken: windows_sys::Win32::Foundation::HANDLE,
) -> Option<(Vec<u64>, windows_sys::Win32::Security::PSID)> {
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_USER, TokenUser};
    // SAFETY: the token handle is live for the call, and the buffer is
    // allocated with the alignment `TOKEN_USER` needs.
    unsafe {
        let mut len = 0u32;
        // Size query; fails with ERROR_INSUFFICIENT_BUFFER by design.
        let _ = GetTokenInformation(htoken, TokenUser, std::ptr::null_mut(), 0, &mut len);
        if len == 0 {
            return None;
        }
        let mut buf = zeroed_aligned_bytes(len as usize);
        if GetTokenInformation(
            htoken,
            TokenUser,
            buf.as_mut_ptr() as *mut std::ffi::c_void,
            len,
            &mut len,
        ) == 0
        {
            return None;
        }
        let sid = (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid;
        if sid.is_null() {
            return None;
        }
        Some((buf, sid))
    }
}

/// True exactly when the pipe's SERVER process runs as the same user as this
/// client process. The pipe namespace is global and the endpoint name is
/// predictable, so a foreign local user can squat the name before the real
/// daemon starts (the daemon fails loudly, the squatter keeps serving with a
/// permissive DACL): unlike Unix, where the data directory's 0700 ownership
/// already excludes squatters, no Windows client may write a control request
/// before the server owner is verified. Fail-closed on every error.
#[cfg(windows)]
fn pipe_server_runs_as_current_user(pipe: std::os::windows::io::RawHandle) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{EqualSid, TOKEN_QUERY};
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: the pipe handle is live for the call, and every handle the
    // block opens is closed before it returns.
    unsafe {
        let mut pid = 0u32;
        if GetNamedPipeServerProcessId(pipe, &mut pid) == 0 {
            return false;
        }
        let hproc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if hproc.is_null() {
            return false;
        }
        let result = (|| {
            let mut stoken: windows_sys::Win32::Foundation::HANDLE = std::ptr::null_mut();
            let mut otoken: windows_sys::Win32::Foundation::HANDLE = std::ptr::null_mut();
            if OpenProcessToken(hproc, TOKEN_QUERY, &mut stoken) == 0 {
                return false;
            }
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut otoken) == 0 {
                CloseHandle(stoken);
                return false;
            }
            let ok = match (token_user_sid(stoken), token_user_sid(otoken)) {
                (Some((_server_buf, ssid)), Some((_own_buf, osid))) => EqualSid(ssid, osid) != 0,
                _ => false,
            };
            CloseHandle(stoken);
            CloseHandle(otoken);
            ok
        })();
        CloseHandle(hproc);
        result
    }
}

#[cfg(windows)]
pub fn call_hostd_in_dir(data_dir: &Path, op: Value) -> Result<String, String> {
    let endpoint = openuu_core::host_ipc::windows_control_pipe_name(data_dir);
    // Run the async pipe client on a dedicated OS thread bridged into the
    // extension's shared runtime: call_hostd_in_dir must stay synchronous and
    // callable from any thread (module futures are polled from foreign
    // executors, sometimes from inside a runtime — spawning a plain OS thread
    // is the only bridge that panics nowhere), while tokio's timer gives the
    // round trip a hard 3s cap, matching the Unix read timeout exactly.
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                crate::client::block_on_future(
                    async move { windows_roundtrip(&endpoint, op).await },
                )
            })
            .join()
            .map_err(|_| "hostd IPC worker thread panicked".to_string())?
    })
}

#[cfg(windows)]
async fn windows_roundtrip(endpoint: &str, op: Value) -> Result<String, String> {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::windows::named_pipe::ClientOptions;

    tokio::time::timeout(HOSTD_IPC_TIMEOUT, async {
        // A just-created server instance is consumed by whichever client opens
        // it; when every instance is mid-accept CreateFileW reports
        // ERROR_PIPE_BUSY and a bounded retry grabs the next one. The outer
        // timeout caps the whole round trip.
        let mut pipe = loop {
            match ClientOptions::new().open(endpoint) {
                Ok(pipe) => break pipe,
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                Err(e) => return Err(format!("host daemon unavailable at {endpoint}: {e}")),
            }
        };

        // Verify the pipe's server process belongs to the current user
        // BEFORE the first byte is written: the global pipe namespace plus
        // a predictable endpoint name lets a foreign local user squat the
        // name (the honest daemon then refuses to start, so only the squatter
        // ever answers). Without this check the client would hand control
        // requests to the impersonator. Fail-closed like the Unix data dir's
        // 0700 ownership — never fall back to trusting the pipe.
        use std::os::windows::io::AsRawHandle as _;
        if !pipe_server_runs_as_current_user(pipe.as_raw_handle()) {
            return Err(format!(
                "control pipe at {endpoint} is not owned by a same-user daemon; \
                 refusing to send the control request"
            ));
        }

        let mut line = serde_json::to_string(&op).map_err(|e| e.to_string())?;
        line.push('\n');
        pipe.write_all(line.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        pipe.flush().await.map_err(|e| e.to_string())?;

        // Read exactly one newline-terminated reply, like the Unix client's
        // read_line: the first '\n' wins, and an EOF without one still yields
        // the unterminated tail (trimmed, empty-checked) instead of hanging.
        let mut acc: Vec<u8> = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = pipe.read(&mut buf).await.map_err(|e| e.to_string())?;
            if n == 0 {
                let reply = String::from_utf8_lossy(&acc).trim().to_string();
                if reply.is_empty() {
                    return Err("empty hostd response".into());
                }
                return Ok(reply);
            }
            acc.extend_from_slice(&buf[..n]);
            if let Some(nl) = acc.iter().position(|&b| b == b'\n') {
                let reply = String::from_utf8_lossy(&acc[..nl]).trim().to_string();
                if reply.is_empty() {
                    return Err("empty hostd response".into());
                }
                return Ok(reply);
            }
        }
    })
    .await
    .map_err(|_| format!("host daemon at {endpoint} did not answer within 3s"))?
}

#[cfg(unix)]
pub fn is_hostd_listening_in_dir(data_dir: &Path) -> bool {
    UnixStream::connect(data_dir.join("hostd.sock")).is_ok()
}

#[cfg(windows)]
pub fn is_hostd_listening_in_dir(data_dir: &Path) -> bool {
    // "Listening" means: an openable pipe whose server process is verified to
    // run as the current user. ERROR_PIPE_BUSY alone proves nothing (a foreign
    // squatter's busy pipe would otherwise count as "hostd"), and
    // ERROR_ACCESS_DENIED from a foreign DACL is just as untrustworthy.
    // The busy window after each accept is microseconds, but retry briefly so
    // the probe doesn't flap.
    use std::os::windows::io::AsRawHandle as _;

    let endpoint = openuu_core::host_ipc::windows_control_pipe_name(data_dir);
    for _ in 0..10 {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&endpoint)
        {
            Ok(probe) => return pipe_server_runs_as_current_user(probe.as_raw_handle()),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(_) => return false,
        }
    }
    false
}

#[cfg(not(any(unix, windows)))]
pub fn call_hostd_in_dir(_data_dir: &Path, _op: Value) -> Result<String, String> {
    Err("host daemon IPC is only available on Unix or Windows hosts".into())
}

#[cfg(not(any(unix, windows)))]
pub fn is_hostd_listening_in_dir(_data_dir: &Path) -> bool {
    false
}

pub fn call_hostd(op: Value) -> Result<String, String> {
    call_hostd_in_dir(&default_data_dir(), op)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffi_buffers_are_aligned_for_struct_dereference() {
        for len in [1usize, 7, 8, 9, 40, 512] {
            let buf = zeroed_aligned_bytes(len);
            assert_eq!(buf.as_ptr() as usize % 8, 0);
            assert!(buf.len() * 8 >= len);
        }
    }
}
