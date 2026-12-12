//! Safety snapshots (SPEC 9.10): the uncommitted state of a work tree,
//! kept under `refs/cyberspace/snap/<workspace>/<unix-seconds>`.
//!
//! A snapshot uses a private index in a temporary folder, so `HEAD`, the
//! real index, branches and files never change. Nothing is pushed.

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use deck_proto::ids::check_slug;

use crate::GitError;
use crate::repo::{Git, commit_of};
use crate::run::GitCmd;

/// Where snapshot refs live.
const SNAP_REFS: &str = "refs/cyberspace/snap";

/// Longest workspace id, as in `deck_proto`.
const MAX_WORKSPACE: usize = 64;

/// Name and address on snapshot commits.
const NAME: &str = "Cyberspace";
const EMAIL: &str = "cyberspace@localhost";

/// How many later seconds are tried when a snapshot ref for this second
/// already exists.
const MAX_SECOND_TRIES: i64 = 10;

/// Settings for the snapshot's own index: a split index would leave shared
/// index files in the git folder.
const INDEX_CONFIG: [&str; 1] = ["core.splitIndex=false"];

impl Git {
    /// Records the uncommitted state of `worktree` (tracked changes and new
    /// files that are not ignored) as a commit on top of `HEAD`, kept under
    /// `refs/cyberspace/snap/<workspace>/<unix-seconds>`. Returns that ref,
    /// or `None` when nothing differs from `HEAD`. `worktree` must be a work
    /// tree of this repo.
    pub fn snapshot(&self, worktree: &Path, workspace: &str) -> Result<Option<String>, GitError> {
        check_slug("workspace", workspace, MAX_WORKSPACE)?;
        let dir = self.member(worktree)?;
        let head = commit_of(&dir, "HEAD")?;

        // Mode 0700 from the start: tempfile's default for folders is 0777 less the umask.
        let temp = tempfile::Builder::new()
            .prefix("cyberspace-snap-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .map_err(|source| GitError::Io {
                what: "make a temporary folder in",
                path: std::env::temp_dir(),
                source,
            })?;
        let index = temp.path().join("index");
        let with_index =
            |sub| GitCmd::with_config(&dir, &INDEX_CONFIG, sub).env("GIT_INDEX_FILE", &index);
        if let Some(head) = &head {
            with_index("read-tree").args(["--", head]).run()?;
        }
        with_index("add").args(["-A", "--"]).run()?;
        let tree = with_index("write-tree").line()?;
        drop(temp);

        let base_tree = match &head {
            Some(head) => GitCmd::new(&dir, "rev-parse")
                .args(["--verify", "--end-of-options"])
                .arg(format!("{head}^{{tree}}"))
                .line()?,
            // No commits yet: compare with the empty tree. Standard input is
            // empty, and without `-w` nothing is written.
            None => GitCmd::new(&dir, "hash-object")
                .args(["-t", "tree", "--stdin"])
                .line()?,
        };
        if tree == base_tree {
            return Ok(None);
        }

        let message = format!("cyberspace snapshot {workspace}");
        let mut commit_tree = GitCmd::new(&dir, "commit-tree")
            .args(["--no-gpg-sign", "-m", &message])
            .env("GIT_AUTHOR_NAME", NAME)
            .env("GIT_AUTHOR_EMAIL", EMAIL)
            .env("GIT_COMMITTER_NAME", NAME)
            .env("GIT_COMMITTER_EMAIL", EMAIL);
        if let Some(head) = &head {
            commit_tree = commit_tree.args(["-p", head]);
        }
        let commit = commit_tree.arg("--").arg(&tree).line()?;

        let now = now_secs();
        let mut name = None;
        for secs in now..now + MAX_SECOND_TRIES {
            let candidate = format!("{SNAP_REFS}/{workspace}/{secs}");
            if !ref_exists(&dir, &candidate)? {
                name = Some(candidate);
                break;
            }
        }
        let name = name.ok_or_else(|| GitError::Failed {
            cmd: "update-ref",
            detail: format!("snapshot refs for workspace {workspace} exist for the next seconds"),
        })?;
        // The empty old value makes git refuse a ref that appeared meanwhile.
        GitCmd::new(&dir, "update-ref")
            .args(["--", &name, &commit, ""])
            .run()?;
        Ok(Some(name))
    }

    /// Deletes snapshot refs older than `older_than_secs`, judged by the
    /// time in their name. Refs with another shape are left alone. Returns
    /// how many were deleted.
    pub fn prune_snapshots(&self, older_than_secs: i64) -> Result<usize, GitError> {
        let out = GitCmd::new(&self.root, "for-each-ref")
            .args(["--format=%(objectname) %(refname)", "--", SNAP_REFS])
            .run()?;
        let text = String::from_utf8(out).map_err(|_| GitError::Output("for-each-ref"))?;
        let now = now_secs();
        let mut input = Vec::new();
        let mut count = 0;
        for line in text.lines() {
            let Some((id, name)) = line.split_once(' ') else {
                continue;
            };
            let Some(secs) = snapshot_time(name) else {
                continue;
            };
            if now.saturating_sub(secs) > older_than_secs {
                // `delete <ref> NUL <old id> NUL`: git checks the old id.
                input.extend_from_slice(format!("delete {name}\0{id}\0").as_bytes());
                count += 1;
            }
        }
        if count > 0 {
            GitCmd::new(&self.root, "update-ref")
                .args(["--stdin", "-z"])
                .input(input)
                .run()?;
        }
        Ok(count)
    }
}

/// The Unix seconds in a snapshot ref name, when it has the right shape.
fn snapshot_time(name: &str) -> Option<i64> {
    let rest = name.strip_prefix(SNAP_REFS)?.strip_prefix('/')?;
    let (workspace, secs) = rest.split_once('/')?;
    check_slug("workspace", workspace, MAX_WORKSPACE).ok()?;
    if secs.is_empty() || !secs.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    secs.parse().ok()
}

fn ref_exists(dir: &Path, name: &str) -> Result<bool, GitError> {
    let out = GitCmd::new(dir, "rev-parse")
        .args(["--verify", "--quiet", "--end-of-options", name])
        .output()?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(out.failure("rev-parse")),
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_ref_names_are_read() {
        assert_eq!(
            snapshot_time("refs/cyberspace/snap/ws-1/1700000000"),
            Some(1_700_000_000)
        );
        assert_eq!(snapshot_time("refs/cyberspace/snap/ws-1/17x"), None);
        assert_eq!(snapshot_time("refs/cyberspace/snap/ws-1/"), None);
        assert_eq!(snapshot_time("refs/cyberspace/snap/WS/1"), None);
        assert_eq!(snapshot_time("refs/cyberspace/snap/a/b/1"), None);
        assert_eq!(snapshot_time("refs/cyberspace/snapx/a/1"), None);
        assert_eq!(snapshot_time("refs/heads/a/1"), None);
    }
}
