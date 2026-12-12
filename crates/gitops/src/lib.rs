//! Git on the laptop (SPEC 9.10, 10): find repos, make and remove
//! worktrees, take safety snapshots of uncommitted work, and write the
//! project seed.
//!
//! Every git call goes through one private runner with fixed safety
//! settings: no fsmonitor, no implicit bare repos, no hooks, no optional
//! locks, no prompts. Programs run with an argv, never through a shell.
//! The deck never commits to a branch, never pushes and never merges.

mod names;
mod repo;
mod run;
mod scan;
mod seed;
mod snap;

use std::io;
use std::path::PathBuf;

use deck_proto::IdError;

pub use names::{slugify, worktree_path};
pub use repo::{Git, NewWorktree, StatusSummary, WorktreeInfo};
pub use scan::{RepoInfo, default_roots, scan_repos};
pub use seed::SeedSummary;

/// Why a git step failed. Paths and names are shown with `{:?}` or
/// `display()`, and git's own message is cleaned, so the text is safe to
/// show.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("could not run git: {0}")]
    Spawn(#[source] io::Error),
    #[error("git {cmd} failed: {detail}")]
    Failed { cmd: &'static str, detail: String },
    #[error("git {0} gave output that could not be read")]
    Output(&'static str),
    #[error("{} is not a git work tree: {detail}", path.display())]
    NotRepo { path: PathBuf, detail: String },
    #[error("{} is not a worktree of this repo", .0.display())]
    NotWorktree(PathBuf),
    #[error("the repo has no commits yet")]
    NoCommits,
    #[error("bad branch name {0:?}")]
    BadBranch(String),
    #[error("bad base {0:?}: not a commit in this repo")]
    BadBase(String),
    #[error(transparent)]
    Id(#[from] IdError),
    #[error("{} is inside the repo", .0.display())]
    InsideRepo(PathBuf),
    #[error("{} exists and is not a folder", .0.display())]
    NotFolder(PathBuf),
    #[error(
        "{} has {changed} changed, {untracked} untracked and {ignored} ignored files",
        path.display()
    )]
    Dirty {
        path: PathBuf,
        changed: usize,
        untracked: usize,
        ignored: usize,
    },
    #[error("no free worktree name for {0:?}")]
    NoFreeName(String),
    #[error("could not {what} {}: {source}", path.display())]
    Io {
        what: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    Seed(#[from] deck_sync::SyncError),
}
