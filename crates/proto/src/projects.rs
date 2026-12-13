//! Projects, workspaces and sync reports (SPEC 10.2, 10.3, 9.8).
//!
//! The laptop drives the stages (it holds git and Mutagen); deckd on the
//! host keeps the record, so the manager, the queue and Telegram can see it
//! while the laptop is off.

use serde::{Deserialize, Serialize};

use crate::ids::{ProjectId, TaskId, WorkspaceId};
use crate::{ProtoError, check_cwd, check_title, invalid};

/// The most ecosystems and conflict paths a record keeps.
pub const MAX_ECOSYSTEMS: usize = 16;
pub const MAX_CONFLICTS: usize = 50;
pub const MAX_MESSAGE: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectStage {
    Added,
    Checking,
    Seeding,
    Ready,
    Error,
}

/// What the host knows about itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInfo {
    pub version: String,
    /// `uname -s` style: `Linux`, `Darwin`.
    pub os: String,
    /// `x86_64`, `aarch64`.
    pub arch: String,
    /// True when deckd runs on another machine than the window (remote mode).
    /// deckd learns it from `[host] remote = true` in its config.
    pub remote: bool,
    /// The one folder that holds everything the deck put on this host:
    /// `bin/deck`, `home` (deckd's state), `projects`, `work`, `tools`.
    pub root: String,
    /// Where seeds and workdirs live on the host (inside `root`).
    pub work_root: String,
    /// Your home folder on the host: where a plain terminal opens.
    #[serde(default)]
    pub home: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectInfo {
    pub id: ProjectId,
    pub name: String,
    /// The repo folder on the laptop.
    pub repo: String,
    /// Empty for a folder that is not a git repo, or a repo with no branch
    /// to seed from.
    pub default_branch: String,
    pub stage: ProjectStage,
    /// Why the last stage failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The commit the seed was made from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_commit: Option<String>,
    /// The seed folder on the host; set in remote mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_folder: Option<String>,
    #[serde(default)]
    pub ecosystems: Vec<String>,
    pub created: i64,
    pub updated: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectDraft {
    pub name: String,
    pub repo: String,
    /// Empty when there is no branch: see [`ProjectInfo::default_branch`].
    pub default_branch: String,
}

impl ProjectDraft {
    pub fn validate(&self) -> Result<(), ProtoError> {
        check_title(&self.name)?;
        check_cwd(&self.repo)?;
        if self.default_branch.is_empty() {
            return Ok(());
        }
        check_branch(&self.default_branch)
    }
}

/// The laptop reports a stage change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectStageSet {
    pub project: ProjectId,
    pub stage: ProjectStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ecosystems: Option<Vec<String>>,
}

impl ProjectStageSet {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if let Some(e) = &self.error {
            check_message(e)?;
        }
        if (self.stage == ProjectStage::Error) != self.error.is_some() {
            return Err(invalid(
                "an error stage needs a reason, and only it has one",
            ));
        }
        if let Some(c) = &self.seed_commit {
            check_commit(c)?;
        }
        if let Some(list) = &self.ecosystems {
            if list.len() > MAX_ECOSYSTEMS {
                return Err(invalid(format!("at most {MAX_ECOSYSTEMS} ecosystems")));
            }
            for e in list {
                crate::ids::check_slug("ecosystem", e, 32)?;
            }
        }
        Ok(())
    }
}

/// The sync state of a workspace, as one badge (SPEC 9.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncBadge {
    Synced,
    Syncing,
    /// The laptop or the host is not reachable; the other side keeps working.
    Offline,
    Conflicts,
    Paused,
    /// Mutagen halted the session (a root was emptied or deleted). Needs Rebuild.
    Halted,
    /// The workspace's only sync session was made for another host or other
    /// folders. It stays paused and never resumes here.
    OtherHost,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    pub badge: SyncBadge,
    /// Files waiting to move, when known.
    #[serde(default)]
    pub pending: u32,
    /// Conflict paths, relative to the workspace root.
    #[serde(default)]
    pub conflicts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// When the laptop read it, Unix seconds.
    pub at: i64,
}

impl SyncReport {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.conflicts.len() > MAX_CONFLICTS {
            return Err(invalid(format!("at most {MAX_CONFLICTS} conflict paths")));
        }
        for c in &self.conflicts {
            check_rel_path(c)?;
        }
        if let Some(m) = &self.message {
            check_message(m)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub id: WorkspaceId,
    pub project: ProjectId,
    pub laptop_folder: String,
    /// The workdir on the host. In local mode it is the laptop folder.
    pub host_folder: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskId>,
    /// The last report from the laptop; `None` in local mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<SyncReport>,
    pub created: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceDraft {
    pub project: ProjectId,
    pub laptop_folder: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskId>,
}

impl WorkspaceDraft {
    pub fn validate(&self) -> Result<(), ProtoError> {
        check_cwd(&self.laptop_folder)?;
        if let Some(b) = &self.branch {
            check_branch(b)?;
        }
        Ok(())
    }
}

/// A git branch name, as git itself would take it (`git check-ref-format`, simplified).
pub fn check_branch(name: &str) -> Result<(), ProtoError> {
    let ok = !name.is_empty()
        && name.len() <= 200
        && !name.starts_with(['-', '/', '.'])
        && !name.ends_with(['/', '.'])
        && !name.ends_with(".lock")
        && !name.contains("..")
        && !name.contains("//")
        && !name.contains("@{")
        && !name
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c));
    if ok {
        Ok(())
    } else {
        Err(invalid(format!("bad branch name {name:?}")))
    }
}

/// A full git object name: 40 (SHA-1) or 64 (SHA-256) lowercase hex digits.
pub fn check_commit(s: &str) -> Result<(), ProtoError> {
    let ok = (s.len() == 40 || s.len() == 64)
        && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if ok {
        Ok(())
    } else {
        Err(invalid(format!("bad commit {s:?}")))
    }
}

/// A path inside a workspace: relative, no `..`, no empty parts.
pub fn check_rel_path(p: &str) -> Result<(), ProtoError> {
    let ok = !p.is_empty()
        && p.len() <= 4096
        && !p.starts_with('/')
        && p.split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && !p.chars().any(char::is_control);
    if ok {
        Ok(())
    } else {
        Err(invalid(format!(
            "bad path {p:?}: want a relative path inside the workspace"
        )))
    }
}

fn check_message(m: &str) -> Result<(), ProtoError> {
    if m.len() > MAX_MESSAGE || m.chars().any(|c| c.is_control() && c != '\n') {
        return Err(invalid(format!(
            "a message must be at most {MAX_MESSAGE} bytes of text"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_lowercase_slugs() {
        assert!(ProjectId::try_from("pr-3").is_ok());
        assert!(WorkspaceId::try_from("ws-12").is_ok());
        assert!(WorkspaceId::try_from("WS-12").is_err());
        assert!(WorkspaceId::try_from("ws-012").is_err());
        assert!(crate::ids::check_slug("workspace", WorkspaceId::new(7).as_str(), 64).is_ok());
    }

    #[test]
    fn branches() {
        for good in ["main", "cd/fix-login", "release-1.2"] {
            assert!(check_branch(good).is_ok(), "{good}");
        }
        for bad in [
            "-x", "a..b", "a b", "x.lock", "a~1", "/a", "a/", "a@{1}", "",
        ] {
            assert!(check_branch(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn commits_and_paths() {
        assert!(check_commit(&"a".repeat(40)).is_ok());
        assert!(check_commit(&"0".repeat(64)).is_ok());
        assert!(check_commit(&"A".repeat(40)).is_err());
        assert!(check_commit("abc").is_err());
        assert!(check_rel_path("src/a.rs").is_ok());
        for bad in ["/etc/passwd", "../x", "a/../b", "a//b", "./a", ""] {
            assert!(check_rel_path(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn stage_errors_need_a_reason() {
        let mut s = ProjectStageSet {
            project: ProjectId::new(1),
            stage: ProjectStage::Error,
            error: None,
            seed_commit: None,
            ecosystems: None,
        };
        assert!(s.validate().is_err());
        s.error = Some("ssh failed".into());
        assert!(s.validate().is_ok());
        s.stage = ProjectStage::Ready;
        assert!(s.validate().is_err());
        s.error = None;
        s.ecosystems = Some(vec!["node".into(), "Bad Name".into()]);
        assert!(s.validate().is_err());
    }
}
