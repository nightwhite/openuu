//! The application manifest: discovery results, stable shortcut identities and
//! running state. This module is platform independent and testable without a
//! Windows desktop.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Number of hex characters of the digest that make up an app id.
pub const APP_ID_LEN: usize = 16;

/// Source order for duplicate semantic entries. A per-user shortcut wins over
/// a public shortcut, which wins over an AppsFolder-only item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    User,
    AllUsers,
    AppsFolder,
}

/// What the bridge can launch, entirely from its local discovery results.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchSpec {
    /// Open the local `.lnk` through ShellExecuteEx. That lets Windows apply
    /// the stored arguments, working directory, show state and shell flags.
    Win32Shortcut {
        shortcut_path: PathBuf,
        target: PathBuf,
        arguments: String,
        working_directory: Option<PathBuf>,
        show_cmd: i32,
        link_flags: u32,
    },
    /// Activate a packaged application with its locally discovered AUMID and
    /// any arguments stored in its local Start Menu link.
    Uwp {
        app_user_model_id: String,
        arguments: String,
    },
}

/// One discovered Start Menu shortcut or AppsFolder item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawShortcut {
    pub name: String,
    pub scope: Scope,
    pub launch: LaunchSpec,
}

/// One application in the local launch manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppEntry {
    /// Stable, path-free identifier used by `launch_app`.
    pub app_id: String,
    pub name: String,
    /// Local-only launch data. It never crosses IPC.
    pub launch: LaunchSpec,
}

/// A running process. `path` and `app_user_model_id` may be absent when
/// Windows denies process information access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningProcess {
    pub path: Option<PathBuf>,
    pub app_user_model_id: Option<String>,
    pub base_name: String,
}

/// Normalised form of a Windows path: lower case, backslash separated.
pub fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('/', "\\").to_lowercase()
}

fn is_absolute_windows_path(path: &Path) -> bool {
    let normalized = path_key(path);
    normalized.starts_with("\\\\")
        || (normalized.as_bytes().get(1) == Some(&b':')
            && normalized.as_bytes().get(2) == Some(&b'\\'))
}

/// File name of a path, lower case, including for Windows paths in tests that
/// run on macOS or Linux.
pub fn base_name_key(path: &Path) -> String {
    let key = path_key(path);
    key.rsplit('\\').next().unwrap_or_default().to_string()
}

/// Returns true when `id` has the package-family/application form used by the
/// AppsFolder namespace. It is not a path or a command string.
pub fn is_valid_app_user_model_id(id: &str) -> bool {
    let Some((family, app)) = id.split_once('!') else {
        return false;
    };
    !family.is_empty()
        && !app.is_empty()
        && !app.contains('!')
        && id.len() <= 512
        && id
            .chars()
            .all(|c| !c.is_control() && !c.is_whitespace() && !matches!(c, '/' | '\\'))
}

/// Extracts the AUMID and optional app arguments from a locally discovered
/// AppsFolder Shell link argument string.
pub fn parse_apps_folder_launch_args(arguments: &str) -> Option<(String, String)> {
    let trimmed = arguments.trim();
    let (uri, activation_arguments) = if let Some(quoted) = trimmed.strip_prefix('"') {
        let end = quoted.find('"')?;
        (&quoted[..end], quoted[end + 1..].trim_start().to_string())
    } else {
        let end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
        (&trimmed[..end], trimmed[end..].trim_start().to_string())
    };

    let (namespace, app_user_model_id) = uri.split_once('\\')?;
    if !namespace.eq_ignore_ascii_case("shell:AppsFolder")
        || !is_valid_app_user_model_id(app_user_model_id)
    {
        return None;
    }
    Some((app_user_model_id.to_string(), activation_arguments))
}

/// Stable ID over launch semantics rather than just the executable. Win32
/// IDs include resolved target, shortcut arguments, working directory, show
/// state and shell-link flags. Packaged app IDs include the AUMID and local
/// activation arguments.
pub fn derive_app_id(launch: &LaunchSpec) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"openuu/windows-app/v2\0");
    match launch {
        LaunchSpec::Win32Shortcut {
            shortcut_path,
            target,
            arguments,
            working_directory,
            show_cmd,
            link_flags,
        } => {
            hasher.update([0]);
            hash_part(&mut hasher, path_key(target).as_bytes());
            hash_part(&mut hasher, arguments.as_bytes());
            if let Some(directory) = working_directory {
                hash_part(&mut hasher, path_key(directory).as_bytes());
                // A relative working directory is interpreted in the context
                // of the shortcut location, so include that local path too.
                if !is_absolute_windows_path(directory) {
                    hash_part(&mut hasher, path_key(shortcut_path).as_bytes());
                } else {
                    hash_part(&mut hasher, b"");
                }
            } else {
                hash_part(&mut hasher, b"");
                hash_part(&mut hasher, b"");
            }
            hash_part(&mut hasher, &show_cmd.to_le_bytes());
            hash_part(&mut hasher, &link_flags.to_le_bytes());
        }
        LaunchSpec::Uwp {
            app_user_model_id,
            arguments,
        } => {
            hasher.update([1]);
            hash_part(
                &mut hasher,
                app_user_model_id.to_ascii_lowercase().as_bytes(),
            );
            hash_part(&mut hasher, arguments.as_bytes());
        }
    }
    digest_id(hasher.finalize().as_slice())
}

fn hash_part(hasher: &mut Sha256, part: &[u8]) {
    hasher.update((part.len() as u64).to_le_bytes());
    hasher.update(part);
}

fn digest_id(digest: &[u8]) -> String {
    let mut hex = String::with_capacity(APP_ID_LEN);
    for byte in digest.iter().take(APP_ID_LEN / 2) {
        hex.push(HEX[(byte >> 4) as usize] as char);
        hex.push(HEX[(byte & 0x0f) as usize] as char);
    }
    hex
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Checks whether a discovered entry is a traditional launchable Win32 app
/// or a valid AppsFolder application. The remote controller never supplies
/// any of these values.
pub fn is_launchable(shortcut: &RawShortcut) -> bool {
    match &shortcut.launch {
        LaunchSpec::Win32Shortcut { target, .. } => {
            let path = path_key(target);
            let name = base_name_key(target);
            name.rsplit_once('.').is_some_and(|(_, ext)| ext == "exe")
                && name != "explorer.exe"
                && !path.contains("\\windowsapps\\")
        }
        LaunchSpec::Uwp {
            app_user_model_id, ..
        } => is_valid_app_user_model_id(app_user_model_id),
    }
}

/// Builds a deterministic manifest. Duplicate shortcut entries collapse only
/// when their actual launch semantics match; user-scope shortcuts take
/// precedence for equivalent entries.
pub fn build_manifest(raws: &[RawShortcut]) -> Vec<AppEntry> {
    let mut candidates: Vec<(Scope, String, String, &RawShortcut)> = raws
        .iter()
        .filter(|raw| is_launchable(raw))
        .map(|raw| {
            (
                raw.scope,
                raw.name.to_lowercase(),
                derive_app_id(&raw.launch),
                raw,
            )
        })
        .collect();
    candidates.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for (_, _, app_id, raw) in candidates {
        if seen.insert(app_id.clone()) {
            entries.push(AppEntry {
                app_id,
                name: raw.name.clone(),
                launch: raw.launch.clone(),
            });
        }
    }
    entries.sort_by(|a: &AppEntry, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.app_id.cmp(&b.app_id))
    });
    entries
}

/// Whether each manifest entry has a matching process. Packaged apps match by
/// AUMID; Win32 apps match by image path. Protected Win32 processes fall back
/// to executable name only when that name is unique in the manifest.
pub fn running_flags(entries: &[AppEntry], processes: &[RunningProcess]) -> Vec<bool> {
    let mut exact_paths = HashSet::new();
    let mut unavailable_paths = HashSet::new();
    let mut app_model_ids = HashSet::new();
    for process in processes {
        if let Some(path) = &process.path {
            exact_paths.insert(path_key(path));
        } else {
            unavailable_paths.insert(process.base_name.to_lowercase());
        }
        if let Some(id) = &process.app_user_model_id {
            app_model_ids.insert(id.to_ascii_lowercase());
        }
    }

    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for entry in entries {
        if let LaunchSpec::Win32Shortcut { target, .. } = &entry.launch {
            *name_counts.entry(base_name_key(target)).or_default() += 1;
        }
    }

    entries
        .iter()
        .map(|entry| match &entry.launch {
            LaunchSpec::Uwp {
                app_user_model_id, ..
            } => app_model_ids.contains(&app_user_model_id.to_ascii_lowercase()),
            LaunchSpec::Win32Shortcut { target, .. } => {
                if exact_paths.contains(&path_key(target)) {
                    return true;
                }
                let name = base_name_key(target);
                name_counts.get(&name).copied() == Some(1) && unavailable_paths.contains(&name)
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shortcut(name: &str, target: &str, args: &str, scope: Scope) -> RawShortcut {
        RawShortcut {
            name: name.to_string(),
            scope,
            launch: LaunchSpec::Win32Shortcut {
                shortcut_path: PathBuf::from(format!(r"C:\Start Menu\{name}.lnk")),
                target: PathBuf::from(target),
                arguments: args.to_string(),
                working_directory: None,
                show_cmd: 1,
                link_flags: 0,
            },
        }
    }

    fn uwp(name: &str, app_user_model_id: &str, scope: Scope) -> RawShortcut {
        RawShortcut {
            name: name.to_string(),
            scope,
            launch: LaunchSpec::Uwp {
                app_user_model_id: app_user_model_id.to_string(),
                arguments: String::new(),
            },
        }
    }

    #[test]
    fn app_id_is_stable_and_path_free() {
        let first = shortcut(
            "Example",
            r"C:\Program Files\Example\App.exe",
            "--profile=one",
            Scope::User,
        );
        let same = shortcut(
            "Renamed",
            r"c:\program files\example\app.exe",
            "--profile=one",
            Scope::AllUsers,
        );
        let id = derive_app_id(&first.launch);
        assert_eq!(id.len(), APP_ID_LEN);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(id, derive_app_id(&same.launch));
        assert!(!id.contains("program"));
        assert!(!id.contains("profile"));
    }

    #[test]
    fn shortcut_arguments_and_working_directory_distinguish_apps() {
        let mut first = shortcut(
            "Editor A",
            r"C:\Apps\editor.exe",
            "--profile=one",
            Scope::User,
        );
        let mut second = first.clone();
        if let LaunchSpec::Win32Shortcut { arguments, .. } = &mut second.launch {
            *arguments = "--profile=two".into();
        }
        let mut third = first.clone();
        if let LaunchSpec::Win32Shortcut {
            working_directory, ..
        } = &mut third.launch
        {
            *working_directory = Some(PathBuf::from(r"C:\Work\Two"));
        }
        let mut fourth = first.clone();
        if let LaunchSpec::Win32Shortcut { show_cmd, .. } = &mut fourth.launch {
            *show_cmd = 3;
        }
        let mut relative_a = first.clone();
        let mut relative_b = first.clone();
        for (shortcut, link_path) in [
            (&mut relative_a, r"C:\Start\A.lnk"),
            (&mut relative_b, r"C:\Start\B.lnk"),
        ] {
            if let LaunchSpec::Win32Shortcut {
                shortcut_path,
                working_directory,
                ..
            } = &mut shortcut.launch
            {
                *shortcut_path = PathBuf::from(link_path);
                *working_directory = Some(PathBuf::from("relative-work"));
            }
        }
        assert_ne!(derive_app_id(&first.launch), derive_app_id(&second.launch));
        assert_ne!(derive_app_id(&first.launch), derive_app_id(&third.launch));
        assert_ne!(derive_app_id(&first.launch), derive_app_id(&fourth.launch));
        assert_ne!(
            derive_app_id(&relative_a.launch),
            derive_app_id(&relative_b.launch)
        );
        assert_eq!(
            build_manifest(&[first.clone(), second.clone(), third.clone(), fourth.clone()]).len(),
            4
        );

        // Identical launch semantics still deduplicate, even if the shortcut
        // filename and source scope differ.
        first.name = "Alias".into();
        assert_eq!(build_manifest(&[first.clone(), first]).len(), 1);
    }

    #[test]
    fn manifest_deduplicates_and_sorts() {
        let raws = vec![
            shortcut("Notepad", r"C:\Windows\notepad.exe", "", Scope::User),
            shortcut(
                "notepad (x86)",
                r"C:\Windows\notepad.exe",
                "",
                Scope::AllUsers,
            ),
            shortcut("Calculator", r"C:\Windows\calc.exe", "", Scope::AllUsers),
        ];
        let manifest = build_manifest(&raws);
        assert_eq!(manifest.len(), 2);
        assert_eq!(manifest[0].name, "Calculator");
        assert_eq!(manifest[1].name, "Notepad");
    }

    #[test]
    fn valid_apps_folder_entries_are_included_and_ids_hide_aumids() {
        let app = uwp(
            "Calculator",
            "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App",
            Scope::AppsFolder,
        );
        assert!(is_launchable(&app));
        let id = derive_app_id(&app.launch);
        assert_eq!(id.len(), APP_ID_LEN);
        assert!(!id.contains("Microsoft"));
        assert!(!id.contains("Calculator"));
        assert_eq!(build_manifest(std::slice::from_ref(&app)).len(), 1);
        assert!(!is_valid_app_user_model_id(r"C:\Windows\calc.exe"));
        assert!(!is_valid_app_user_model_id("broken-aumid"));
    }

    #[test]
    fn apps_folder_shortcut_parser_preserves_local_activation_arguments() {
        let aumid = "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App";
        assert_eq!(
            parse_apps_folder_launch_args(&format!(r"shell:AppsFolder\{aumid}")),
            Some((aumid.into(), String::new()))
        );
        assert_eq!(
            parse_apps_folder_launch_args(&format!(r"shell:AppsFolder\{aumid} --profile work")),
            Some((aumid.into(), "--profile work".into()))
        );
        assert_eq!(
            parse_apps_folder_launch_args(&format!(r#""shell:AppsFolder\{aumid}" --profile work"#)),
            Some((aumid.into(), "--profile work".into()))
        );
        assert_eq!(parse_apps_folder_launch_args("shell:Settings"), None);
    }

    #[test]
    fn same_uwp_app_from_start_menu_and_apps_folder_deduplicates() {
        let app_id = "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App";
        let raws = vec![
            uwp("Windows Calculator", app_id, Scope::AppsFolder),
            uwp("Calculator", app_id, Scope::User),
        ];
        let manifest = build_manifest(&raws);
        assert_eq!(manifest.len(), 1);
        assert_eq!(manifest[0].name, "Calculator");
    }

    #[test]
    fn uwp_shortcut_arguments_are_part_of_app_identity() {
        let plain = uwp(
            "Calculator",
            "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App",
            Scope::AppsFolder,
        );
        let mut with_args = plain.clone();
        if let LaunchSpec::Uwp { arguments, .. } = &mut with_args.launch {
            *arguments = "--profile work".into();
        }
        assert_ne!(
            derive_app_id(&plain.launch),
            derive_app_id(&with_args.launch)
        );
        assert_eq!(build_manifest(&[plain, with_args]).len(), 2);
    }

    #[test]
    fn running_matches_win32_path_and_uwp_aumid() {
        let entries = build_manifest(&[
            shortcut("Notepad", r"C:\Windows\notepad.exe", "", Scope::User),
            uwp(
                "Calculator",
                "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App",
                Scope::AppsFolder,
            ),
        ]);
        let processes = vec![
            RunningProcess {
                path: Some(PathBuf::from(r"c:\windows\NOTEPAD.EXE")),
                app_user_model_id: None,
                base_name: "notepad.exe".into(),
            },
            RunningProcess {
                path: None,
                app_user_model_id: Some("microsoft.windowscalculator_8wekyb3d8bbwe!app".into()),
                base_name: "calculator.exe".into(),
            },
        ];
        let flags = running_flags(&entries, &processes);
        let notepad = entries
            .iter()
            .position(|entry| entry.name == "Notepad")
            .unwrap();
        let calculator = entries
            .iter()
            .position(|entry| entry.name == "Calculator")
            .unwrap();
        assert!(flags[notepad]);
        assert!(flags[calculator]);
    }

    #[test]
    fn non_exe_and_windowsapps_targets_are_rejected() {
        assert!(!is_launchable(&shortcut(
            "Services",
            r"C:\Windows\services.msc",
            "",
            Scope::User
        )));
        assert!(!is_launchable(&shortcut(
            "Photos",
            r"C:\Program Files\WindowsApps\Photos.exe",
            "",
            Scope::User
        )));
        assert!(!is_launchable(&shortcut(
            "Explorer",
            r"C:\Windows\explorer.exe",
            "",
            Scope::User
        )));
    }
}
