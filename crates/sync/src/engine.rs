//! The sync engine seen by the rest of the deck (SPEC 9.1 to 9.3).
//!
//! The app reaches sync only through [`SyncEngine`]. Mutagen is the one
//! engine ([`crate::Mutagen`]). Every session belongs to one workspace and
//! one destination, the host and both folders, and carries them as labels
//! ([`SessionKey`]), so the deck acts on its own sessions only and never on
//! a session made for another host.

use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::SyncError;
use crate::policy::Policy;

/// The longest workspace id a session takes. Mutagen label values hold at
/// most 63 characters.
const MAX_WORKSPACE: usize = 63;
/// The longest ssh host (with an optional `user@`).
const MAX_HOST: usize = 255;
/// The longest endpoint path.
const MAX_PATH: usize = 4096;
/// How every session handles symbolic links (SPEC 9.11): only relative
/// links that stay inside the root sync.
pub(crate) const SYMLINK_MODE: &str = "portable";
/// Limits every session gets, so a host cannot fill the laptop's disk: the
/// largest file it stages and the most files and folders it keeps.
pub(crate) const LIMITS: [&str; 2] = ["--max-staging-file-size=512MB", "--max-entry-count=200000"];
/// The label that holds [`SessionSpec::fingerprint`].
pub(crate) const SPEC_LABEL: &str = "deckspec";
/// The label that holds [`HostKey`].
pub(crate) const HOST_LABEL: &str = "deckhost";
/// The label that holds the destination of a [`SessionKey`].
pub(crate) const DEST_LABEL: &str = "deckdest";

/// How a session moves changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SyncMode {
    /// Both sides edit. A file changed on both sides is a conflict, and
    /// neither copy is overwritten. The steady mode.
    TwoWaySafe,
    /// Beta becomes an exact copy of alpha. Only for the bootstrap.
    OneWayReplica,
}

impl SyncMode {
    /// The name Mutagen uses.
    pub fn as_str(self) -> &'static str {
        match self {
            SyncMode::TwoWaySafe => "two-way-safe",
            SyncMode::OneWayReplica => "one-way-replica",
        }
    }
}

/// One side of a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Endpoint {
    /// A folder on this machine: an absolute path.
    Local(PathBuf),
    /// A folder on an ssh host. `host` is an ssh host or alias, with an
    /// optional `user@`. `path` is absolute or starts with `~/`.
    Ssh { host: String, path: String },
}

impl Endpoint {
    /// The endpoint as Mutagen takes it: the local path, or `host:path`.
    /// Fails when the endpoint is not valid.
    pub fn to_url(&self) -> Result<String, SyncError> {
        match self {
            Endpoint::Local(path) => {
                let text = path
                    .to_str()
                    .ok_or_else(|| bad_endpoint(&path.to_string_lossy(), "not UTF-8"))?;
                check_local(path, text)?;
                Ok(text.to_owned())
            }
            Endpoint::Ssh { host, path } => {
                check_host(host)?;
                check_remote_path(path)?;
                Ok(format!("{host}:{path}"))
            }
        }
    }
}

fn bad_endpoint(value: &str, reason: &'static str) -> SyncError {
    SyncError::Endpoint {
        value: value.to_owned(),
        reason,
    }
}

fn check_local(path: &std::path::Path, text: &str) -> Result<(), SyncError> {
    if !path.is_absolute() {
        return Err(bad_endpoint(text, "the path must be absolute"));
    }
    if path.parent().is_none() {
        return Err(bad_endpoint(text, "the root folder cannot sync"));
    }
    if text.len() > MAX_PATH || text.chars().any(char::is_control) {
        return Err(bad_endpoint(
            text,
            "the path is too long or holds a control character",
        ));
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(bad_endpoint(text, "the path must not hold . or .."));
    }
    Ok(())
}

/// An ssh host: letters, digits, `.`, `_`, `-`, and one optional `@`
/// between a user and a host. Never starts with `-`, so ssh cannot read
/// it as an option.
fn check_host(host: &str) -> Result<(), SyncError> {
    let ok = !host.is_empty()
        && host.len() <= MAX_HOST
        && !host.starts_with('-')
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._@-".contains(&b))
        && match host.split_once('@') {
            Some((user, name)) => {
                !user.is_empty()
                    && !name.is_empty()
                    && !name.contains('@')
                    && !name.starts_with('-')
            }
            None => true,
        };
    if ok {
        Ok(())
    } else {
        Err(bad_endpoint(host, "not a valid ssh host"))
    }
}

/// A folder on the host: absolute, or under the home folder (`~/…`). Not
/// the root or the home folder itself, with no `.`, `..` or empty parts.
fn check_remote_path(path: &str) -> Result<(), SyncError> {
    let rest = if let Some(rest) = path.strip_prefix("~/") {
        rest
    } else if let Some(rest) = path.strip_prefix('/') {
        rest
    } else {
        return Err(bad_endpoint(path, "the path must start with / or ~/"));
    };
    if rest.is_empty() {
        return Err(bad_endpoint(path, "the root or home folder cannot sync"));
    }
    if path.len() > MAX_PATH || path.chars().any(char::is_control) {
        return Err(bad_endpoint(
            path,
            "the path is too long or holds a control character",
        ));
    }
    if rest
        .split('/')
        .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err(bad_endpoint(
            path,
            "the path must not hold ., .. or empty parts",
        ));
    }
    Ok(())
}

/// Check a workspace id before it names a session or a label: a slug
/// (`deck_proto::ids::check_slug`) of at most 63 characters that ends
/// with a letter or digit, as Mutagen labels need.
pub(crate) fn check_workspace(workspace: &str) -> Result<(), SyncError> {
    deck_proto::ids::check_slug("workspace", workspace, MAX_WORKSPACE)?;
    if workspace.ends_with('-') {
        return Err(deck_proto::IdError::Name {
            kind: "workspace",
            value: workspace.to_owned(),
        }
        .into());
    }
    Ok(())
}

/// 16 hex characters of a hash of `parts`, each ended by a zero byte.
fn short_hash<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.as_bytes());
        hash.update([0]);
    }
    crate::hex(&hash.finalize()[..8])
}

/// The host as ssh matches it: the name in lowercase, the user (which can
/// be case sensitive) as it is.
fn normal_host(host: &str) -> String {
    let host = host.trim();
    match host.split_once('@') {
        Some((user, name)) => format!("{user}@{}", name.to_ascii_lowercase()),
        None => host.to_ascii_lowercase(),
    }
}

/// Which host a session syncs with: the label `deckhost`. It is 16 hex
/// characters of a hash of the host as ssh takes it (`user@name` or a
/// `Host` alias), normalized as ssh matches it. A session between two
/// folders on this machine has the key of no host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostKey(String);

impl HostKey {
    /// The key of the ssh host `host`.
    pub fn of(host: &str) -> HostKey {
        HostKey(short_hash(["deckhost-1", "ssh", &normal_host(host)]))
    }

    /// The key of a session with no host: two folders on this machine.
    fn none() -> HostKey {
        HostKey(short_hash(["deckhost-1", "local"]))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Where the sessions of one workspace sync: a host and both folders. The
/// labels `workspace`, `deckhost` and `deckdest` hold it. A session of the
/// same workspace id made for another host or other folders is never
/// owned: it belongs to a host you left, or to another deck's workspace of
/// that id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionKey {
    workspace: String,
    host: HostKey,
    /// 16 hex characters of a hash of the host and both folders.
    dest: String,
}

impl SessionKey {
    /// The key of the session of `workspace` between `alpha` and `beta`, in
    /// either order: the one-way copy of a bootstrap from the host has the
    /// key of the steady session.
    pub fn new(
        workspace: &str,
        alpha: &Endpoint,
        beta: &Endpoint,
    ) -> Result<SessionKey, SyncError> {
        check_workspace(workspace)?;
        let end = |e: &Endpoint| match e {
            Endpoint::Local(path) => ("local", None, path.to_string_lossy().into_owned()),
            Endpoint::Ssh { host, path } => ("ssh", Some(normal_host(host)), path.clone()),
        };
        let mut ends = [end(alpha), end(beta)];
        ends.sort();
        let host = ends
            .iter()
            .find_map(|(_, host, _)| host.as_deref())
            .map_or_else(HostKey::none, HostKey::of);
        let mut parts = vec!["deckdest-1", host.as_str()];
        for (kind, host, path) in &ends {
            parts.extend([*kind, host.as_deref().unwrap_or(""), path.as_str()]);
        }
        Ok(SessionKey {
            workspace: workspace.to_owned(),
            dest: short_hash(parts),
            host,
        })
    }

    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    pub fn host(&self) -> &HostKey {
        &self.host
    }

    /// The `deckdest` label's value: a hash of the host and both folders.
    pub fn dest(&self) -> &str {
        &self.dest
    }

    /// Whether `session` was made for this workspace, host and folders: by
    /// its labels, or, for a session an older deck made without them, by
    /// its own endpoints.
    pub fn owns(&self, session: &SessionStatus) -> bool {
        session.workspace.as_deref() == Some(self.workspace.as_str())
            && session
                .bound()
                .is_some_and(|(host, dest)| host == self.host.0 && dest == self.dest)
    }
}

/// Mutagen's id of one session: `sync_` and letters and digits. Checked
/// when read, so it is safe in an argv.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionId(String);

impl SessionId {
    /// The id when `raw` is one.
    pub fn parse(raw: &str) -> Option<SessionId> {
        let ok = raw.len() <= 100
            && raw.strip_prefix("sync_").is_some_and(|rest| {
                !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric())
            });
        ok.then(|| SessionId(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The ids of `sessions` that Mutagen gave one.
pub fn ids<'a>(sessions: impl IntoIterator<Item = &'a SessionStatus>) -> Vec<SessionId> {
    sessions.into_iter().filter_map(|s| s.id.clone()).collect()
}

/// What a call does to the sessions it picks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// Wait until a full sync cycle has run.
    Flush,
    Pause,
    Resume,
    /// End and remove the sessions. Files stay as they are.
    Terminate,
}

impl Act {
    pub fn as_str(self) -> &'static str {
        match self {
            Act::Flush => "flush",
            Act::Pause => "pause",
            Act::Resume => "resume",
            Act::Terminate => "terminate",
        }
    }
}

/// The sessions a call acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick<'a> {
    /// The labeled sessions of one workspace, host and both folders.
    Key(&'a SessionKey),
    /// These sessions, from a list read just before. None: nothing runs.
    Ids(&'a [SessionId]),
}

/// Everything needed to create one session.
#[derive(Debug, Clone)]
pub struct SessionSpec<'a> {
    /// The workspace id: a slug, at most 63 characters.
    pub workspace: String,
    /// The laptop folder in the steady session.
    pub alpha: Endpoint,
    /// The host workdir in the steady session.
    pub beta: Endpoint,
    pub mode: SyncMode,
    pub policy: &'a Policy,
}

impl SessionSpec<'_> {
    /// A short hash (16 hex characters) of everything Mutagen fixes when it
    /// makes a session: both endpoints, the mode, the symlink mode and the
    /// ignore flags. It is the session label `deckspec=<fingerprint>`, so a
    /// later start can tell that the settings changed.
    ///
    /// The ignores are hashed in their order, not sorted: a later pattern
    /// wins, so two lists with the same patterns in another order can
    /// match other files. The policy makes them in a fixed order.
    pub fn fingerprint(&self) -> String {
        let mut hash = Sha256::new();
        let mut part = |text: &str| {
            hash.update(text.as_bytes());
            hash.update([0]);
        };
        part("deckspec-1");
        for endpoint in [&self.alpha, &self.beta] {
            match endpoint {
                Endpoint::Local(path) => {
                    part("local");
                    part(&path.to_string_lossy());
                }
                Endpoint::Ssh { host, path } => {
                    part("ssh");
                    part(host);
                    part(path);
                }
            }
        }
        part(self.mode.as_str());
        part(SYMLINK_MODE);
        for limit in LIMITS {
            part(limit);
        }
        for arg in self.policy.mutagen_args() {
            part(&arg);
        }
        crate::hex(&hash.finalize()[..8])
    }

    /// The key of the session: its workspace, host and folders.
    pub fn key(&self) -> Result<SessionKey, SyncError> {
        SessionKey::new(&self.workspace, &self.alpha, &self.beta)
    }
}

/// A file that changed on both sides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Conflict {
    /// Relative to the sync root, safe to show. Control characters are
    /// shown as `\u{…}`.
    pub path: String,
    /// The path as the engine gave it, for [`crate::resolve`]. `None` when
    /// it is too long to act on.
    #[serde(skip)]
    pub(crate) root: Option<String>,
}

/// The state of one session, as the engine reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionStatus {
    /// The engine's id; `None` when it gave none that looks right.
    pub id: Option<SessionId>,
    pub name: String,
    /// The `workspace` label.
    pub workspace: Option<String>,
    /// The engine's own word, like `watching`, `staging-beta` or
    /// `halted-on-root-emptied`.
    pub status: String,
    pub paused: bool,
    /// Where each side is, as the engine reports it; `None` when it says
    /// nothing the deck makes (a port, another protocol).
    pub alpha: Option<Endpoint>,
    pub beta: Option<Endpoint>,
    pub alpha_connected: bool,
    pub beta_connected: bool,
    pub conflicts: Vec<Conflict>,
    /// Conflicts that exist but are not in `conflicts`: the engine or the
    /// deck cut the list.
    pub more_conflicts: u64,
    /// Files still to receive while a side is staging; `None` when no side
    /// is.
    pub pending: Option<u64>,
    /// The `deckspec` label: the [`SessionSpec::fingerprint`] the session
    /// was made with.
    pub spec: Option<String>,
    /// The `deckhost` label: the [`HostKey`] the session was made for.
    /// `None` for a session made by an older deck.
    pub host: Option<String>,
    /// The `deckdest` label: the host and both folders it was made for.
    pub dest: Option<String>,
    pub last_error: Option<String>,
}

/// Why the engine stopped a session to protect a sync root (SPEC 9.10).
/// It never clears on its own: only [`rebuild`] goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Halt {
    /// One side's folder was emptied while the other still had files.
    RootEmptied,
    /// One side's folder was deleted.
    RootDeleted,
    /// One side's folder became a file, or the other way round.
    RootTypeChanged,
    /// A halt this deck does not know by name.
    Other,
}

impl Halt {
    /// The halt that a status word names, if any.
    pub fn from_status(status: &str) -> Option<Halt> {
        match status {
            "halted-on-root-emptied" => Some(Halt::RootEmptied),
            "halted-on-root-deletion" => Some(Halt::RootDeleted),
            "halted-on-root-type-change" => Some(Halt::RootTypeChanged),
            other if other.starts_with("halted") => Some(Halt::Other),
            _ => None,
        }
    }
}

impl std::fmt::Display for Halt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Halt::RootEmptied => "one side's folder was emptied",
            Halt::RootDeleted => "one side's folder was deleted",
            Halt::RootTypeChanged => "one side's folder is no longer a folder",
            Halt::Other => "the engine stopped it to protect a folder",
        })
    }
}

/// The one badge a workspace shows for its sync (SPEC 9.8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "badge", rename_all = "kebab-case")]
pub enum Badge {
    /// Both sides agree and the engine watches for changes.
    Synced,
    /// A cycle runs. `pending` counts the files still to receive, when the
    /// engine says.
    Syncing { pending: Option<u64> },
    /// A side cannot be reached: the laptop sleeps or is off the network.
    Offline,
    /// Files changed on both sides.
    Conflicts { n: u64 },
    /// Paused on purpose (a branch switch, or by hand).
    Paused,
    /// The engine stopped the session to protect a folder. Only an
    /// explicit rebuild goes on.
    Halted { why: Halt },
    /// The last cycle failed.
    Error { msg: String },
}

impl SessionStatus {
    /// Made by an older deck, before the host labels.
    pub fn legacy(&self) -> bool {
        self.host.is_none() && self.dest.is_none()
    }

    /// Neither paused nor halted: it moves files.
    pub fn runs(&self) -> bool {
        !self.paused && !self.halted()
    }

    /// The host key and destination the session was made for: its labels,
    /// or, for a session of an older deck, what its own endpoints give.
    pub fn bound(&self) -> Option<(String, String)> {
        match (&self.host, &self.dest) {
            (Some(host), Some(dest)) => Some((host.clone(), dest.clone())),
            (None, None) => {
                let ws = self.workspace.as_deref()?;
                let key = SessionKey::new(ws, self.alpha.as_ref()?, self.beta.as_ref()?).ok()?;
                Some((key.host.0, key.dest))
            }
            _ => None,
        }
    }

    /// Whether the session syncs with `host`.
    pub fn made_for(&self, host: &HostKey) -> bool {
        self.bound().is_some_and(|(h, _)| h == host.0)
    }

    /// The laptop folder: the local side of a session with one host.
    pub fn laptop(&self) -> Option<&Path> {
        match (&self.alpha, &self.beta) {
            (Some(Endpoint::Local(path)), Some(Endpoint::Ssh { .. }))
            | (Some(Endpoint::Ssh { .. }), Some(Endpoint::Local(path))) => Some(path),
            _ => None,
        }
    }

    /// Why the engine halted the session, if it did.
    pub fn halt(&self) -> Option<Halt> {
        Halt::from_status(&self.status)
    }

    /// Whether the engine halted the session. A halted session never
    /// recovers on its own; the caller must call [`rebuild`].
    pub fn halted(&self) -> bool {
        self.halt().is_some()
    }

    /// All conflicts, listed or not.
    pub fn conflict_count(&self) -> u64 {
        (self.conflicts.len() as u64).saturating_add(self.more_conflicts)
    }

    /// The badge to show. A halt comes first because it needs the user,
    /// then a pause, a lost connection, a failed cycle, conflicts, and a
    /// running cycle. An old error while the session watches is history.
    pub fn badge(&self) -> Badge {
        if let Some(why) = self.halt() {
            return Badge::Halted { why };
        }
        if self.paused {
            return Badge::Paused;
        }
        if !(self.alpha_connected && self.beta_connected) {
            return Badge::Offline;
        }
        let watching = self.status == "watching";
        if let Some(msg) = self.last_error.as_ref().filter(|_| !watching) {
            return Badge::Error { msg: msg.clone() };
        }
        match self.conflict_count() {
            0 if watching => Badge::Synced,
            0 => Badge::Syncing {
                pending: self.pending,
            },
            n => Badge::Conflicts { n },
        }
    }
}

/// A sync engine. Each call acts on deck sessions only.
pub trait SyncEngine {
    /// Create a session for `spec.workspace`, labeled with its key.
    fn create(&self, spec: &SessionSpec<'_>) -> Result<(), SyncError>;
    /// Every session of a workspace, of any host and folders: tell them
    /// apart with [`SessionKey::owns`].
    fn list(&self, workspace: &str) -> Result<Vec<SessionStatus>, SyncError>;
    /// Every deck session, of every workspace.
    fn list_all(&self) -> Result<Vec<SessionStatus>, SyncError>;
    /// Flush, pause, resume or end the sessions `pick` names.
    fn act(&self, act: Act, pick: Pick<'_>) -> Result<(), SyncError>;
}

/// A side of the steady session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    /// The laptop folder.
    Alpha,
    /// The host workdir.
    Beta,
}

impl Side {
    /// The other side.
    pub fn other(self) -> Side {
        match self {
            Side::Alpha => Side::Beta,
            Side::Beta => Side::Alpha,
        }
    }
}

/// One step of a bootstrap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Step {
    /// Create a session in `mode`, with `from` as its alpha (the source).
    Create {
        mode: SyncMode,
        from: Side,
    },
    Flush,
    Terminate,
}

/// The steps of a bootstrap (SPEC 9.3). The side that holds the content
/// goes first: a one-way replica from that side, a flush, terminate, then
/// the steady two-way session. So the first two-way scan sees two equal
/// trees and finds no false conflicts.
pub fn bootstrap_steps(first: Side) -> Vec<Step> {
    vec![
        Step::Create {
            mode: SyncMode::OneWayReplica,
            from: first,
        },
        Step::Flush,
        Step::Terminate,
        Step::Create {
            mode: SyncMode::TwoWaySafe,
            from: Side::Alpha,
        },
    ]
}

/// Run the bootstrap of [`bootstrap_steps`] on `engine`. `steady` gives
/// the workspace, both endpoints and the ignore rules of the steady
/// session; the steps set the mode.
///
/// When a step fails while the one-way replica exists, the replica is
/// terminated before the error returns: a replica left running would
/// keep overwriting its target.
pub fn run_bootstrap(
    engine: &dyn SyncEngine,
    steady: &SessionSpec<'_>,
    first: Side,
) -> Result<(), SyncError> {
    let key = steady.key()?;
    let mut replica_live = false;
    for step in bootstrap_steps(first) {
        let result = match step {
            Step::Create { mode, from } => {
                let (alpha, beta) = match from {
                    Side::Alpha => (&steady.alpha, &steady.beta),
                    Side::Beta => (&steady.beta, &steady.alpha),
                };
                let spec = SessionSpec {
                    workspace: steady.workspace.clone(),
                    alpha: alpha.clone(),
                    beta: beta.clone(),
                    mode,
                    policy: steady.policy,
                };
                let created = engine.create(&spec);
                replica_live = created.is_ok() && mode == SyncMode::OneWayReplica;
                created
            }
            Step::Flush => engine.act(Act::Flush, Pick::Key(&key)),
            Step::Terminate => {
                let ended = engine.act(Act::Terminate, Pick::Key(&key));
                if ended.is_ok() {
                    replica_live = false;
                }
                ended
            }
        };
        if let Err(err) = result {
            if replica_live {
                // The first error is the one to report. A failed cleanup
                // shows in the next list.
                let _ = engine.act(Act::Terminate, Pick::Key(&key));
            }
            return Err(err);
        }
    }
    Ok(())
}

/// Whether a session was made from other settings than `spec`: its
/// `deckspec` label differs or is missing, or an older deck made it
/// without host labels. `spec` is the steady session's (mode
/// `two-way-safe`), as [`ensure`] checks it.
pub fn needs_rebuild(status: &SessionStatus, spec: &SessionSpec<'_>) -> bool {
    status.legacy() || status.spec.as_deref() != Some(spec.fingerprint().as_str())
}

/// What [`ensure`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum Ensured {
    /// There was no session: the bootstrap made one.
    Created,
    /// The session was made from other settings: it was flushed, ended,
    /// and made again with the bootstrap from the laptop.
    Rebuilt,
    /// The session matches the settings; nothing changed.
    Running,
    /// The session is paused and stays paused: the app paused it on
    /// purpose. `stale` when it was made from other settings, so it needs a
    /// rebuild before it runs again.
    Paused { stale: bool },
}

/// Make sure the steady session of `spec.workspace` exists and matches
/// `spec`. `spec.mode` is not read: the steady session is always
/// `two-way-safe`.
///
/// Only the sessions of `spec`'s host and folders count ([`SessionKey`]),
/// an older deck's unlabeled one included when its own endpoints are
/// these. A session of the same workspace id made for another host or
/// other folders that still runs is paused, never flushed, and stays until
/// you end it.
///
/// - No session: the bootstrap runs, from `first` (SPEC 9.3).
/// - A halted session: an error, and the session is left as it is. Only
///   the user can choose [`rebuild`] (SPEC 9.10).
/// - A paused session stays paused.
/// - Other settings (another `deckspec` label, an older deck's session, or
///   more than one session): a flush brings both sides level, then the
///   session is made again from the laptop. With conflicts it stops with an
///   error instead, because the one-way copy would overwrite the host's
///   side of each conflict.
pub fn ensure(
    engine: &dyn SyncEngine,
    spec: &SessionSpec<'_>,
    first: Side,
) -> Result<Ensured, SyncError> {
    let steady = SessionSpec {
        mode: SyncMode::TwoWaySafe,
        ..spec.clone()
    };
    let key = steady.key()?;
    let (sessions, old): (Vec<SessionStatus>, Vec<SessionStatus>) = engine
        .list(&steady.workspace)?
        .into_iter()
        .partition(|s| key.owns(s));
    engine.act(Act::Pause, Pick::Ids(&ids(old.iter().filter(|s| s.runs()))))?;
    if let Some(halt) = sessions.iter().find_map(SessionStatus::halt) {
        return Err(SyncError::Halted {
            workspace: steady.workspace,
            halt,
        });
    }
    let stale = match sessions.as_slice() {
        [] => {
            run_bootstrap(engine, &steady, first)?;
            return Ok(Ensured::Created);
        }
        [one] => needs_rebuild(one, &steady),
        _ => true,
    };
    if sessions.iter().any(|s| s.paused) {
        return Ok(Ensured::Paused { stale });
    }
    if !stale {
        return Ok(Ensured::Running);
    }
    let conflicts = sessions.iter().map(SessionStatus::conflict_count).sum();
    if conflicts > 0 {
        return Err(SyncError::ConflictsBlockRebuild {
            workspace: steady.workspace,
            conflicts,
        });
    }
    let own = ids(&sessions);
    engine.act(Act::Flush, Pick::Ids(&own))?;
    engine.act(Act::Terminate, Pick::Ids(&own))?;
    run_bootstrap(engine, &steady, Side::Alpha)?;
    Ok(Ensured::Rebuilt)
}

/// End every session of `spec`'s key and make the steady session again
/// with the bootstrap from `first`. The explicit way on after a halt, or
/// for a workspace whose only session was made for another host: the side
/// that still holds the files goes first. An older deck's session of this
/// host and these folders that still runs is flushed first, since it holds
/// the host's last changes. A session of the same workspace id made for
/// another host or other folders is paused, never flushed or ended.
/// `spec.mode` is not read.
pub fn rebuild(
    engine: &dyn SyncEngine,
    spec: &SessionSpec<'_>,
    first: Side,
) -> Result<(), SyncError> {
    let key = spec.key()?;
    let (own, old): (Vec<SessionStatus>, Vec<SessionStatus>) = engine
        .list(&spec.workspace)?
        .into_iter()
        .partition(|s| key.owns(s));
    let legacy = ids(own.iter().filter(|s| s.legacy() && s.runs()));
    engine.act(Act::Flush, Pick::Ids(&legacy))?;
    engine.act(Act::Terminate, Pick::Ids(&ids(&own)))?;
    engine.act(Act::Pause, Pick::Ids(&ids(old.iter().filter(|s| s.runs()))))?;
    run_bootstrap(engine, spec, first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PolicyOptions, build_policy};
    use std::cell::RefCell;

    #[test]
    fn steps_in_order() {
        assert_eq!(
            bootstrap_steps(Side::Alpha),
            vec![
                Step::Create {
                    mode: SyncMode::OneWayReplica,
                    from: Side::Alpha
                },
                Step::Flush,
                Step::Terminate,
                Step::Create {
                    mode: SyncMode::TwoWaySafe,
                    from: Side::Alpha
                },
            ]
        );
        assert_eq!(
            bootstrap_steps(Side::Beta)[0],
            Step::Create {
                mode: SyncMode::OneWayReplica,
                from: Side::Beta
            }
        );
        assert_eq!(
            bootstrap_steps(Side::Beta)[3],
            Step::Create {
                mode: SyncMode::TwoWaySafe,
                from: Side::Alpha
            }
        );
    }

    /// An engine that records each call, fails the call named in `fail`,
    /// and lists `sessions`.
    #[derive(Default)]
    struct Fake {
        calls: RefCell<Vec<String>>,
        fail: Option<&'static str>,
        sessions: Vec<SessionStatus>,
    }

    impl Fake {
        fn record(&self, call: String) -> Result<(), SyncError> {
            let action = call.split(' ').next().unwrap_or_default().to_owned();
            self.calls.borrow_mut().push(call);
            if self.fail == Some(action.as_str()) {
                Err(SyncError::Mutagen {
                    command: "test".to_owned(),
                    detail: action,
                })
            } else {
                Ok(())
            }
        }
    }

    impl SyncEngine for Fake {
        fn create(&self, spec: &SessionSpec<'_>) -> Result<(), SyncError> {
            let call = format!(
                "create {} {} {} {}",
                spec.workspace,
                spec.mode.as_str(),
                spec.alpha.to_url()?,
                spec.beta.to_url()?
            );
            self.record(call)
        }
        fn list(&self, _: &str) -> Result<Vec<SessionStatus>, SyncError> {
            Ok(self.sessions.clone())
        }
        fn list_all(&self) -> Result<Vec<SessionStatus>, SyncError> {
            Ok(self.sessions.clone())
        }
        fn act(&self, act: Act, pick: Pick<'_>) -> Result<(), SyncError> {
            let what = match pick {
                Pick::Key(key) => key.workspace().to_owned(),
                Pick::Ids([]) => return Ok(()),
                Pick::Ids(ids) => ids
                    .iter()
                    .map(SessionId::as_str)
                    .collect::<Vec<_>>()
                    .join(","),
            };
            self.record(format!("{} {what}", act.as_str()))
        }
    }

    fn laptop() -> Endpoint {
        Endpoint::Local(PathBuf::from("/Users/me/code/app"))
    }

    fn workdir(host: &str) -> Endpoint {
        Endpoint::Ssh {
            host: host.to_owned(),
            path: "~/work/t-42".to_owned(),
        }
    }

    fn spec(policy: &Policy) -> SessionSpec<'_> {
        SessionSpec {
            workspace: "t-42".to_owned(),
            alpha: laptop(),
            beta: workdir("me@vps"),
            mode: SyncMode::TwoWaySafe,
            policy,
        }
    }

    fn empty_policy() -> (tempfile::TempDir, Policy) {
        let dir = tempfile::tempdir().unwrap();
        let policy = build_policy(dir.path(), &PolicyOptions::default()).unwrap();
        (dir, policy)
    }

    /// A session of `spec`'s workspace made for `beta`, labeled as the
    /// deck labels it. Its id names its host.
    fn session_to(beta: &Endpoint, status: &str, spec: Option<String>) -> SessionStatus {
        let key = SessionKey::new("t-42", &laptop(), beta).unwrap();
        SessionStatus {
            id: SessionId::parse(&format!("sync_{}", key.host().as_str())),
            name: "deck-t-42".to_owned(),
            workspace: Some("t-42".to_owned()),
            status: status.to_owned(),
            paused: false,
            alpha: Some(laptop()),
            beta: Some(beta.clone()),
            alpha_connected: true,
            beta_connected: true,
            conflicts: Vec::new(),
            more_conflicts: 0,
            pending: None,
            spec,
            host: Some(key.host().as_str().to_owned()),
            dest: Some(key.dest().to_owned()),
            last_error: None,
        }
    }

    /// The id [`session_to`] gives a session made for `host`.
    fn id_of(host: &str) -> String {
        format!("sync_{}", HostKey::of(host).as_str())
    }

    /// A session of `spec`'s workspace, host and folders.
    fn session(status: &str, spec: Option<String>) -> SessionStatus {
        session_to(&workdir("me@vps"), status, spec)
    }

    const BOOTSTRAP: [&str; 4] = [
        "create t-42 one-way-replica /Users/me/code/app me@vps:~/work/t-42",
        "flush t-42",
        "terminate t-42",
        "create t-42 two-way-safe /Users/me/code/app me@vps:~/work/t-42",
    ];

    #[test]
    fn ensure_creates_a_missing_session() {
        let (_dir, policy) = empty_policy();
        let fake = Fake::default();
        // The mode of the spec given is not read.
        let replica = SessionSpec {
            mode: SyncMode::OneWayReplica,
            ..spec(&policy)
        };
        assert_eq!(
            ensure(&fake, &replica, Side::Alpha).unwrap(),
            Ensured::Created
        );
        assert_eq!(fake.calls.into_inner(), BOOTSTRAP);
    }

    #[test]
    fn ensure_leaves_a_matching_session() {
        let (_dir, policy) = empty_policy();
        let spec = spec(&policy);
        let fake = Fake {
            sessions: vec![session("watching", Some(spec.fingerprint()))],
            ..Fake::default()
        };
        assert_eq!(ensure(&fake, &spec, Side::Alpha).unwrap(), Ensured::Running);
        assert!(fake.calls.into_inner().is_empty());
    }

    #[test]
    fn ensure_rebuilds_from_the_laptop_when_settings_change() {
        let (_dir, policy) = empty_policy();
        let fake = Fake {
            sessions: vec![session("watching", Some("0123456789abcdef".to_owned()))],
            ..Fake::default()
        };
        // Even when a new start would go host first.
        assert_eq!(
            ensure(&fake, &spec(&policy), Side::Beta).unwrap(),
            Ensured::Rebuilt
        );
        let own = id_of("me@vps");
        let mut expected = vec![format!("flush {own}"), format!("terminate {own}")];
        expected.extend(BOOTSTRAP.map(str::to_owned));
        assert_eq!(fake.calls.into_inner(), expected);
    }

    #[test]
    fn ensure_never_touches_a_halted_session() {
        let (_dir, policy) = empty_policy();
        let fake = Fake {
            sessions: vec![session("halted-on-root-emptied", None)],
            ..Fake::default()
        };
        let err = ensure(&fake, &spec(&policy), Side::Alpha).unwrap_err();
        assert!(
            matches!(
                err,
                SyncError::Halted {
                    halt: Halt::RootEmptied,
                    ..
                }
            ),
            "{err}"
        );
        assert!(fake.calls.into_inner().is_empty());
    }

    #[test]
    fn ensure_keeps_a_paused_session_paused() {
        let (_dir, policy) = empty_policy();
        let spec = spec(&policy);
        for (label, stale) in [(Some(spec.fingerprint()), false), (None, true)] {
            let fake = Fake {
                sessions: vec![SessionStatus {
                    paused: true,
                    ..session("disconnected", label)
                }],
                ..Fake::default()
            };
            assert_eq!(
                ensure(&fake, &spec, Side::Alpha).unwrap(),
                Ensured::Paused { stale }
            );
            assert!(fake.calls.into_inner().is_empty());
        }
    }

    #[test]
    fn ensure_does_not_rebuild_over_conflicts() {
        let (_dir, policy) = empty_policy();
        let fake = Fake {
            sessions: vec![SessionStatus {
                more_conflicts: 3,
                ..session("watching", None)
            }],
            ..Fake::default()
        };
        let err = ensure(&fake, &spec(&policy), Side::Alpha).unwrap_err();
        assert!(
            matches!(err, SyncError::ConflictsBlockRebuild { conflicts: 3, .. }),
            "{err}"
        );
        assert!(fake.calls.into_inner().is_empty());
    }

    #[test]
    fn a_leftover_replica_is_rebuilt() {
        let (_dir, policy) = empty_policy();
        let spec = spec(&policy);
        let fake = Fake {
            sessions: vec![
                session("watching", Some(spec.fingerprint())),
                session("watching", Some("0123456789abcdef".to_owned())),
            ],
            ..Fake::default()
        };
        assert_eq!(ensure(&fake, &spec, Side::Alpha).unwrap(), Ensured::Rebuilt);
    }

    #[test]
    fn a_session_key_binds_the_host_and_both_folders() {
        let key = |alpha: &Endpoint, beta: &Endpoint| SessionKey::new("t-42", alpha, beta).unwrap();
        let ours = key(&laptop(), &workdir("me@vps"));
        // The one-way copy of a bootstrap from the host has the same key.
        assert_eq!(key(&workdir("me@vps"), &laptop()), ours);
        // ssh matches host names in any case; a user name keeps its case.
        assert_eq!(key(&laptop(), &workdir("me@VPS")), ours);
        assert_eq!(HostKey::of("me@VPS"), HostKey::of("me@vps"));
        assert_ne!(HostKey::of("Me@vps"), HostKey::of("me@vps"));
        assert_eq!(ours.host(), &HostKey::of("me@vps"));

        let elsewhere = key(&laptop(), &workdir("me@vps-2"));
        assert_ne!(elsewhere.host(), ours.host());
        let other_laptop = key(
            &Endpoint::Local(PathBuf::from("/Users/me/code/app-2")),
            &workdir("me@vps"),
        );
        let other_workdir = key(
            &laptop(),
            &Endpoint::Ssh {
                host: "me@vps".to_owned(),
                path: "~/work/t-43".to_owned(),
            },
        );
        for other in [&other_laptop, &other_workdir] {
            assert_eq!(other.host(), ours.host(), "the same host");
            assert_ne!(other.dest(), ours.dest(), "other folders");
        }

        let mine = session("watching", None);
        assert!(ours.owns(&mine));
        for other in [&elsewhere, &other_laptop, &other_workdir] {
            assert!(!other.owns(&mine));
        }
        // An older deck's session has no host labels: its own endpoints say
        // where it syncs.
        let unlabeled = |beta: &Endpoint| SessionStatus {
            host: None,
            dest: None,
            ..session_to(beta, "watching", None)
        };
        assert!(
            ours.owns(&unlabeled(&workdir("me@VPS"))),
            "this host, these folders"
        );
        assert!(!ours.owns(&unlabeled(&workdir("me@vps-2"))), "another host");
        let unknown_ends = SessionStatus {
            beta: None,
            ..unlabeled(&workdir("me@vps"))
        };
        assert!(
            !ours.owns(&unknown_ends),
            "endpoints the deck does not make"
        );

        let two_folders = key(&laptop(), &Endpoint::Local(PathBuf::from("/tmp/w")));
        assert_ne!(two_folders.host(), ours.host());
        assert!(SessionKey::new("T 42", &laptop(), &workdir("vps")).is_err());
    }

    #[test]
    fn ensure_pauses_another_hosts_session_and_never_flushes_it() {
        let (_dir, policy) = empty_policy();
        let spec = spec(&policy);
        let old = |paused| SessionStatus {
            paused,
            ..session_to(
                &workdir("me@old-vps"),
                "watching",
                Some("0123456789abcdef".to_owned()),
            )
        };
        // Still running: paused, then this host gets a session of its own.
        let fake = Fake {
            sessions: vec![old(false)],
            ..Fake::default()
        };
        assert_eq!(ensure(&fake, &spec, Side::Alpha).unwrap(), Ensured::Created);
        let mut expected = vec![format!("pause {}", id_of("me@old-vps"))];
        expected.extend(BOOTSTRAP.map(str::to_owned));
        assert_eq!(fake.calls.into_inner(), expected);

        // Already paused: left as it is.
        let fake = Fake {
            sessions: vec![old(true)],
            ..Fake::default()
        };
        assert_eq!(ensure(&fake, &spec, Side::Alpha).unwrap(), Ensured::Created);
        assert_eq!(fake.calls.into_inner(), BOOTSTRAP);

        // Beside this host's own session it changes nothing.
        let fake = Fake {
            sessions: vec![old(true), session("watching", Some(spec.fingerprint()))],
            ..Fake::default()
        };
        assert_eq!(ensure(&fake, &spec, Side::Alpha).unwrap(), Ensured::Running);
        assert!(fake.calls.into_inner().is_empty());
    }

    #[test]
    fn an_older_decks_session_of_this_host_is_adopted_flushed_and_made_again() {
        let (_dir, policy) = empty_policy();
        let spec = spec(&policy);
        let older = |paused| SessionStatus {
            paused,
            host: None,
            dest: None,
            ..session("watching", Some(spec.fingerprint()))
        };
        let own = id_of("me@vps");
        // Running: it is this host's, so a flush is right before it ends.
        let fake = Fake {
            sessions: vec![older(false)],
            ..Fake::default()
        };
        assert_eq!(ensure(&fake, &spec, Side::Alpha).unwrap(), Ensured::Rebuilt);
        let mut expected = vec![format!("flush {own}"), format!("terminate {own}")];
        expected.extend(BOOTSTRAP.map(str::to_owned));
        assert_eq!(fake.calls.into_inner(), expected);

        // Paused: it stays paused, and needs a rebuild to get labels.
        let fake = Fake {
            sessions: vec![older(true)],
            ..Fake::default()
        };
        assert_eq!(
            ensure(&fake, &spec, Side::Alpha).unwrap(),
            Ensured::Paused { stale: true }
        );
        assert!(fake.calls.into_inner().is_empty());

        // Rebuild flushes a running one first, too.
        let fake = Fake {
            sessions: vec![older(false)],
            ..Fake::default()
        };
        rebuild(&fake, &spec, Side::Alpha).unwrap();
        let mut expected = vec![format!("flush {own}"), format!("terminate {own}")];
        expected.extend(BOOTSTRAP.map(str::to_owned));
        assert_eq!(fake.calls.into_inner(), expected);
    }

    #[test]
    fn laptop_first() {
        let (_dir, policy) = empty_policy();
        let fake = Fake::default();
        run_bootstrap(&fake, &spec(&policy), Side::Alpha).unwrap();
        assert_eq!(
            fake.calls.into_inner(),
            vec![
                "create t-42 one-way-replica /Users/me/code/app me@vps:~/work/t-42",
                "flush t-42",
                "terminate t-42",
                "create t-42 two-way-safe /Users/me/code/app me@vps:~/work/t-42",
            ]
        );
    }

    #[test]
    fn host_first_swaps_the_replica_only() {
        let (_dir, policy) = empty_policy();
        let fake = Fake::default();
        run_bootstrap(&fake, &spec(&policy), Side::Beta).unwrap();
        let calls = fake.calls.into_inner();
        assert_eq!(
            calls[0],
            "create t-42 one-way-replica me@vps:~/work/t-42 /Users/me/code/app"
        );
        assert_eq!(
            calls[3],
            "create t-42 two-way-safe /Users/me/code/app me@vps:~/work/t-42"
        );
    }

    #[test]
    fn a_failed_flush_ends_the_replica() {
        let (_dir, policy) = empty_policy();
        let fake = Fake {
            fail: Some("flush"),
            ..Fake::default()
        };
        let err = run_bootstrap(&fake, &spec(&policy), Side::Beta).unwrap_err();
        assert!(matches!(err, SyncError::Mutagen { .. }));
        let calls = fake.calls.into_inner();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2], "terminate t-42");
    }

    #[test]
    fn a_failed_create_leaves_nothing_to_end() {
        let (_dir, policy) = empty_policy();
        let fake = Fake {
            fail: Some("create"),
            ..Fake::default()
        };
        assert!(run_bootstrap(&fake, &spec(&policy), Side::Alpha).is_err());
        assert_eq!(fake.calls.into_inner().len(), 1);
    }

    #[test]
    fn endpoint_urls() {
        let ssh = |host: &str, path: &str| Endpoint::Ssh {
            host: host.to_owned(),
            path: path.to_owned(),
        };
        assert_eq!(
            ssh("vps", "/srv/work/a").to_url().unwrap(),
            "vps:/srv/work/a"
        );
        assert_eq!(
            ssh("me@my-vps.example.com", "~/w/a b").to_url().unwrap(),
            "me@my-vps.example.com:~/w/a b"
        );
        for (host, path) in [
            ("-oProxyCommand=x", "/srv/a"),
            ("vps;rm", "/srv/a"),
            ("vps host", "/srv/a"),
            ("me@-x", "/srv/a"),
            ("@vps", "/srv/a"),
            ("a@b@c", "/srv/a"),
            ("", "/srv/a"),
            ("vps", "srv/a"),
            ("vps", "/"),
            ("vps", "~/"),
            ("vps", "~"),
            ("vps", "/srv/../etc"),
            ("vps", "/srv//a"),
            ("vps", "/srv/a\n"),
        ] {
            assert!(
                ssh(host, path).to_url().is_err(),
                "{host:?} {path:?} must be refused"
            );
        }
        assert_eq!(
            Endpoint::Local(PathBuf::from("/Users/me/app"))
                .to_url()
                .unwrap(),
            "/Users/me/app"
        );
        for path in ["relative/app", "/", "/Users/me/../x", ""] {
            assert!(
                Endpoint::Local(PathBuf::from(path)).to_url().is_err(),
                "{path:?} must be refused"
            );
        }
    }

    #[test]
    fn workspace_ids() {
        assert!(check_workspace("t-42").is_ok());
        assert!(check_workspace(&"a".repeat(63)).is_ok());
        for bad in ["", "T-42", "-a", "a-", "a_b", "a b", "a,b", &"a".repeat(64)] {
            assert!(check_workspace(bad).is_err(), "{bad:?} must be refused");
        }
    }
}
