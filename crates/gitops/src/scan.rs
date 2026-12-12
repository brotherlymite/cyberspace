//! The repo list (SPEC 10.1): folders with `.git` under the scan roots.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::thread;

use deck_proto::text::clean_line;
use serde::Serialize;

use crate::repo::symbolic_head;
use crate::run::{GitCmd, first_line};

/// Folders under the home folder that often hold repos, in this order.
const ROOT_NAMES: [&str; 8] = [
    "code",
    "src",
    "dev",
    "projects",
    "Projects",
    "Developer",
    "Desktop",
    "Documents",
];

/// Folders the walk never enters, besides hidden ones.
const SKIPPED: [&str; 3] = ["node_modules", "target", "vendor"];

/// The most bytes read from a `HEAD` or `.git` file.
const MAX_SMALL_FILE: u64 = 4096;

/// Longest name, branch or origin URL kept for display.
const MAX_SHOWN: usize = 300;

/// Most threads that read repo details at once.
const MAX_WORKERS: usize = 8;

/// One repo found by [`scan_repos`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepoInfo {
    /// The repo folder (the main checkout, or a linked worktree).
    pub path: PathBuf,
    /// The folder name, cleaned for display.
    pub name: String,
    /// The checked-out branch; `None` when `HEAD` is detached.
    pub branch: Option<String>,
    /// The URL of the `origin` remote, without any user or password part.
    pub origin: Option<String>,
    /// When `HEAD` last changed, in Unix seconds.
    pub modified: i64,
}

/// The scan roots that exist under `home`: `~/code`, `~/src`, `~/dev`,
/// `~/projects`, `~/Projects`, `~/Developer`, `~/Desktop`, `~/Documents`.
/// Names match the folder exactly, so a case-insensitive disk gives each
/// folder once, with its real name. Two names for one folder count once.
pub fn default_roots(home: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(home) else {
        return Vec::new();
    };
    let present: HashSet<_> = entries.flatten().map(|e| e.file_name()).collect();
    let mut seen = HashSet::new();
    ROOT_NAMES
        .iter()
        .filter(|name| present.contains(OsStr::new(name)))
        .map(|name| home.join(name))
        .filter(|path| {
            fs::metadata(path).is_ok_and(|m| m.is_dir() && seen.insert((m.dev(), m.ino())))
        })
        .collect()
}

/// Finds repos under `roots`, most recent first.
///
/// A root is depth 0 and its child folders depth 1; the walk goes no deeper
/// than `max_depth`. It never enters a repo once found (a `.git` folder or
/// file), a hidden folder, `node_modules`, `target` or `vendor`, and never
/// follows a symbolic link below a root. A repo reached twice (overlapping
/// roots) is listed once.
pub fn scan_repos(roots: &[PathBuf], max_depth: usize) -> Vec<RepoInfo> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        // The root itself may be a link: the user picked it.
        if fs::metadata(root).is_ok_and(|m| m.is_dir()) {
            walk(root, 0, max_depth, &mut found, &mut seen);
        }
    }
    let mut repos = repo_details(&found);
    repos.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    repos
}

fn walk(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    found: &mut Vec<PathBuf>,
    seen: &mut HashSet<(u64, u64)>,
) {
    if has_git_marker(dir) {
        if fs::metadata(dir).is_ok_and(|m| seen.insert((m.dev(), m.ino()))) {
            found.push(dir.to_owned());
        }
        return;
    }
    if depth >= max_depth {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        // `file_type` does not follow links, so a link is never a folder here.
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        if skipped(&name) {
            continue;
        }
        walk(&entry.path(), depth + 1, max_depth, found, seen);
    }
}

fn has_git_marker(dir: &Path) -> bool {
    fs::symlink_metadata(dir.join(".git")).is_ok_and(|m| m.is_dir() || m.is_file())
}

fn skipped(name: &OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    bytes.starts_with(b".") || SKIPPED.iter().any(|s| s.as_bytes() == bytes)
}

/// Reads the details of each repo, a few repos at a time.
fn repo_details(found: &[PathBuf]) -> Vec<RepoInfo> {
    if found.is_empty() {
        return Vec::new();
    }
    let workers = thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(1, MAX_WORKERS);
    let chunk = found.len().div_ceil(workers);
    thread::scope(|s| {
        let handles: Vec<_> = found
            .chunks(chunk)
            .map(|part| {
                s.spawn(move || part.iter().filter_map(|p| repo_info(p)).collect::<Vec<_>>())
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| {
                h.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    })
}

/// The details of one repo, or `None` when its `HEAD` cannot be found
/// (a broken worktree link, for one).
fn repo_info(path: &Path) -> Option<RepoInfo> {
    let git_dir = git_dir(path)?;
    let head_path = git_dir.join("HEAD");
    let modified = fs::metadata(&head_path)
        .ok()
        .filter(|m| m.is_file())?
        .mtime();
    let head = read_small(&head_path)?;
    let branch = match head_file_branch(&head) {
        Some(branch) => branch,
        None => symbolic_head(path).ok().flatten(),
    };
    let origin = GitCmd::new(path, "config")
        .args(["--get", "remote.origin.url"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| first_line(&out.stdout))
        .map(|url| clean_line(&without_userinfo(&url), MAX_SHOWN));
    let name = path
        .file_name()
        .map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy());
    Some(RepoInfo {
        path: path.to_owned(),
        name: clean_line(&name, MAX_SHOWN),
        branch: branch.map(|b| clean_line(&b, MAX_SHOWN)),
        origin,
        modified,
    })
}

/// The git folder of a repo: `.git` itself, or the folder a `.git` file
/// (a linked worktree) points to.
fn git_dir(repo: &Path) -> Option<PathBuf> {
    let marker = repo.join(".git");
    let meta = fs::symlink_metadata(&marker).ok()?;
    if meta.is_dir() {
        return Some(marker);
    }
    let text = read_small(&marker)?;
    let target = text.lines().next()?.strip_prefix("gitdir: ")?.trim_end();
    if target.is_empty() {
        return None;
    }
    Some(repo.join(target))
}

fn read_small(path: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(MAX_SMALL_FILE)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The branch a `HEAD` file names: `Some(Some(branch))`, or `Some(None)`
/// when it holds a commit id (detached). `None` when the file does not
/// tell; the reftable format keeps a dummy `HEAD`, so git is asked then.
fn head_file_branch(text: &str) -> Option<Option<String>> {
    let text = text.trim_end();
    match text.strip_prefix("ref: refs/heads/") {
        Some(".invalid") | Some("") => None,
        Some(branch) => Some(Some(branch.to_owned())),
        None if is_object_id(text) => Some(None),
        None => None,
    }
}

fn is_object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A remote URL without its user and password part, which can hold a
/// token: `https://user:token@host/r.git` becomes `https://host/r.git`.
fn without_userinfo(url: &str) -> String {
    if let Some(at_scheme) = url.find("://") {
        let (scheme, rest) = url.split_at(at_scheme + 3);
        let authority = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        if let Some(at) = rest[..authority].rfind('@') {
            return format!("{scheme}{}", &rest[at + 1..]);
        }
    }
    url.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn userinfo_is_removed_from_urls() {
        assert_eq!(
            without_userinfo("https://me:ghp_secret@github.com/o/r.git"),
            "https://github.com/o/r.git"
        );
        assert_eq!(
            without_userinfo("https://ghp_token@github.com/o/r"),
            "https://github.com/o/r"
        );
        assert_eq!(
            without_userinfo("git@github.com:o/r.git"),
            "git@github.com:o/r.git"
        );
        assert_eq!(
            without_userinfo("https://host/path/a@b"),
            "https://host/path/a@b"
        );
    }

    #[test]
    fn head_file_names_the_branch() {
        assert_eq!(
            head_file_branch("ref: refs/heads/cd/fix\n"),
            Some(Some("cd/fix".to_owned()))
        );
        assert_eq!(
            head_file_branch("0123456789abcdef0123456789abcdef01234567\n"),
            Some(None)
        );
        assert_eq!(head_file_branch("ref: refs/heads/.invalid\n"), None);
        assert_eq!(head_file_branch("garbage"), None);
    }

    #[test]
    fn hidden_and_build_folders_are_skipped() {
        for name in [
            ".git",
            ".venv",
            ".cache",
            "node_modules",
            "target",
            "vendor",
        ] {
            assert!(skipped(OsStr::new(name)), "{name}");
        }
        for name in ["app", "targets", "src"] {
            assert!(!skipped(OsStr::new(name)), "{name}");
        }
    }
}
