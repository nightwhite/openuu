//! Environment-variable compatibility shared by the openuu binaries.
//!
//! Every runtime variable was renamed `RSDESK_*` → `OPENUU_*` (and the signal
//! server's `RSDESK_SIGNAL_*` → `OPENUU_SERVER_*`). Deployments that have not
//! updated their configuration keep working because every read falls back to
//! the legacy name. A variable that is set but EMPTY is treated as unset when
//! falling back — that matches the shell/`${VAR:-fallback}` semantics the
//! deployment templates use, so an empty placeholder never shadows a populated
//! legacy value. If no legacy value exists either, the empty string is
//! preserved so an explicit `VAR=""` still means what it meant before the
//! rename.

/// The pre-rename name an `OPENUU_*` variable had, if any. `OPENUU_SERVER_*`
/// maps to `RSDESK_SIGNAL_*` (the pre-rename signal server's namespace),
/// everything else to `RSDESK_*`.
pub fn legacy_env_name(name: &str) -> Option<String> {
    name.strip_prefix("OPENUU_SERVER_")
        .map(|rest| format!("RSDESK_SIGNAL_{rest}"))
        .or_else(|| {
            name.strip_prefix("OPENUU_")
                .map(|rest| format!("RSDESK_{rest}"))
        })
}

fn non_empty_or_legacy(
    value: Option<std::ffi::OsString>,
    legacy: Option<&str>,
) -> Option<std::ffi::OsString> {
    match value {
        // The new name wins when it is set and non-empty.
        Some(v) if !v.is_empty() => Some(v),
        // Empty or unset: fall back to the legacy name when it carries a value.
        new => {
            let legacy_val = legacy.and_then(std::env::var_os);
            if legacy_val.as_ref().is_some_and(|v| !v.is_empty()) {
                legacy_val
            } else {
                new
            }
        }
    }
}

/// Read an `OPENUU_*` variable as an OS string, falling back to the legacy
/// `RSDESK_*` name. Empty values do not shadow a populated legacy variable.
pub fn env_var_os(name: &str) -> Option<std::ffi::OsString> {
    let legacy = legacy_env_name(name);
    non_empty_or_legacy(std::env::var_os(name), legacy.as_deref())
}

/// Read an `OPENUU_*` variable as UTF-8, falling back to the legacy name.
/// A non-UTF-8 value behaves like an unset one: the legacy name is tried next.
pub fn env_var(name: &str) -> Option<String> {
    env_var_os(name)
        .and_then(|v| v.into_string().ok())
        .or_else(|| {
            // Non-UTF-8 under the new name must not shadow the legacy value.
            legacy_env_name(name)
                .and_then(std::env::var_os)
                .filter(|v| !v.is_empty())
                .and_then(|v| v.into_string().ok())
        })
}

/// Parse a boolean-ish variable (`1`/`true`/`yes`) with the legacy fallback.
pub fn env_flag(name: &str) -> bool {
    matches!(
        env_var(name)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    )
}

/// Read a comma-separated variable with the legacy fallback, trimmed and
/// with empty entries dropped.
pub fn split_csv_env_compat(name: &str) -> Vec<String> {
    env_var(name)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // These tests mutate the process environment, so they exercise one variable
    // each and rely on unique names to stay independent.

    #[test]
    fn legacy_fallback_and_empty_shadowing() {
        let new = "OPENUU_TEST_ENVHELPER_A";
        let legacy = "RSDESK_TEST_ENVHELPER_A";
        // SAFETY: tests in this crate run in one process; use unique names.
        unsafe {
            std::env::remove_var(new);
            std::env::remove_var(legacy);
        }
        assert_eq!(env_var(new), None);

        unsafe { std::env::set_var(legacy, "legacy-value") };
        assert_eq!(env_var(new).as_deref(), Some("legacy-value"));

        // Empty new value must not shadow the populated legacy one.
        unsafe { std::env::set_var(new, "") };
        assert_eq!(env_var(new).as_deref(), Some("legacy-value"));

        // Non-empty new value wins.
        unsafe { std::env::set_var(new, "new-value") };
        assert_eq!(env_var(new).as_deref(), Some("new-value"));

        // Empty everywhere stays empty (explicit empty is preserved).
        unsafe {
            std::env::set_var(new, "");
            std::env::remove_var(legacy);
        }
        assert_eq!(env_var(new).as_deref(), Some(""));
        unsafe { std::env::remove_var(new) };
    }

    #[test]
    fn server_namespace_maps_to_signal() {
        assert_eq!(
            legacy_env_name("OPENUU_SERVER_BIND").as_deref(),
            Some("RSDESK_SIGNAL_BIND")
        );
        assert_eq!(
            legacy_env_name("OPENUU_DATA_DIR").as_deref(),
            Some("RSDESK_DATA_DIR")
        );
        assert_eq!(legacy_env_name("UNRELATED"), None);
    }
}
