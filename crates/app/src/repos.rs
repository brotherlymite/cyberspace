//! Laptop folder access and repo status (SPEC 10, 19).

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use deck_gitops::{Git, RepoInfo, WorktreeInfo};
use deck_proto::text::clean_line;
use serde::Serialize;

use crate::places::{check_repo, has_git};

/// Branches the deck makes for new worktrees start with this.
pub(crate) const BRANCH_PREFIX: &str = "cd/";

/// One chosen folder may be offline or need permission again. The other
/// locations still work, and the window can name the ones that need attention.
#[derive(Serialize)]
pub(crate) struct RepoScan {
    repos: Vec<RepoInfo>,
    unavailable: Vec<PathBuf>,
}

/// Check a picked or saved folder before discovery. A folder can open but
/// still refuse to list its first entry. Never fall back to a broader folder.
pub(crate) fn checked_folder(real_home: &Path, path: &Path) -> Result<PathBuf, String> {
    let real = crate::check::existing_dir(crate::work::path_text(path)?)?;
    if real_home.starts_with(&real) {
        return Err("Choose a repo folder, not your home folder or its parent.".into());
    }
    std::fs::read_dir(&real)
        .and_then(|mut entries| entries.next().transpose())
        .map_err(|e| format!("Cannot list {}: {e}", real.display()))?;
    Ok(real)
}

/// Only the user's configured roots are candidates, even after a drive
/// is disconnected or the last folder is removed. A picked folder with no
/// repo in it, that is not inside one either, is listed itself: a project
/// can be a folder that is not a git repo.
pub(crate) fn scan(home: &Path, mut roots: Vec<PathBuf>) -> Result<RepoScan, String> {
    let mut unavailable = Vec::new();
    if !roots.is_empty() {
        let real_home = std::fs::canonicalize(home).map_err(|e| e.to_string())?;
        roots.retain_mut(|root| match checked_folder(&real_home, root) {
            Ok(real) => {
                *root = real;
                true
            }
            Err(_) => {
                unavailable.push(std::mem::take(root));
                false
            }
        });
    }
    let mut repos = deck_gitops::scan_repos(&roots, 4);
    let plain: Vec<RepoInfo> = roots
        .iter()
        .filter(|root| !repos.iter().any(|r| r.path.starts_with(root)))
        .filter_map(|root| plain_folder(root))
        .collect();
    repos.extend(plain);
    repos.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    Ok(RepoScan { repos, unavailable })
}

/// A picked folder that is not a git repo, as a list entry; `None` when it
/// cannot be a project folder (inside a repo, or a bare git folder).
fn plain_folder(root: &Path) -> Option<RepoInfo> {
    let path = check_repo(root).ok().filter(|p| !has_git(p))?;
    let modified = std::fs::metadata(&path).ok()?.mtime();
    let name = path
        .file_name()
        .map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy());
    Some(RepoInfo {
        name: clean_line(&name, 300),
        path,
        branch: None,
        origin: None,
        modified,
        git: false,
    })
}

/// What a project folder is, which says the places it offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderKind {
    /// A git repo with commits on the branch checked out.
    Git,
    /// A git repo whose branch checked out has no commits yet: a new
    /// worktree has nothing to start from.
    NoCommits,
    /// Not a git repo: only the folder itself, with no branch.
    Folder,
}

/// What `repo_status` returns.
#[derive(Debug, Serialize)]
pub struct RepoStatus {
    pub kind: FolderKind,
    pub branch: Option<String>,
    pub changed: usize,
    pub untracked: usize,
    pub worktrees: Vec<WorktreeInfo>,
}

pub fn status(repo: &Path) -> Result<RepoStatus, String> {
    if !has_git(repo) {
        return Ok(RepoStatus {
            kind: FolderKind::Folder,
            branch: None,
            changed: 0,
            untracked: 0,
            worktrees: Vec::new(),
        });
    }
    let git = Git::open(repo).map_err(|e| e.to_string())?;
    let kind = match git.head_commit().map_err(|e| e.to_string())? {
        Some(_) => FolderKind::Git,
        None => FolderKind::NoCommits,
    };
    let branch = git.current_branch().map_err(|e| e.to_string())?;
    let summary = git.status_summary().map_err(|e| e.to_string())?;
    let worktrees = git.worktrees().map_err(|e| e.to_string())?;
    Ok(RepoStatus {
        kind,
        branch,
        changed: summary.changed,
        untracked: summary.untracked,
        worktrees,
    })
}

#[cfg(test)]
mod tests {
    use super::scan;
    use crate::config::{self, FolderChange};
    use std::fs;

    #[test]
    fn only_picked_folders_are_searched_even_when_one_disappears() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let chosen = home.join("client work");
        let offline = home.join("disk");
        let repo = chosen.join("demo");
        for dir in [
            &repo,
            &home.join("code/other"),
            &home.join("Desktop/private"),
        ] {
            fs::create_dir_all(dir).unwrap();
            crate::work::testing::git(dir, &["init", "-q"]);
        }
        let discover = || scan(&home, config::load(&home).unwrap().scan).unwrap();
        assert!(discover().repos.is_empty());
        fs::create_dir(&offline).unwrap();
        config::repo_folders(
            &home,
            FolderChange::Add(vec![chosen.clone(), offline.clone()]),
        )
        .unwrap();
        fs::remove_dir(&offline).unwrap();
        let result = discover();
        assert_eq!(result.unavailable, [offline]);
        assert_eq!(result.repos.len(), 1);
        assert_eq!(result.repos[0].path, repo);
        config::repo_folders(&home, FolderChange::Remove(chosen.display().to_string())).unwrap();
        assert!(discover().repos.is_empty());
    }

    #[test]
    fn a_picked_folder_with_no_repo_is_listed_itself() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let notes = home.join("notes");
        let code = home.join("code");
        fs::create_dir_all(notes.join("deep/er")).unwrap();
        fs::create_dir_all(code.join("app")).unwrap();
        crate::work::testing::git(&code.join("app"), &["init", "-q"]);
        let inside = code.join("app/src");
        fs::create_dir(&inside).unwrap();
        let found = scan(&home, vec![notes.clone(), code.clone(), inside]).unwrap();
        let listed: Vec<(&std::path::Path, bool)> = found
            .repos
            .iter()
            .map(|r| (r.path.as_path(), r.git))
            .collect();
        // The folder that holds a repo is not a project candidate itself,
        // nor is a folder inside a repo.
        assert_eq!(listed.len(), 2, "{listed:?}");
        assert!(listed.contains(&(notes.as_path(), false)), "{listed:?}");
        assert!(
            listed.contains(&(code.join("app").as_path(), true)),
            "{listed:?}"
        );
        let status = super::status(&notes).unwrap();
        assert_eq!(status.kind, super::FolderKind::Folder);
        assert_eq!(
            super::status(&code.join("app")).unwrap().kind,
            super::FolderKind::NoCommits
        );
    }
}
