//! Settle a conflict (SPEC 9.8). Keep deletes the losing copy, and the
//! engine then carries the winner across: in `two-way-safe` mode a
//! deletion on one side against a change on the other resolves for the
//! change.

use std::fs;
use std::io;
use std::path::Path;

use deck_proto::text::clean_line;
use serde::Serialize;

use crate::SyncError;
use crate::engine::{Conflict, Side};

/// The longest relative path acted on.
const MAX_REL: usize = 4096;
/// The longest path shown in an error.
const MAX_SHOWN: usize = 300;

/// The copy to delete so the other one wins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Removal {
    /// The side that holds the losing copy.
    pub side: Side,
    /// Relative to that side's sync root, with `/` between parts.
    pub rel_path: String,
}

/// What to delete so that `keep` wins `conflict`. The losing copy is on
/// the other side. Refused when the conflict names the root itself or a
/// path that is not a plain relative path.
pub fn resolve(conflict: &Conflict, keep: Side) -> Result<Removal, SyncError> {
    let rel_path = conflict.root.as_deref().ok_or_else(|| SyncError::BadPath {
        path: conflict.path.clone(),
        reason: "the path is too long to act on",
    })?;
    check_rel(rel_path)?;
    Ok(Removal {
        side: keep.other(),
        rel_path: rel_path.to_owned(),
    })
}

/// Delete `rel_path` inside `root`: a file, a link (never what it points
/// to) or a whole folder tree, whose links are removed and never followed.
///
/// Refused: absolute paths, empty, `.` or `..` parts, and a link anywhere
/// on the way from `root` (each folder is checked with `symlink_metadata`),
/// so nothing outside `root` is ever touched. `Ok(false)` when there is
/// nothing to delete. The host can use the same function for the host's
/// copy.
pub fn remove_on_laptop(root: &Path, rel_path: &str) -> Result<bool, SyncError> {
    check_rel(rel_path)?;
    let meta = fs::metadata(root).map_err(|e| SyncError::io(root, e))?;
    if !meta.is_dir() {
        return Err(SyncError::NotDir(root.to_path_buf()));
    }
    let mut at = root.to_path_buf();
    let mut parts = rel_path.split('/').peekable();
    while let Some(part) = parts.next() {
        at.push(part);
        let meta = match fs::symlink_metadata(&at) {
            Ok(meta) => meta,
            Err(e) if is_gone(&e) => return Ok(false),
            Err(e) => return Err(SyncError::io(&at, e)),
        };
        if parts.peek().is_none() {
            let removed = if meta.is_dir() {
                // `remove_dir_all` removes links inside the tree and never
                // follows them.
                fs::remove_dir_all(&at)
            } else {
                fs::remove_file(&at)
            };
            return match removed {
                Ok(()) => Ok(true),
                Err(e) if is_gone(&e) => Ok(false),
                Err(e) => Err(SyncError::io(&at, e)),
            };
        }
        if meta.file_type().is_symlink() {
            return Err(bad_rel(rel_path, "a folder on its way is a link"));
        }
        if !meta.is_dir() {
            return Ok(false);
        }
    }
    Ok(false)
}

/// A relative path: not empty, not absolute, no empty, `.` or `..` parts.
fn check_rel(rel_path: &str) -> Result<(), SyncError> {
    if rel_path.is_empty() {
        return Err(bad_rel(rel_path, "the sync root itself cannot be removed"));
    }
    if rel_path.len() > MAX_REL || rel_path.contains('\0') {
        return Err(bad_rel(rel_path, "the path is too long or holds a NUL"));
    }
    if rel_path.starts_with('/') {
        return Err(bad_rel(rel_path, "the path is absolute"));
    }
    if rel_path
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(bad_rel(rel_path, "the path holds an empty, . or .. part"));
    }
    Ok(())
}

fn bad_rel(rel_path: &str, reason: &'static str) -> SyncError {
    SyncError::BadPath {
        path: clean_line(rel_path, MAX_SHOWN),
        reason,
    }
}

fn is_gone(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn conflict(root: &str) -> Conflict {
        Conflict {
            path: root.to_owned(),
            root: Some(root.to_owned()),
        }
    }

    #[test]
    fn keep_names_the_other_side() {
        assert_eq!(
            resolve(&conflict("src/app.ts"), Side::Alpha).unwrap(),
            Removal {
                side: Side::Beta,
                rel_path: "src/app.ts".to_owned()
            }
        );
        assert_eq!(
            resolve(&conflict("src/app.ts"), Side::Beta).unwrap().side,
            Side::Alpha
        );
        for bad in ["", "/etc/passwd", "../x", "a/../../x", "a//b", "./a"] {
            assert!(
                resolve(&conflict(bad), Side::Alpha).is_err(),
                "{bad:?} must be refused"
            );
        }
        let long = Conflict {
            path: "x…".to_owned(),
            root: None,
        };
        assert!(resolve(&long, Side::Alpha).is_err());
    }

    #[test]
    fn removes_files_links_and_trees_inside_the_root() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("keep.txt"), "mine\n").unwrap();
        let root = tempfile::tempdir().unwrap();
        let r = root.path();
        fs::create_dir_all(r.join("a/b")).unwrap();
        fs::write(r.join("a/b/f.txt"), "x").unwrap();
        fs::write(r.join("top.txt"), "x").unwrap();
        // Links inside a removed tree, and a link as the target, go without
        // touching what they point to.
        symlink(outside.path(), r.join("a/b/out")).unwrap();
        symlink(outside.path().join("keep.txt"), r.join("link.txt")).unwrap();

        assert!(remove_on_laptop(r, "top.txt").unwrap());
        assert!(!r.join("top.txt").exists());
        assert!(remove_on_laptop(r, "link.txt").unwrap());
        assert!(fs::symlink_metadata(r.join("link.txt")).is_err());
        assert!(remove_on_laptop(r, "a").unwrap());
        assert!(!r.join("a").exists());
        assert_eq!(
            fs::read_to_string(outside.path().join("keep.txt")).unwrap(),
            "mine\n"
        );
        assert!(!remove_on_laptop(r, "a/b/f.txt").unwrap());
        assert!(!remove_on_laptop(r, "never/there").unwrap());
    }

    #[test]
    fn a_link_on_the_way_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir(outside.path().join("d")).unwrap();
        fs::write(outside.path().join("d/victim.txt"), "mine\n").unwrap();
        let root = tempfile::tempdir().unwrap();
        symlink(outside.path(), root.path().join("via")).unwrap();

        let err = remove_on_laptop(root.path(), "via/d/victim.txt").unwrap_err();
        assert!(matches!(err, SyncError::BadPath { .. }), "{err}");
        assert!(remove_on_laptop(root.path(), "via/d").is_err());
        for bad in ["/etc/hosts", "../x", "", "a/./b"] {
            assert!(remove_on_laptop(root.path(), bad).is_err(), "{bad:?}");
        }
        assert!(outside.path().join("d/victim.txt").is_file());
    }
}
