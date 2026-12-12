//! Laptop folder access and repo status (SPEC 10, 19).

use std::path::{Path, PathBuf};

use deck_gitops::{Git, RepoInfo, WorktreeInfo};
use serde::Serialize;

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
/// is disconnected or the last folder is removed.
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
    Ok(RepoScan {
        repos: deck_gitops::scan_repos(&roots, 4),
        unavailable,
    })
}

/// What `repo_status` returns.
#[derive(Debug, Serialize)]
pub struct RepoStatus {
    pub branch: Option<String>,
    pub changed: usize,
    pub untracked: usize,
    pub worktrees: Vec<WorktreeInfo>,
}

pub fn status(repo: &Path) -> Result<RepoStatus, String> {
    let git = Git::open(repo).map_err(|e| e.to_string())?;
    let branch = git.current_branch().map_err(|e| e.to_string())?;
    let summary = git.status_summary().map_err(|e| e.to_string())?;
    let worktrees = git.worktrees().map_err(|e| e.to_string())?;
    Ok(RepoStatus {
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
}
