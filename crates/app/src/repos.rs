//! Laptop git for the window: repo status (SPEC 10).

use std::path::Path;

use deck_gitops::{Git, WorktreeInfo};
use serde::Serialize;

/// Branches the deck makes for new worktrees start with this.
pub(crate) const BRANCH_PREFIX: &str = "cd/";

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
