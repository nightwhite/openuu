//! Start Menu scanning helpers. The directory walk is platform independent so
//! it can be exercised on macOS and Linux with a temporary directory.

use std::path::{Path, PathBuf};

/// Collects every `.lnk` file below `dir`, recursively.
///
/// The result is sorted by path so that the discovery order does not depend
/// on the file system order. Unreadable directories are skipped instead of
/// aborting the whole scan.
pub fn collect_shortcut_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            // `file_type` does not follow sym links, so a symlinked directory
            // can not create a loop.
            collect_shortcut_files(&path, out);
        } else if file_type.is_file() && is_shortcut(&path) {
            out.push(path);
        }
    }
    out.sort();
}

/// Parses discovered shortcuts independently. A single malformed `.lnk` is
/// counted and skipped; it does not hide later valid entries.
pub fn scan_shortcuts<T>(
    dir: &Path,
    mut parse: impl FnMut(&Path) -> Result<Option<T>, String>,
) -> (Vec<T>, usize) {
    let mut files = Vec::new();
    collect_shortcut_files(dir, &mut files);
    let mut parsed = Vec::new();
    let mut skipped = 0;
    for path in files {
        match parse(&path) {
            Ok(Some(item)) => parsed.push(item),
            Ok(None) => {}
            Err(_) => skipped += 1,
        }
    }
    (parsed, skipped)
}

/// Checks the Start Menu root itself before scanning. The scanner may skip an
/// unreadable nested folder, but an unavailable root must be surfaced to IPC.
pub fn check_readable_root(dir: &Path) -> std::io::Result<()> {
    std::fs::read_dir(dir).map(drop)
}

/// True when the path has the `.lnk` extension (case insensitive).
pub fn is_shortcut(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("lnk"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_nested_shortcuts_only() {
        let root = std::env::temp_dir().join(format!("openuu-lnk-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let nested = root.join("Programs").join("Tools");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(root.join("Programs").join("A.lnk"), b"x").unwrap();
        std::fs::write(nested.join("B.LNK"), b"x").unwrap();
        std::fs::write(nested.join("notes.txt"), b"x").unwrap();

        let mut found = Vec::new();
        collect_shortcut_files(&root, &mut found);
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|p| is_shortcut(p)));
        assert!(found[0] < found[1], "the scan order must be deterministic");

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn missing_start_menu_root_is_reported() {
        let parent = std::env::temp_dir().join(format!(
            "openuu-root-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&parent).unwrap();
        assert!(check_readable_root(&parent.join("missing")).is_err());
        assert!(check_readable_root(&parent).is_ok());
        std::fs::remove_dir_all(&parent).unwrap();
    }

    #[test]
    fn one_corrupt_shortcut_does_not_abort_the_scan() {
        let root = std::env::temp_dir().join(format!(
            "openuu-lnk-corrupt-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("A-corrupt.lnk"), b"corrupt").unwrap();
        std::fs::write(root.join("B-valid.lnk"), b"valid").unwrap();

        let (found, skipped) = scan_shortcuts(&root, |path| {
            match std::fs::read(path)
                .map_err(|err| err.to_string())?
                .as_slice()
            {
                b"valid" => Ok(Some(
                    path.file_stem().unwrap().to_string_lossy().into_owned(),
                )),
                _ => Err("malformed link".to_string()),
            }
        });
        assert_eq!(skipped, 1);
        assert_eq!(found, vec!["B-valid"]);

        std::fs::remove_dir_all(&root).unwrap();
    }
}
