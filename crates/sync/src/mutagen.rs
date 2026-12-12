//! The Mutagen engine (SPEC 9.1). It runs the `mutagen` program with an
//! argv, never through a shell.

use std::collections::BTreeMap;
use std::env;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use deck_proto::text::clean_line;
use serde::Deserialize;

use crate::SyncError;
use crate::engine::{
    Act, Conflict, DEST_LABEL, Endpoint, HOST_LABEL, LIMITS, Pick, SPEC_LABEL, SYMLINK_MODE,
    SessionId, SessionSpec, SessionStatus, SyncEngine, check_workspace,
};

/// The longest session name, status word, label and error kept from
/// Mutagen.
const MAX_NAME: usize = 200;
const MAX_STATUS: usize = 64;
const MAX_LABEL: usize = 64;
const MAX_ERROR: usize = 1000;
/// The most conflicts kept for one session, and the longest path shown.
const MAX_CONFLICTS: usize = 1000;
const MAX_CONFLICT_PATH: usize = 4096;

/// Mutagen, run from `binary`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mutagen {
    pub binary: PathBuf,
    /// Mutagen's data folder (`MUTAGEN_DATA_DIRECTORY`), which holds its
    /// daemon and sessions. `None` uses Mutagen's own default; tests set a
    /// temporary folder so they never see the user's sessions.
    pub data_dir: Option<PathBuf>,
    /// The folder whose `ssh` and `scp` Mutagen's daemon runs
    /// (`MUTAGEN_SSH_PATH`): the deck's wrapper, which turns off
    /// forwarding. `None` uses the ones on `PATH`.
    pub ssh_dir: Option<PathBuf>,
}

impl Mutagen {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Mutagen {
            binary: binary.into(),
            data_dir: None,
            ssh_dir: None,
        }
    }

    /// Mutagen from `PATH`, if it is installed.
    pub fn on_path() -> Option<Mutagen> {
        let path = env::var_os("PATH")?;
        env::split_paths(&path)
            .map(|dir| dir.join("mutagen"))
            .find(|bin| is_executable(bin))
            .map(Mutagen::new)
    }

    /// The same Mutagen with its own data folder.
    pub fn with_data_dir(self, dir: impl Into<PathBuf>) -> Self {
        Mutagen {
            data_dir: Some(dir.into()),
            ..self
        }
    }

    /// The same Mutagen, whose daemon runs `ssh` and `scp` from `dir`.
    pub fn with_ssh_dir(self, dir: impl Into<PathBuf>) -> Self {
        Mutagen {
            ssh_dir: Some(dir.into()),
            ..self
        }
    }

    /// Start the Mutagen daemon (`mutagen daemon start`). Nothing changes
    /// when it already runs. Each `sync` command also starts it, so this
    /// only moves the wait to a time the app picks.
    pub fn ensure_daemon(&self) -> Result<(), SyncError> {
        self.run(&["daemon".to_owned(), "start".to_owned()])
            .map(drop)
    }

    /// The argv of `sync create`, without the program:
    ///
    /// `sync create --name deck-<ws> --label deck=1 --label workspace=<ws>
    /// --label deckhost=<host key> --label deckdest=<destination> --label
    /// deckspec=<fingerprint> --sync-mode <mode> --symlink-mode portable
    /// --max-staging-file-size=512MB --max-entry-count=200000
    /// --no-global-configuration <ignores> <alpha> <beta>`
    ///
    /// `--no-global-configuration` keeps `~/.mutagen.yml` out of deck
    /// sessions: a global setting such as another ignore syntax would
    /// change what the ignore rules match.
    pub fn create_args(spec: &SessionSpec<'_>) -> Result<Vec<String>, SyncError> {
        let key = spec.key()?;
        let ws = key.workspace();
        let alpha = spec.alpha.to_url()?;
        let beta = spec.beta.to_url()?;
        let mut args = vec![
            "sync".to_owned(),
            "create".to_owned(),
            "--name".to_owned(),
            format!("deck-{ws}"),
            "--label".to_owned(),
            "deck=1".to_owned(),
            "--label".to_owned(),
            format!("workspace={ws}"),
            "--label".to_owned(),
            format!("{HOST_LABEL}={}", key.host().as_str()),
            "--label".to_owned(),
            format!("{DEST_LABEL}={}", key.dest()),
            "--label".to_owned(),
            format!("{SPEC_LABEL}={}", spec.fingerprint()),
            "--sync-mode".to_owned(),
            spec.mode.as_str().to_owned(),
            "--symlink-mode".to_owned(),
            SYMLINK_MODE.to_owned(),
            "--no-global-configuration".to_owned(),
        ];
        args.extend(LIMITS.map(str::to_owned));
        args.extend(spec.policy.mutagen_args());
        args.push(alpha);
        args.push(beta);
        Ok(args)
    }

    /// The argv of `sync list` for every deck session of one workspace, of
    /// any host. The template is one argv element; no shell sees it.
    pub fn list_args(workspace: &str) -> Result<Vec<String>, SyncError> {
        check_workspace(workspace)?;
        Ok(listing(format!("deck=1,workspace={workspace}")))
    }

    /// The argv of `sync list` for every deck session.
    pub fn list_all_args() -> Vec<String> {
        listing("deck=1".to_owned())
    }

    /// The argv of `sync <act>` for the sessions `pick` names: by both deck
    /// labels, the host and the destination, so neither a session the deck
    /// did not make nor one made for another host or other folders is
    /// touched; or by ids read from a list just before. `None` for no ids.
    pub fn act_args(act: Act, pick: Pick<'_>) -> Option<Vec<String>> {
        let mut args = vec!["sync".to_owned(), act.as_str().to_owned()];
        match pick {
            Pick::Key(key) => args.extend([
                "--label-selector".to_owned(),
                format!(
                    "deck=1,workspace={},{HOST_LABEL}={},{DEST_LABEL}={}",
                    key.workspace(),
                    key.host().as_str(),
                    key.dest()
                ),
            ]),
            Pick::Ids([]) => return None,
            Pick::Ids(ids) => {
                args.push("--".to_owned());
                args.extend(ids.iter().map(|id| id.as_str().to_owned()));
            }
        }
        Some(args)
    }

    /// Read the output of `sync list --template '{{json .}}'` and keep the
    /// sessions of `workspace`.
    ///
    /// The shape was checked against Mutagen 0.18.1 (the fixtures in
    /// `tests/fixtures`): an array of sessions, `null` when there are none.
    /// Fields Mutagen leaves out when empty (`conflicts`, `lastError`,
    /// `stagingProgress`, and most of a paused session) are optional, and
    /// unknown fields are skipped.
    pub fn parse_list(output: &str, workspace: &str) -> Result<Vec<SessionStatus>, SyncError> {
        Self::parse(output, Some(workspace))
    }

    /// Read the output of `sync list` and keep every deck session.
    pub fn parse_all(output: &str) -> Result<Vec<SessionStatus>, SyncError> {
        Self::parse(output, None)
    }

    fn parse(output: &str, workspace: Option<&str>) -> Result<Vec<SessionStatus>, SyncError> {
        let trimmed = output.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let raw: RawList =
            serde_json::from_str(trimmed).map_err(|e| SyncError::Parse(e.to_string()))?;
        let sessions = match raw {
            RawList::Many(list) => list,
            RawList::One(one) => vec![one],
            RawList::Nothing(()) => Vec::new(),
        };
        Ok(sessions
            .into_iter()
            .filter(|s| s.belongs_to(workspace))
            .map(RawSession::into_status)
            .collect())
    }

    fn run(&self, args: &[String]) -> Result<String, SyncError> {
        let mut cmd = Command::new(&self.binary);
        cmd.args(args).stdin(Stdio::null());
        if let Some(dir) = &self.data_dir {
            cmd.env("MUTAGEN_DATA_DIRECTORY", dir);
        }
        // A daemon this call starts takes its ssh from here too.
        if let Some(dir) = &self.ssh_dir {
            cmd.env("MUTAGEN_SSH_PATH", dir);
        }
        let output = cmd.output().map_err(|source| SyncError::Spawn {
            program: self.binary.clone(),
            source,
        })?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = match clean_line(&stderr, MAX_ERROR) {
            text if text.is_empty() => output.status.to_string(),
            text => text,
        };
        Err(SyncError::Mutagen {
            command: args
                .iter()
                .take(2)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(" "),
            detail,
        })
    }

    fn run_quiet(&self, args: &[String]) -> Result<(), SyncError> {
        self.run(args).map(drop)
    }
}

/// `sync list --label-selector <selector> --template '{{json .}}'`.
fn listing(selector: String) -> Vec<String> {
    vec![
        "sync".to_owned(),
        "list".to_owned(),
        "--label-selector".to_owned(),
        selector,
        "--template".to_owned(),
        "{{json .}}".to_owned(),
    ]
}

impl SyncEngine for Mutagen {
    fn create(&self, spec: &SessionSpec<'_>) -> Result<(), SyncError> {
        self.run_quiet(&Self::create_args(spec)?)
    }

    fn list(&self, workspace: &str) -> Result<Vec<SessionStatus>, SyncError> {
        let output = self.run(&Self::list_args(workspace)?)?;
        Self::parse_list(&output, workspace)
    }

    fn list_all(&self) -> Result<Vec<SessionStatus>, SyncError> {
        Self::parse_all(&self.run(&Self::list_all_args())?)
    }

    fn act(&self, act: Act, pick: Pick<'_>) -> Result<(), SyncError> {
        match Self::act_args(act, pick) {
            Some(args) => self.run_quiet(&args),
            None => Ok(()),
        }
    }
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// What `{{json .}}` prints: an array of sessions, or `null`. A single
/// object is accepted too.
#[derive(Deserialize)]
#[serde(untagged)]
enum RawList {
    Nothing(()),
    Many(Vec<RawSession>),
    One(RawSession),
}

/// One session as Mutagen prints it. Every field is optional.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct RawSession {
    identifier: Option<String>,
    name: Option<String>,
    labels: Option<BTreeMap<String, String>>,
    paused: Option<bool>,
    status: Option<String>,
    alpha: Option<RawEndpoint>,
    beta: Option<RawEndpoint>,
    last_error: Option<String>,
    conflicts: Option<Vec<RawConflict>>,
    /// Conflicts Mutagen left out of `conflicts`.
    excluded_conflicts: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct RawEndpoint {
    protocol: Option<String>,
    user: Option<String>,
    host: Option<String>,
    port: Option<u32>,
    path: Option<String>,
    connected: Option<bool>,
    /// Present while this side receives files.
    staging_progress: Option<RawProgress>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct RawProgress {
    received_files: Option<u64>,
    expected_files: Option<u64>,
}

/// Mutagen names a conflict by its `root` path.
#[derive(Deserialize, Default)]
#[serde(default)]
struct RawConflict {
    root: Option<String>,
}

impl RawEndpoint {
    fn pending(&self) -> Option<u64> {
        self.staging_progress.as_ref().map(|p| {
            p.expected_files
                .unwrap_or(0)
                .saturating_sub(p.received_files.unwrap_or(0))
        })
    }

    /// The endpoint, when it is one the deck makes: a local folder, or an
    /// ssh host with no port.
    fn endpoint(&self) -> Option<Endpoint> {
        let path = self.path.clone().filter(|p| !p.is_empty())?;
        match self.protocol.as_deref()? {
            "local" => Some(Endpoint::Local(PathBuf::from(path))),
            "ssh" if self.port.unwrap_or(0) == 0 => {
                let name = self.host.as_deref().filter(|h| !h.is_empty())?;
                let host = match self.user.as_deref().filter(|u| !u.is_empty()) {
                    Some(user) => format!("{user}@{name}"),
                    None => name.to_owned(),
                };
                Some(Endpoint::Ssh { host, path })
            }
            _ => None,
        }
    }
}

impl RawSession {
    /// The label selector already picks the deck's sessions, and the
    /// workspace when one is given. Mutagen prints the labels of every
    /// session that has them, so this check holds too: a session without
    /// the deck labels is never reported.
    fn belongs_to(&self, workspace: Option<&str>) -> bool {
        self.labels.as_ref().is_some_and(|labels| {
            labels.get("deck").map(String::as_str) == Some("1")
                && labels.get("workspace").is_some_and(|ws| {
                    check_workspace(ws).is_ok() && workspace.is_none_or(|want| want == ws)
                })
        })
    }

    /// A label's value, safe to show.
    fn label(&self, name: &str) -> Option<String> {
        self.labels
            .as_ref()
            .and_then(|labels| labels.get(name))
            .map(|value| clean_line(value, MAX_LABEL))
    }

    fn into_status(self) -> SessionStatus {
        let (spec, host, dest, workspace) = (
            self.label(SPEC_LABEL),
            self.label(HOST_LABEL),
            self.label(DEST_LABEL),
            self.label("workspace"),
        );
        let (alpha, beta) = (
            self.alpha.as_ref().and_then(RawEndpoint::endpoint),
            self.beta.as_ref().and_then(RawEndpoint::endpoint),
        );
        let id = self.identifier.as_deref().and_then(SessionId::parse);
        let name = self.name.or(self.identifier).unwrap_or_default();
        let listed: Vec<String> = self
            .conflicts
            .unwrap_or_default()
            .into_iter()
            .filter_map(|c| c.root)
            .collect();
        let cut = listed.len().saturating_sub(MAX_CONFLICTS) as u64;
        let conflicts = listed
            .into_iter()
            .take(MAX_CONFLICTS)
            .map(|root| Conflict {
                path: show_path(&root),
                root: (root.len() <= MAX_CONFLICT_PATH).then_some(root),
            })
            .collect();
        let pending = match (
            self.alpha.as_ref().and_then(RawEndpoint::pending),
            self.beta.as_ref().and_then(RawEndpoint::pending),
        ) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
        };
        SessionStatus {
            id,
            name: clean_line(&name, MAX_NAME),
            workspace,
            status: clean_line(self.status.as_deref().unwrap_or("unknown"), MAX_STATUS),
            paused: self.paused.unwrap_or(false),
            alpha,
            beta,
            alpha_connected: self.alpha.and_then(|e| e.connected).unwrap_or(false),
            beta_connected: self.beta.and_then(|e| e.connected).unwrap_or(false),
            conflicts,
            more_conflicts: self.excluded_conflicts.unwrap_or(0).saturating_add(cut),
            pending,
            spec,
            host,
            dest,
            last_error: self
                .last_error
                .map(|e| clean_line(&e, MAX_ERROR))
                .filter(|e| !e.is_empty()),
        }
    }
}

/// A path from the host, safe to show: control characters become
/// `\u{…}` and the length is capped. Unlike `clean_line` it keeps runs of
/// spaces, so a normal path stays exactly the same.
fn show_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len().min(MAX_CONFLICT_PATH));
    for c in path.chars() {
        if out.len() >= MAX_CONFLICT_PATH {
            out.push('…');
            break;
        }
        if c.is_control() {
            let _ = write!(out, "\\u{{{:x}}}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{
        Badge, Endpoint, Ensured, Halt, HostKey, SessionKey, Side, SyncMode, ensure, ids,
        needs_rebuild, rebuild,
    };
    use crate::{Policy, PolicyOptions, UserSyncConfig, build_policy, remove_on_laptop, resolve};
    use std::fs;
    use std::time::{Duration, Instant};

    const WATCHING: &str = include_str!("../tests/fixtures/mutagen-list-watching.json");
    const CONFLICTS: &str = include_str!("../tests/fixtures/mutagen-list-conflicts.json");
    const PAUSED: &str = include_str!("../tests/fixtures/mutagen-list-paused.json");
    const HALTED: &str = include_str!("../tests/fixtures/mutagen-list-halted.json");
    const ERROR: &str = include_str!("../tests/fixtures/mutagen-list-error.json");
    const STAGING: &str = include_str!("../tests/fixtures/mutagen-list-staging.json");
    const MIXED: &str = include_str!("../tests/fixtures/mutagen-list-mixed.json");
    /// The `deckspec` label the fixture sessions were made with.
    const FIXTURE_SPEC: &str = "5f0c2a9e41b7d3c8";

    fn policy_with(gitignore: &str) -> (tempfile::TempDir, Policy) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".gitignore"), gitignore).unwrap();
        let policy = build_policy(dir.path(), &PolicyOptions::default()).unwrap();
        (dir, policy)
    }

    fn spec(policy: &Policy) -> SessionSpec<'_> {
        SessionSpec {
            workspace: "t-42".to_owned(),
            alpha: Endpoint::Local(PathBuf::from("/Users/me/code/app")),
            beta: Endpoint::Ssh {
                host: "vps".to_owned(),
                path: "~/work/t-42".to_owned(),
            },
            mode: SyncMode::TwoWaySafe,
            policy,
        }
    }

    fn one(json: &str, workspace: &str) -> SessionStatus {
        let mut sessions = Mutagen::parse_list(json, workspace).unwrap();
        assert_eq!(sessions.len(), 1, "{workspace}: {sessions:?}");
        sessions.remove(0)
    }

    #[test]
    fn create_argv() {
        let (_dir, policy) = policy_with("dist/\n");
        let spec = spec(&policy);
        let key = spec.key().unwrap();
        let args = Mutagen::create_args(&spec).unwrap();
        let host = format!("deckhost={}", HostKey::of("vps").as_str());
        let dest = format!("deckdest={}", key.dest());
        let label = format!("deckspec={}", spec.fingerprint());
        let head = [
            "sync",
            "create",
            "--name",
            "deck-t-42",
            "--label",
            "deck=1",
            "--label",
            "workspace=t-42",
            "--label",
            &host,
            "--label",
            &dest,
            "--label",
            &label,
            "--sync-mode",
            "two-way-safe",
            "--symlink-mode",
            "portable",
            "--no-global-configuration",
            "--max-staging-file-size=512MB",
            "--max-entry-count=200000",
            "--ignore-vcs",
            "--ignore=dist/",
        ];
        assert_eq!(&args[..head.len()], head);
        assert_eq!(
            &args[head.len()..args.len() - 2],
            &policy.mutagen_args()[2..]
        );
        assert_eq!(
            &args[args.len() - 2..],
            ["/Users/me/code/app", "vps:~/work/t-42"]
        );

        // The one-way copy from the host goes the other way, with the same
        // host and destination, so the bootstrap's flush and end pick it.
        let replica = SessionSpec {
            alpha: spec.beta.clone(),
            beta: spec.alpha.clone(),
            mode: SyncMode::OneWayReplica,
            ..spec.clone()
        };
        let replica_args = Mutagen::create_args(&replica).unwrap();
        assert_eq!(replica_args[15], "one-way-replica");
        assert_eq!(replica_args[9..12], args[9..12]);
        assert_ne!(
            replica_args[13], label,
            "the mode is part of the fingerprint"
        );
    }

    #[test]
    fn fingerprint_follows_the_settings() {
        let (_dir, policy) = policy_with("dist/\n");
        let (_other_dir, other_policy) = policy_with("dist/\nout/\n");
        let base = spec(&policy);
        let fp = base.fingerprint();
        assert_eq!(fp.len(), 16);
        assert!(fp.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(fp, spec(&policy).fingerprint(), "the same settings agree");
        let moved = SessionSpec {
            beta: Endpoint::Ssh {
                host: "vps".to_owned(),
                path: "~/work/t-43".to_owned(),
            },
            ..base.clone()
        };
        for changed in [
            spec(&other_policy),
            moved,
            SessionSpec {
                mode: SyncMode::OneWayReplica,
                ..base.clone()
            },
        ] {
            assert_ne!(changed.fingerprint(), fp);
        }
        // The workspace is a label of its own, not part of the settings.
        let renamed = SessionSpec {
            workspace: "t-7".to_owned(),
            ..base.clone()
        };
        assert_eq!(renamed.fingerprint(), fp);
    }

    #[test]
    fn create_refuses_bad_input() {
        let (_dir, policy) = policy_with("");
        let bad_ws = SessionSpec {
            workspace: "T 42".to_owned(),
            ..spec(&policy)
        };
        assert!(Mutagen::create_args(&bad_ws).is_err());
        let bad_host = SessionSpec {
            beta: Endpoint::Ssh {
                host: "-oProxyCommand=sh".to_owned(),
                path: "/w".to_owned(),
            },
            ..spec(&policy)
        };
        assert!(Mutagen::create_args(&bad_host).is_err());
    }

    #[test]
    fn patterns_with_commas_stay_whole() {
        let (_dir, policy) = policy_with("a,b.txt\nsay\"hi\".txt\n");
        let args = Mutagen::create_args(&spec(&policy)).unwrap();
        assert!(
            args.contains(&"--ignore=\"a,b.txt\"".to_owned()),
            "{args:?}"
        );
        assert!(
            args.contains(&"--ignore=\"say\"\"hi\"\".txt\"".to_owned()),
            "{args:?}"
        );
    }

    #[test]
    fn list_and_action_argv() {
        assert_eq!(
            Mutagen::list_args("t-42").unwrap(),
            [
                "sync",
                "list",
                "--label-selector",
                "deck=1,workspace=t-42",
                "--template",
                "{{json .}}"
            ]
        );
        let (_dir, policy) = policy_with("");
        let key = spec(&policy).key().unwrap();
        let (h, d) = (HostKey::of("vps"), key.dest().to_owned());
        for act in [Act::Flush, Act::Pause, Act::Resume, Act::Terminate] {
            assert_eq!(
                Mutagen::act_args(act, Pick::Key(&key)).unwrap(),
                [
                    "sync",
                    act.as_str(),
                    "--label-selector",
                    &format!("deck=1,workspace=t-42,deckhost={},deckdest={d}", h.as_str())
                ]
            );
        }
        let ids = [SessionId::parse("sync_abc").unwrap()];
        assert_eq!(
            Mutagen::act_args(Act::Pause, Pick::Ids(&ids)).unwrap(),
            ["sync", "pause", "--", "sync_abc"]
        );
        assert_eq!(Mutagen::act_args(Act::Pause, Pick::Ids(&[])), None);
        for bad in ["-x", "sync_", "sync_a-b", "other_abc"] {
            assert_eq!(SessionId::parse(bad), None, "{bad}");
        }
        assert_eq!(Mutagen::list_all_args()[3], "deck=1");
        assert!(Mutagen::list_args("x,deck=1").is_err());
        assert!(Mutagen::list_args("").is_err());
    }

    #[test]
    fn a_watching_session_is_synced() {
        let s = one(WATCHING, "t-42");
        assert_eq!(s.name, "deck-t-42");
        assert_eq!(s.status, "watching");
        assert!(!s.paused && s.alpha_connected && s.beta_connected);
        assert_eq!(s.spec.as_deref(), Some(FIXTURE_SPEC));
        assert_eq!(s.pending, None);
        assert_eq!(s.last_error, None);
        assert!(!s.halted());
        assert_eq!(s.badge(), Badge::Synced);
    }

    #[test]
    fn conflicts_are_listed_and_resolvable() {
        let s = one(CONFLICTS, "t-43");
        let paths: Vec<&str> = s.conflicts.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, ["c.txt", "d"]);
        assert_eq!(s.more_conflicts, 0);
        assert_eq!(s.badge(), Badge::Conflicts { n: 2 });
        let removal = resolve(&s.conflicts[1], Side::Alpha).unwrap();
        assert_eq!(removal.side, Side::Beta);
        assert_eq!(removal.rel_path, "d");
    }

    #[test]
    fn a_paused_session_has_no_conflict_list() {
        let s = one(PAUSED, "t-43");
        assert!(s.paused);
        assert_eq!(s.status, "disconnected");
        assert!(!s.alpha_connected && !s.beta_connected);
        assert!(s.conflicts.is_empty());
        assert_eq!(s.badge(), Badge::Paused);
    }

    #[test]
    fn halted_sessions_say_why() {
        for (ws, halt) in [
            ("t-44", Halt::RootEmptied),
            ("t-45", Halt::RootDeleted),
            ("t-46", Halt::RootTypeChanged),
        ] {
            let s = one(HALTED, ws);
            assert!(s.halted(), "{ws}");
            assert_eq!(s.halt(), Some(halt));
            assert_eq!(s.badge(), Badge::Halted { why: halt });
        }
        assert_eq!(
            Halt::from_status("halted-on-something-new"),
            Some(Halt::Other)
        );
        assert_eq!(Halt::from_status("watching"), None);
    }

    #[test]
    fn a_failed_scan_is_an_error() {
        let s = one(ERROR, "t-47");
        assert_eq!(s.status, "waiting-for-rescan");
        assert_eq!(
            s.badge(),
            Badge::Error {
                msg: "beta scan error: unable to open synchronization root: permission denied"
                    .to_owned()
            }
        );
        // An error from an earlier cycle does not hide a session that
        // watches again.
        let recovered = SessionStatus {
            status: "watching".to_owned(),
            ..s
        };
        assert_eq!(recovered.badge(), Badge::Synced);
    }

    #[test]
    fn staging_counts_the_files_still_to_come() {
        let s = one(STAGING, "t-48");
        assert_eq!(s.status, "staging-beta");
        assert_eq!(s.pending, Some(3000 - 546));
        assert_eq!(
            s.badge(),
            Badge::Syncing {
                pending: Some(2454)
            }
        );
    }

    #[test]
    fn a_lost_side_is_offline() {
        let s = SessionStatus {
            status: "connecting-beta".to_owned(),
            beta_connected: false,
            last_error: Some("unable to connect to beta".to_owned()),
            ..one(WATCHING, "t-42")
        };
        assert_eq!(s.badge(), Badge::Offline);
    }

    #[test]
    fn only_deck_sessions_of_the_workspace_are_read() {
        // The mixed list also holds a session with no labels, and one with
        // a workspace label but no `deck=1`.
        let s = one(MIXED, "t-42");
        assert_eq!(s.name, "deck-t-42");
        assert_eq!(one(MIXED, "t-43").conflicts.len(), 2);
        assert!(Mutagen::parse_list(MIXED, "t-8").unwrap().is_empty());
    }

    #[test]
    fn host_labels_tell_whose_session_it_is() {
        let (_dir, policy) = policy_with("");
        let key = spec(&policy).key().unwrap();
        let json = format!(
            r#"[{{"name":"deck-t-42","labels":{{"deck":"1","workspace":"t-42",
                "deckhost":"{}","deckdest":"{}"}}}},
               {{"name":"older","labels":{{"deck":"1","workspace":"t-42"}}}}]"#,
            key.host().as_str(),
            key.dest()
        );
        let sessions = Mutagen::parse_list(&json, "t-42").unwrap();
        assert!(key.owns(&sessions[0]));
        assert!(!key.owns(&sessions[1]), "made by an older deck");
        assert_eq!(sessions[1].host, None);
    }

    #[test]
    fn list_takes_other_shapes() {
        assert_eq!(Mutagen::parse_list("", "t-42").unwrap(), vec![]);
        assert_eq!(Mutagen::parse_list("null\n", "t-42").unwrap(), vec![]);
        assert_eq!(Mutagen::parse_list("[]", "t-42").unwrap(), vec![]);
        let labels = r#""labels":{"deck":"1","workspace":"t-42"}"#;
        let single =
            format!(r#"{{"identifier":"sync_abc","status":"scanning",{labels},"extra":[1,2]}}"#);
        let s = one(&single, "t-42");
        assert_eq!(s.name, "sync_abc");
        assert_eq!(s.status, "scanning");
        assert!(!s.alpha_connected);
        assert_eq!(s.spec, None);
        let bare = one(&format!("[{{{labels}}}]"), "t-42");
        assert_eq!(bare.status, "unknown");
        assert!(Mutagen::parse_list("[{}]", "t-42").unwrap().is_empty());
        assert!(Mutagen::parse_list("not json", "t-42").is_err());
    }

    #[test]
    fn a_long_conflict_list_is_counted() {
        let roots: Vec<String> = (0..MAX_CONFLICTS + 5)
            .map(|i| format!(r#"{{"root":"f{i}"}}"#))
            .collect();
        let json = format!(
            r#"[{{"labels":{{"deck":"1","workspace":"t-42"}},"status":"watching",
                "alpha":{{"connected":true}},"beta":{{"connected":true}},
                "conflicts":[{}],"excludedConflicts":7}}]"#,
            roots.join(",")
        );
        let s = one(&json, "t-42");
        assert_eq!(s.conflicts.len(), MAX_CONFLICTS);
        assert_eq!(s.more_conflicts, 12);
        assert_eq!(
            s.badge(),
            Badge::Conflicts {
                n: MAX_CONFLICTS as u64 + 12
            }
        );
    }

    #[test]
    fn host_text_is_made_safe() {
        let json = r#"[{"name":"deck-t-42","status":"watching\u001b[2J",
            "labels":{"deck":"1","workspace":"t-42","deckspec":"ab\u001bcd"},
            "lastError":"bad\u001b]0;title\u0007 thing\nsecond line",
            "conflicts":[{"root":"evil\u001b[31m\nname"}]}]"#;
        let s = &Mutagen::parse_list(json, "t-42").unwrap()[0];
        assert_eq!(s.status, "watching[2J");
        assert_eq!(
            s.last_error.as_deref(),
            Some("bad]0;title thing second line")
        );
        assert_eq!(s.spec.as_deref(), Some("abcd"));
        assert_eq!(s.conflicts[0].path, "evil\\u{1b}[31m\\u{a}name");
    }

    #[test]
    fn needs_rebuild_compares_the_label() {
        let (_dir, policy) = policy_with("");
        let spec = spec(&policy);
        let s = one(WATCHING, "t-42");
        assert!(needs_rebuild(&s, &spec), "the fixture was made elsewhere");
        let key = spec.key().unwrap();
        let same = SessionStatus {
            spec: Some(spec.fingerprint()),
            host: Some(key.host().as_str().to_owned()),
            dest: Some(key.dest().to_owned()),
            ..s.clone()
        };
        assert!(!needs_rebuild(&same, &spec));
        let unlabeled = SessionStatus {
            spec: None,
            ..same.clone()
        };
        assert!(needs_rebuild(&unlabeled, &spec));
        let older_deck = SessionStatus {
            host: None,
            dest: None,
            ..same
        };
        assert!(needs_rebuild(&older_deck, &spec), "no host labels");
    }

    /// Mutagen with its own data folder and daemon, so a test never sees
    /// the user's sessions. The daemon stops when this is dropped.
    struct Isolated {
        mutagen: Mutagen,
        _data: tempfile::TempDir,
    }

    impl Drop for Isolated {
        fn drop(&mut self) {
            let _ = self.mutagen.run(&["daemon".to_owned(), "stop".to_owned()]);
        }
    }

    fn isolated() -> Option<Isolated> {
        let Some(found) = Mutagen::on_path() else {
            println!("skipped: mutagen is not on PATH");
            return None;
        };
        // A short path: the daemon's socket lives in it.
        let data = tempfile::Builder::new()
            .prefix("deck-mutagen-")
            .tempdir_in("/tmp")
            .unwrap();
        let mutagen = found.with_data_dir(data.path());
        mutagen.ensure_daemon().unwrap();
        mutagen.ensure_daemon().unwrap();
        Some(Isolated {
            mutagen,
            _data: data,
        })
    }

    fn write_files(root: &Path, files: &[(&str, &str)]) {
        for (path, body) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
    }

    /// Wait until `done` holds for the workspace's one session.
    fn wait_for(
        mutagen: &Mutagen,
        workspace: &str,
        done: impl Fn(&SessionStatus) -> bool,
    ) -> SessionStatus {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let sessions = mutagen.list(workspace).unwrap();
            if let [one] = sessions.as_slice() {
                if done(one) {
                    return one.clone();
                }
            }
            assert!(Instant::now() < deadline, "timed out: {sessions:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A real run between two local folders: bootstrap, labels, ignores,
    /// a rebuild when the ignores change, a pause that stays, and a halt
    /// that waits for an explicit rebuild. Needs `mutagen` on PATH.
    #[test]
    fn real_mutagen_ensure() {
        let Some(iso) = isolated() else { return };
        let mutagen = &iso.mutagen;
        let alpha = tempfile::tempdir().unwrap();
        let beta = tempfile::tempdir().unwrap();
        write_files(
            alpha.path(),
            &[
                ("src/main.rs", "fn main() {}\n"),
                ("README.md", "hi\n"),
                (".env", "TOKEN=laptop-only\n"),
                (".env.example", "TOKEN=\n"),
                ("node_modules/x/index.js", "x\n"),
                ("dist/out.js", "built\n"),
                ("notes/todo.txt", "later\n"),
                (".gitignore", "dist/\n"),
            ],
        );
        let policy = build_policy(alpha.path(), &PolicyOptions::default()).unwrap();
        let steady = SessionSpec {
            workspace: "real-ensure".to_owned(),
            alpha: Endpoint::Local(alpha.path().to_path_buf()),
            beta: Endpoint::Local(beta.path().to_path_buf()),
            mode: SyncMode::TwoWaySafe,
            policy: &policy,
        };
        let ws = steady.workspace.as_str();
        let key = steady.key().unwrap();

        assert_eq!(
            ensure(mutagen, &steady, Side::Alpha).unwrap(),
            Ensured::Created
        );
        assert!(beta.path().join("src/main.rs").is_file());
        assert!(beta.path().join(".env.example").is_file());
        assert!(!beta.path().join(".env").exists());
        assert!(!beta.path().join("node_modules").exists());
        assert!(!beta.path().join("dist").exists());
        let s = wait_for(mutagen, ws, |s| s.status == "watching");
        assert_eq!(s.name, "deck-real-ensure");
        assert_eq!(s.spec, Some(steady.fingerprint()));
        assert!(key.owns(&s), "labeled with its host and folders");
        assert_eq!(s.badge(), Badge::Synced);
        assert_eq!(
            ensure(mutagen, &steady, Side::Alpha).unwrap(),
            Ensured::Running
        );

        fs::write(beta.path().join("src/from-host.rs"), "// host\n").unwrap();
        mutagen.act(Act::Flush, Pick::Key(&key)).unwrap();
        assert!(alpha.path().join("src/from-host.rs").is_file());

        // New ignores: the session is made again, and the notes stay home.
        let opts = PolicyOptions {
            user: UserSyncConfig {
                ignore: vec!["notes/".to_owned()],
                allow: vec![],
            },
            ..PolicyOptions::default()
        };
        let narrower = build_policy(alpha.path(), &opts).unwrap();
        let changed = SessionSpec {
            policy: &narrower,
            ..steady.clone()
        };
        assert_eq!(
            ensure(mutagen, &changed, Side::Alpha).unwrap(),
            Ensured::Rebuilt
        );
        let s = wait_for(mutagen, ws, |s| s.status == "watching");
        assert_eq!(s.spec, Some(changed.fingerprint()));
        fs::write(alpha.path().join("notes/new.txt"), "home only\n").unwrap();
        mutagen.act(Act::Flush, Pick::Key(&key)).unwrap();
        assert!(!beta.path().join("notes/new.txt").exists());

        // A paused session stays paused, and tells when it is stale.
        mutagen.act(Act::Pause, Pick::Key(&key)).unwrap();
        assert_eq!(
            ensure(mutagen, &changed, Side::Alpha).unwrap(),
            Ensured::Paused { stale: false }
        );
        assert_eq!(
            ensure(mutagen, &steady, Side::Alpha).unwrap(),
            Ensured::Paused { stale: true }
        );
        assert!(mutagen.list(ws).unwrap()[0].paused);
        mutagen.act(Act::Resume, Pick::Key(&key)).unwrap();
        mutagen.act(Act::Flush, Pick::Key(&key)).unwrap();

        // The host side is emptied: Mutagen halts, and ensure leaves it so.
        for entry in fs::read_dir(beta.path()).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                fs::remove_dir_all(path).unwrap();
            } else {
                fs::remove_file(path).unwrap();
            }
        }
        let _ = mutagen.act(Act::Flush, Pick::Key(&key));
        let s = wait_for(mutagen, ws, SessionStatus::halted);
        assert_eq!(s.halt(), Some(Halt::RootEmptied));
        let err = ensure(mutagen, &changed, Side::Alpha).unwrap_err();
        assert!(matches!(err, SyncError::Halted { .. }), "{err}");
        assert!(mutagen.list(ws).unwrap()[0].halted());
        assert!(alpha.path().join("src/main.rs").is_file());

        // The explicit rebuild from the laptop brings the host back.
        rebuild(mutagen, &changed, Side::Alpha).unwrap();
        assert!(beta.path().join("src/main.rs").is_file());
        assert_eq!(
            wait_for(mutagen, ws, |s| s.status == "watching").badge(),
            Badge::Synced
        );
        mutagen.act(Act::Terminate, Pick::Key(&key)).unwrap();
        assert!(mutagen.list(ws).unwrap().is_empty());
    }

    /// Keep deletes the losing copy and Mutagen carries the winner across.
    /// Needs `mutagen` on PATH.
    #[test]
    fn real_mutagen_conflict_resolution() {
        let Some(iso) = isolated() else { return };
        let mutagen = &iso.mutagen;
        let alpha = tempfile::tempdir().unwrap();
        let beta = tempfile::tempdir().unwrap();
        write_files(alpha.path(), &[("base.txt", "base\n")]);
        let policy = build_policy(alpha.path(), &PolicyOptions::default()).unwrap();
        let steady = SessionSpec {
            workspace: "real-conflict".to_owned(),
            alpha: Endpoint::Local(alpha.path().to_path_buf()),
            beta: Endpoint::Local(beta.path().to_path_buf()),
            mode: SyncMode::TwoWaySafe,
            policy: &policy,
        };
        let ws = steady.workspace.as_str();
        let key = steady.key().unwrap();
        assert_eq!(
            ensure(mutagen, &steady, Side::Alpha).unwrap(),
            Ensured::Created
        );

        // Both sides make the same files while sync is paused.
        mutagen.act(Act::Pause, Pick::Key(&key)).unwrap();
        write_files(
            alpha.path(),
            &[("c.txt", "laptop\n"), ("d/e.txt", "laptop\n")],
        );
        write_files(beta.path(), &[("c.txt", "host\n"), ("d/e.txt", "host\n")]);
        mutagen.act(Act::Resume, Pick::Key(&key)).unwrap();
        mutagen.act(Act::Flush, Pick::Key(&key)).unwrap();
        let s = wait_for(mutagen, ws, |s| s.conflict_count() == 2);
        assert_eq!(s.badge(), Badge::Conflicts { n: 2 });

        let roots = |side: Side| match side {
            Side::Alpha => alpha.path(),
            Side::Beta => beta.path(),
        };
        for conflict in &s.conflicts {
            let keep = if conflict.path == "c.txt" {
                Side::Beta
            } else {
                Side::Alpha
            };
            let removal = resolve(conflict, keep).unwrap();
            assert_eq!(removal.side, keep.other());
            assert!(remove_on_laptop(roots(removal.side), &removal.rel_path).unwrap());
        }
        mutagen.act(Act::Flush, Pick::Key(&key)).unwrap();
        let s = wait_for(mutagen, ws, |s| s.conflict_count() == 0);
        assert_eq!(s.badge(), Badge::Synced);
        for root in [alpha.path(), beta.path()] {
            assert_eq!(fs::read_to_string(root.join("c.txt")).unwrap(), "host\n");
            assert_eq!(
                fs::read_to_string(root.join("d/e.txt")).unwrap(),
                "laptop\n"
            );
        }
        mutagen.act(Act::Terminate, Pick::Key(&key)).unwrap();
    }

    /// A session made for `spec`'s host and folders, labeled as the deck
    /// labels it, but between the two local folders `alpha` and `beta`. It
    /// syncs only on a flush (`no-watch`), so a file that did not move
    /// shows that no flush ran.
    fn create_as(mutagen: &Mutagen, spec: &SessionSpec<'_>, alpha: &Path, beta: &Path) {
        let mut args = Mutagen::create_args(spec).unwrap();
        args.truncate(args.len() - 2);
        for arg in ["--watch-mode", "no-watch"] {
            args.push(arg.to_owned());
        }
        for path in [alpha, beta] {
            args.push(path.to_str().unwrap().to_owned());
        }
        mutagen.run(&args).unwrap();
    }

    /// A switch from host A to host B pauses A's session and never flushes
    /// it; from B, A's session of the same workspace id is never resumed or
    /// flushed, and Remove old sync ends it with no flush; local mode
    /// pauses every deck session. The app does the same: it reads every
    /// deck session and acts on the ids it picked. Needs `mutagen` on PATH.
    #[test]
    fn real_mutagen_host_switch_pauses_the_old_host() {
        let Some(iso) = isolated() else { return };
        let mutagen = &iso.mutagen;
        let root = tempfile::tempdir().unwrap();
        let folder = |name: &str| {
            let path = root.path().join(name);
            fs::create_dir(&path).unwrap();
            path
        };
        let (laptop_a, host_a) = (folder("laptop-a"), folder("host-a"));
        let (laptop_b, host_b) = (folder("laptop-b"), folder("host-b"));
        let policy = build_policy(&laptop_a, &PolicyOptions::default()).unwrap();
        let made_for = |host: &str, laptop: &Path| SessionSpec {
            workspace: "ws-1".to_owned(),
            alpha: Endpoint::Local(laptop.to_path_buf()),
            beta: Endpoint::Ssh {
                host: host.to_owned(),
                path: "~/cyberspace/work/ws-1".to_owned(),
            },
            mode: SyncMode::TwoWaySafe,
            policy: &policy,
        };
        let on_a = made_for("me@vps-a", &laptop_a);
        let on_b = made_for("me@vps-b", &laptop_b);
        create_as(mutagen, &on_a, &laptop_a, &host_a);
        create_as(mutagen, &on_b, &laptop_b, &host_b);
        let (key_a, key_b) = (on_a.key().unwrap(), on_b.key().unwrap());
        let listed = mutagen.list_all().unwrap();
        assert_eq!(listed.len(), 2, "{listed:?}");
        for key in [&key_a, &key_b] {
            assert_eq!(listed.iter().filter(|s| key.owns(s)).count(), 1);
        }
        let state = |key: &SessionKey| {
            mutagen
                .list_all()
                .unwrap()
                .into_iter()
                .find(|s| key.owns(s))
                .unwrap()
        };

        // Work on the laptop that A has not had yet, then the switch to B.
        fs::write(laptop_a.join("work.txt"), "laptop\n").unwrap();
        let others = ids(listed
            .iter()
            .filter(|s| s.runs() && !s.made_for(key_b.host())));
        mutagen.act(Act::Pause, Pick::Ids(&others)).unwrap();
        assert!(state(&key_a).paused, "the old host's session is paused");
        assert!(!state(&key_b).paused, "the new host's session runs");
        assert!(
            !host_a.join("work.txt").exists(),
            "no flush to the old host"
        );
        assert_eq!(
            fs::read_to_string(laptop_a.join("work.txt")).unwrap(),
            "laptop\n"
        );

        // B's resume and flush pick only B's session.
        fs::write(laptop_b.join("b.txt"), "b\n").unwrap();
        mutagen.act(Act::Resume, Pick::Key(&key_b)).unwrap();
        mutagen.act(Act::Flush, Pick::Key(&key_b)).unwrap();
        assert!(host_b.join("b.txt").is_file());
        assert!(state(&key_a).paused);
        assert!(!host_a.join("work.txt").exists());

        // Remove old sync: A's session ends with no flush, and its folders
        // keep their files.
        let old = ids(mutagen
            .list("ws-1")
            .unwrap()
            .iter()
            .filter(|s| !key_b.owns(s)));
        mutagen.act(Act::Terminate, Pick::Ids(&old)).unwrap();
        let left = mutagen.list("ws-1").unwrap();
        assert!(
            matches!(left.as_slice(), [one] if key_b.owns(one)),
            "{left:?}"
        );
        assert!(laptop_a.join("work.txt").is_file());
        assert!(!host_a.join("work.txt").exists());

        // Local mode has no host: every deck session pauses.
        let all = ids(&mutagen.list_all().unwrap());
        mutagen.act(Act::Pause, Pick::Ids(&all)).unwrap();
        assert!(state(&key_b).paused);
        mutagen.act(Act::Terminate, Pick::Key(&key_b)).unwrap();
    }

    /// A session an older deck made without host labels is still this
    /// workspace's when its own endpoints are: the next start flushes it,
    /// ends it, and makes a labeled one. Needs `mutagen` on PATH.
    #[test]
    fn real_mutagen_adopts_an_older_decks_session() {
        let Some(iso) = isolated() else { return };
        let mutagen = &iso.mutagen;
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let (laptop, host) = (root.join("laptop"), root.join("host"));
        for dir in [&laptop, &host] {
            fs::create_dir(dir).unwrap();
        }
        let policy = build_policy(&laptop, &PolicyOptions::default()).unwrap();
        let steady = SessionSpec {
            workspace: "ws-2".to_owned(),
            alpha: Endpoint::Local(laptop.clone()),
            beta: Endpoint::Local(host.clone()),
            mode: SyncMode::TwoWaySafe,
            policy: &policy,
        };
        // Made as an older deck made it: no host labels, and it syncs only
        // on a flush.
        let mut args: Vec<String> = Mutagen::create_args(&steady)
            .unwrap()
            .into_iter()
            .filter(|a| !a.starts_with("deckhost=") && !a.starts_with("deckdest="))
            .collect();
        args.dedup_by(|a, b| a == "--label" && b == "--label");
        args.splice(
            args.len() - 2..args.len() - 2,
            ["--watch-mode".to_owned(), "no-watch".to_owned()],
        );
        mutagen.run(&args).unwrap();
        let key = steady.key().unwrap();
        let older = mutagen.list("ws-2").unwrap();
        assert!(
            matches!(older.as_slice(), [one] if one.legacy() && key.owns(one)),
            "{older:?}"
        );

        // The host's last change comes across before the session ends.
        fs::write(host.join("late.txt"), "from the host\n").unwrap();
        assert_eq!(
            ensure(mutagen, &steady, Side::Alpha).unwrap(),
            Ensured::Rebuilt
        );
        assert!(laptop.join("late.txt").is_file());
        let now = wait_for(mutagen, "ws-2", |s| s.status == "watching");
        assert!(!now.legacy() && key.owns(&now));
        mutagen.act(Act::Terminate, Pick::Key(&key)).unwrap();
    }
}
