//! Shared naming for the local host-control endpoint.

use std::path::Path;

use sha2::{Digest, Sha256};

/// Derives the same Windows pipe name in hostd and its local client.
pub fn windows_control_pipe_name(data_dir: &Path) -> String {
    let path = std::fs::canonicalize(data_dir).unwrap_or_else(|_| {
        std::path::absolute(data_dir).unwrap_or_else(|_| data_dir.to_path_buf())
    });
    let normalized = strip_verbatim_prefix(&path.to_string_lossy());
    let normalized = normalized.trim_end_matches(['/', '\\']);
    let normalized = if normalized.is_empty() {
        "/"
    } else {
        normalized
    };
    let digest = Sha256::digest(normalized.to_lowercase().as_bytes());
    format!(r"\\.\pipe\openuu-hostd-{}", hex::encode(&digest[..16]))
}

fn strip_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r#"\\?\UNC\"#) {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r#"\\?\"#) {
        rest.to_string()
    } else {
        path.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_name_is_stable_for_the_same_directory() {
        let cwd = std::env::current_dir().unwrap();
        let name = windows_control_pipe_name(&cwd);
        assert_eq!(name, windows_control_pipe_name(Path::new(".")));
        assert!(name.starts_with(r"\\.\pipe\openuu-hostd-"));
        assert_ne!(name, windows_control_pipe_name(&cwd.join("other")));
    }

    #[test]
    fn removes_windows_verbatim_prefix_without_losing_unc_roots() {
        assert_eq!(
            strip_verbatim_prefix(r"\\?\C:\Users\alice\openuu"),
            r"C:\Users\alice\openuu"
        );
        assert_eq!(
            strip_verbatim_prefix(r"\\?\UNC\server\share\openuu"),
            r"\\server\share\openuu"
        );
        assert_eq!(
            strip_verbatim_prefix(r"C:\Users\alice\openuu"),
            r"C:\Users\alice\openuu"
        );
    }
}
