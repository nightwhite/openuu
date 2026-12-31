//! What a clip is made of on the wire, and writing it down without stepping outside the directory
//! it is meant for.

use super::{Clip, MAX_FILE_BYTES, MAX_REP_BYTES};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Copied folders with more in them than this are not sent.
const MAX_ENTRIES: usize = 20_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Relative, with `/` between its parts.
    pub path: String,
    pub kind: Kind,
    #[serde(default)]
    pub size: u64,
    /// See [`quarantine`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quarantine: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A form of text or picture, of this uniform type.
    Rep(String),
    Dir,
    File {
        #[serde(default)]
        exec: bool,
    },
    /// A symbolic link to a path below its own directory.
    Link(String),
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0} bytes are more than is synced")]
    TooBig(u64),
    #[error("not a clip that can be written: {0}")]
    Invalid(String),
    #[error("a file changed while it was copied")]
    Changed,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// What tells a file apart: where it is, how big it is and when it was last written. A file that
/// has another stamp than the one it was listed with is not the file that was listed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Stamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    size: u64,
    modified: Option<SystemTime>,
}

impl Stamp {
    pub(super) fn of(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
            size: meta.len(),
            modified: meta.modified().ok(),
        }
    }
}

/// The file that the contents of an entry are read from, and its stamp when it was listed.
#[derive(Debug, Clone)]
pub(super) struct Source {
    pub path: PathBuf,
    pub stamp: Stamp,
}

/// The entries of `clip`, each with the file its contents come from.
pub(super) fn list(clip: &Clip) -> Result<Vec<(Entry, Option<Source>)>, Error> {
    let mut out = Vec::new();
    for (index, rep) in clip.reps.iter().enumerate() {
        let meta = std::fs::metadata(&rep.path)?;
        let entry = Entry {
            path: index.to_string(),
            kind: Kind::Rep(rep.uti.clone()),
            size: meta.len(),
            quarantine: None,
        };
        let source = Source {
            path: rep.path.clone(),
            stamp: Stamp::of(&meta),
        };
        out.push((entry, Some(source)));
    }
    let mut taken = HashSet::new();
    for file in &clip.files {
        let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
            return Err(Error::Invalid(format!("no name to copy {file:?} by")));
        };
        walk(file, unused(&mut taken, name), &mut out)?;
    }
    check(
        &out.iter()
            .map(|(entry, _)| entry.clone())
            .collect::<Vec<_>>(),
    )?;
    Ok(out)
}

/// `name`, or with a number after it if a file copied along with it has that name.
fn unused(taken: &mut HashSet<String>, name: &str) -> String {
    let mut free = name.to_string();
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
        _ => (name, String::new()),
    };
    let mut n = 1;
    while !taken.insert(free.clone()) {
        n += 1;
        free = format!("{stem} {n}{extension}");
    }
    free
}

fn walk(from: &Path, path: String, out: &mut Vec<(Entry, Option<Source>)>) -> Result<(), Error> {
    if out.len() >= MAX_ENTRIES {
        return Err(Error::Invalid("too many files".into()));
    }
    let meta = std::fs::symlink_metadata(from)?;
    if meta.is_dir() {
        let entry = Entry {
            path: path.clone(),
            kind: Kind::Dir,
            size: 0,
            quarantine: quarantine(from),
        };
        out.push((entry, None));
        let mut names: Vec<_> = std::fs::read_dir(from)?.collect::<Result<_, _>>()?;
        names.sort_by_key(|e| e.file_name());
        for child in names {
            let Some(name) = child.file_name().to_str().map(str::to_string) else {
                let path = child.path();
                return Err(Error::Invalid(format!("no name to copy {path:?} by")));
            };
            walk(&child.path(), format!("{path}/{name}"), out)?;
        }
    } else if meta.is_file() {
        let kind = Kind::File {
            exec: executable(&meta),
        };
        let entry = Entry {
            path,
            kind,
            size: meta.len(),
            quarantine: quarantine(from),
        };
        let source = Source {
            path: from.to_path_buf(),
            stamp: Stamp::of(&meta),
        };
        out.push((entry, Some(source)));
    } else if meta.is_symlink()
        && let Ok(target) = std::fs::read_link(from)
        && let Some(target) = target.to_str()
        && inside(target)
    {
        let kind = Kind::Link(target.into());
        out.push((
            Entry {
                path,
                kind,
                size: 0,
                quarantine: None,
            },
            None,
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn executable(_: &std::fs::Metadata) -> bool {
    false
}

/// A relative path that only goes down: it cannot leave the directory it is read from, however
/// links on its way lead, as long as they too only go down.
fn inside(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\0')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != ".." && part.len() <= 255)
}

/// Whether `entries` from the other side can be written down as they are.
pub(super) fn check(entries: &[Entry]) -> Result<(), Error> {
    let invalid =
        |why: &str, entry: &Entry| Err(Error::Invalid(format!("{why}: {:?}", entry.path)));
    if entries.len() > MAX_ENTRIES {
        return Err(Error::Invalid("too many files".into()));
    }
    let mut kinds = HashMap::new();
    let (mut files, mut reps) = (0u64, 0u64);
    for entry in entries {
        if !inside(&entry.path) {
            return invalid("leads elsewhere", entry);
        }
        if matches!(&entry.kind, Kind::Link(target) if !inside(target)) {
            return invalid("links elsewhere", entry);
        }
        if kinds.insert(entry.path.as_str(), &entry.kind).is_some() {
            return invalid("named twice", entry);
        }
        match entry.kind {
            Kind::Rep(_) => reps = reps.saturating_add(entry.size),
            _ => files = files.saturating_add(entry.size),
        }
    }
    // Everything inside a directory goes into a directory: never through a link or a file.
    for entry in entries {
        let mut parent = entry.path.as_str();
        while let Some((above, _)) = parent.rsplit_once('/') {
            if kinds.get(above) != Some(&&Kind::Dir) {
                return invalid("not in a directory", entry);
            }
            parent = above;
        }
    }
    if files > MAX_FILE_BYTES {
        return Err(Error::TooBig(files));
    }
    if reps > MAX_REP_BYTES {
        return Err(Error::TooBig(reps));
    }
    Ok(())
}

/// The mark macOS puts on what was downloaded, which its Gatekeeper goes by. It travels with a
/// copy, so that one is checked over there as it would be here.
#[cfg(target_os = "macos")]
mod mark {
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    const NAME: &CStr = c"com.apple.quarantine";
    /// The mark itself, not that of what a link leads to.
    const NOFOLLOW: c_int = 1;

    unsafe extern "C" {
        fn getxattr(
            path: *const c_char,
            name: *const c_char,
            value: *mut c_void,
            size: usize,
            position: u32,
            options: c_int,
        ) -> isize;
        fn setxattr(
            path: *const c_char,
            name: *const c_char,
            value: *const c_void,
            size: usize,
            position: u32,
            options: c_int,
        ) -> c_int;
    }

    pub fn get(path: &Path) -> Option<String> {
        let path = CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut value = [0u8; 256];
        // SAFETY: both strings end with a NUL, and the buffer is as long as it is said to be.
        let length = unsafe {
            getxattr(
                path.as_ptr(),
                NAME.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
                0,
                NOFOLLOW,
            )
        };
        let value = value.get(..usize::try_from(length).ok()?)?;
        String::from_utf8(value.to_vec()).ok()
    }

    pub fn set(path: &Path, value: &str) -> std::io::Result<()> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: both strings end with a NUL, and the value is as long as it is said to be.
        let status = unsafe {
            setxattr(
                path.as_ptr(),
                NAME.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                NOFOLLOW,
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) use mark::{get as quarantine, set as set_quarantine};

#[cfg(not(target_os = "macos"))]
pub(super) fn quarantine(_: &Path) -> Option<String> {
    None
}

#[cfg(not(target_os = "macos"))]
pub(super) fn set_quarantine(_: &Path, _: &str) -> std::io::Result<()> {
    Ok(())
}

/// Where the entry at `path`, which has passed [`check`], goes below `root`.
pub(super) fn below(root: &Path, path: &str) -> PathBuf {
    path.split('/')
        .fold(root.to_path_buf(), |at, part| at.join(part))
}

/// Creates `path`, and what is missing above it, for its owner alone to read.
#[cfg(unix)]
pub(super) fn make_private(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

#[cfg(not(unix))]
pub(super) fn make_private(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}

/// Makes the existing directory `path` readable by its owner alone.
#[cfg(unix)]
pub(super) fn restrict(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
pub(super) fn restrict(_: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::Rep;
    use super::*;

    /// A directory of the test's own, gone with it.
    pub struct Scratch(pub PathBuf);
    impl Scratch {
        pub fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("openuu-clip-{:016x}", rand::random::<u64>()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn entry(path: &str, kind: Kind, size: u64) -> Entry {
        Entry {
            path: path.into(),
            kind,
            size,
            quarantine: None,
        }
    }

    fn file() -> Kind {
        Kind::File { exec: false }
    }

    #[cfg(unix)]
    #[test]
    fn a_copied_folder_lists_what_is_in_it_and_no_link_that_leads_out() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let from = Scratch::new();
        let folder = from.0.join("app");
        std::fs::create_dir_all(folder.join("bin")).unwrap();
        std::fs::write(folder.join("bin/run"), "12345").unwrap();
        std::fs::set_permissions(
            folder.join("bin/run"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        symlink("bin/run", folder.join("go")).unwrap();
        symlink("../elsewhere", folder.join("out")).unwrap();
        symlink("/etc/hosts", folder.join("hosts")).unwrap();
        std::fs::write(from.0.join("note.txt"), "hi").unwrap();

        let clip = Clip {
            files: vec![folder, from.0.join("note.txt")],
            ..Clip::default()
        };
        let mut entries: Vec<Entry> = list(&clip).unwrap().into_iter().map(|(e, _)| e).collect();
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(
            entries,
            [
                entry("app", Kind::Dir, 0),
                entry("app/bin", Kind::Dir, 0),
                entry("app/bin/run", Kind::File { exec: true }, 5),
                entry("app/go", Kind::Link("bin/run".into()), 0),
                entry("note.txt", file(), 2),
            ]
        );
        check(&entries).unwrap();
    }

    /// Only Linux lets such a name be made.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_that_is_not_text_is_not_left_out_unsaid() {
        use std::os::unix::ffi::OsStrExt;
        let from = Scratch::new();
        let folder = from.0.join("old");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(
            folder.join(std::ffi::OsStr::from_bytes(b"caf\xe9.txt")),
            "x",
        )
        .unwrap();
        let files = vec![folder];
        let listed = list(&Clip {
            files,
            ..Clip::default()
        });
        assert!(matches!(listed, Err(Error::Invalid(_))), "{listed:?}");
    }

    #[test]
    fn two_copies_of_one_name_keep_both_and_reps_are_numbered() {
        let from = Scratch::new();
        for dir in ["a", "b"] {
            std::fs::create_dir(from.0.join(dir)).unwrap();
            std::fs::write(from.0.join(dir).join("x.txt"), dir).unwrap();
        }
        let files = vec![from.0.join("a/x.txt"), from.0.join("b/x.txt")];
        let names: Vec<String> = list(&Clip {
            files,
            ..Clip::default()
        })
        .unwrap()
        .into_iter()
        .map(|(e, _)| e.path)
        .collect();
        assert_eq!(names, ["x.txt", "x 2.txt"]);

        let reps = vec![Rep {
            uti: "public.utf8-plain-text".into(),
            path: from.0.join("a/x.txt"),
        }];
        let listed = list(&Clip {
            reps,
            ..Clip::default()
        })
        .unwrap();
        assert_eq!(
            listed[0].0,
            entry("0", Kind::Rep("public.utf8-plain-text".into()), 1)
        );
    }

    #[test]
    fn nothing_is_written_outside_its_directory() {
        let fine = [
            entry("a", Kind::Dir, 0),
            entry("a/b", file(), 1),
            entry("a/l", Kind::Link("b".into()), 0),
        ];
        check(&fine).unwrap();
        for path in [
            "..",
            "../x",
            "a/../../x",
            "/etc/x",
            "a//b",
            "a/./b",
            "",
            "a\0b",
        ] {
            assert!(check(&[entry(path, file(), 1)]).is_err(), "{path:?}");
        }
        for target in ["..", "../x", "x/../../y", "/etc/hosts", ""] {
            assert!(
                check(&[entry("l", Kind::Link(target.into()), 0)]).is_err(),
                "{target:?}"
            );
        }
        // Writing through a link would follow it.
        let through = [
            entry("l", Kind::Link("d".into()), 0),
            entry("l/x", file(), 1),
        ];
        assert!(check(&through).is_err());
        assert!(check(&[entry("a", file(), 1), entry("a", file(), 1)]).is_err());
        assert!(check(&[entry("a", file(), 1), entry("a/b", file(), 1)]).is_err());
        assert!(matches!(
            check(&[entry("big", file(), MAX_FILE_BYTES + 1)]),
            Err(Error::TooBig(_))
        ));
        assert!(matches!(
            check(&[entry(
                "0",
                Kind::Rep("public.png".into()),
                MAX_REP_BYTES + 1
            )]),
            Err(Error::TooBig(_))
        ));
    }
}
