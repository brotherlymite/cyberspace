//! The project seed (SPEC 10.2): the tracked files of one commit as a tar
//! stream, minus what never syncs. The host unpacks it with
//! `deck_sync::unpack_seed`.

use std::io::Write;

use serde::Serialize;

use crate::GitError;
use crate::repo::Git;
use crate::run::GitCmd;

/// What [`Git::seed_archive`] wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SeedSummary {
    /// The commit id the seed holds.
    pub commit: String,
    /// Files and links.
    pub files: u64,
    /// Bytes in the files.
    pub bytes: u64,
}

impl Git {
    /// Write the tracked files of `rev` (a branch, tag or commit) to `out`
    /// as a tar stream: `git archive --format=tar <commit>`, rewritten by
    /// `deck_sync::filter_seed`. An entry stays only when `keep(path,
    /// is_dir)` says so; pass the sync policy as `|p, d|
    /// !policy.is_ignored(p, d)`. Only files, folders and links that stay
    /// inside the tree pass, with modes 0644 or 0755 and no owner names.
    ///
    /// The stream is never held in memory whole. The repo's
    /// `export-ignore` attributes can only leave more files out.
    pub fn seed_archive(
        &self,
        rev: &str,
        keep: impl Fn(&str, bool) -> bool,
        out: impl Write,
    ) -> Result<SeedSummary, GitError> {
        let commit = self.base_commit(Some(rev))?;
        let count = GitCmd::new(&self.root, "archive")
            .args(["--format=tar", "--end-of-options"])
            .arg(&commit)
            .stream(|stdout| deck_sync::filter_seed(stdout, keep, out).map_err(GitError::from))?;
        Ok(SeedSummary {
            commit,
            files: count.files,
            bytes: count.bytes,
        })
    }
}
