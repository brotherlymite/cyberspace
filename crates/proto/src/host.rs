//! The host's tools and its one folder (SPEC 19).
//!
//! Everything the deck puts on a host lives under one folder, the root
//! (`~/cyberspace` by default): the `deck` program, deckd's state, project
//! seeds, workdirs, task files and the runtimes the deck installs. Deleting
//! that folder removes the deck from the host; [`SweepItem`]s name what can
//! go while the deck runs.

use serde::{Deserialize, Serialize};

use crate::{ProtoError, invalid};

/// The most paths one sweep may delete.
pub const MAX_SWEEP: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// An agent harness from a manifest: omp, agy, claude.
    Harness,
    /// A language runtime or package manager: node, pnpm, bun, uv, cargo.
    Runtime,
    /// A system package: tmux, a C compiler.
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallKind {
    /// The tool's official install script, run as you in a visible pane.
    /// Runtimes go under `<root>/tools`, so the root holds them too.
    Script,
    /// A system package: `sudo` in a visible pane, where you type your password.
    Sudo,
    /// The deck cannot install it; `shown` says how.
    Manual,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallHow {
    pub kind: InstallKind,
    /// The commands, for you to read before they run.
    pub shown: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolInfo {
    /// `tmux`, `omp`, `node`, `pnpm`…
    pub id: String,
    pub name: String,
    pub kind: ToolKind,
    pub found: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The deck cannot work without it (tmux).
    pub required: bool,
    /// Why it is listed: `deck`, `harness`, or the projects that need it.
    #[serde(default)]
    pub needed_by: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallHow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SweepKind {
    /// A workdir with no workspace record (left by a failed start or an old deck).
    Workdir,
    /// A workdir whose workspace exists but has had no pane for a while.
    IdleWorkdir,
    /// A seed with no project record.
    Seed,
    /// A half-made copy or unpack (`*.tmp`).
    Temp,
    /// Baselines and logs of tasks that are archived or gone.
    TaskFiles,
    /// Old log files.
    Log,
}

/// Something under the root that can go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepItem {
    /// Relative to the root, for example `work/ws-7`.
    pub path: String,
    pub kind: SweepKind,
    pub bytes: u64,
    /// Last change, Unix seconds.
    pub modified: i64,
    /// Why it is listed, in a few words.
    pub reason: String,
}

/// Paths from a [`SweepItem`] list to delete. deckd lists again and deletes
/// only paths that are still in the list, so a stale window cannot delete a
/// workdir that came back into use.
pub fn check_sweep(paths: &[String]) -> Result<(), ProtoError> {
    if paths.is_empty() || paths.len() > MAX_SWEEP {
        return Err(invalid(format!("pick 1 to {MAX_SWEEP} paths")));
    }
    paths
        .iter()
        .try_for_each(|p| crate::projects::check_rel_path(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_paths_are_relative_and_bounded() {
        assert!(check_sweep(&["work/ws-3".into(), "projects/pr-1/seed.tmp".into()]).is_ok());
        assert!(check_sweep(&[]).is_err());
        assert!(check_sweep(&["../.ssh".into()]).is_err());
        assert!(check_sweep(&["/home/me".into()]).is_err());
        assert!(check_sweep(&vec!["work/ws-1".to_owned(); MAX_SWEEP + 1]).is_err());
    }

    #[test]
    fn tools_have_snake_case_kinds() {
        let t = ToolInfo {
            id: "tmux".into(),
            name: "tmux".into(),
            kind: ToolKind::System,
            found: false,
            version: None,
            path: None,
            required: true,
            needed_by: vec!["deck".into()],
            install: Some(InstallHow {
                kind: InstallKind::Sudo,
                shown: "sudo apt-get install -y tmux".into(),
            }),
        };
        let v = serde_json::to_value(&t).unwrap();
        assert_eq!(v["kind"], "system");
        assert_eq!(v["install"]["kind"], "sudo");
        assert_eq!(serde_json::from_value::<ToolInfo>(v).unwrap(), t);
    }
}
