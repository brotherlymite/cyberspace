//! Wire types shared by the Cyberspace app, the `deck` CLI and deckd (SPEC 22).
//!
//! One JSON object per line, at most [`MAX_LINE`] bytes.
//!
//! - The client sends `{"hello":{…}}` first. The server answers `{"hello":{…}}`.
//! - A command: `{"id":7,"cmd":"pane_open","args":{…}}`.
//!   Its answer: `{"id":7,"ok":…}` or `{"id":7,"err":"…"}`. Answers can come out of order.
//! - An event: `{"event":"pane_updated","payload":{…},"seq":[boot,n]}`.
//!   Only window clients get events.

pub mod host;
pub mod ids;
pub mod manager;
pub mod panevoice;
pub mod projects;
pub mod signin;
pub mod tasks;
pub mod text;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub use host::{InstallHow, InstallKind, SweepItem, SweepKind, ToolInfo, ToolKind};
pub use ids::{IdError, PaneId, ProjectId, ScheduleId, TaskId, WorkspaceId};
pub use manager::{
    Channel, LoginPhase, LoginProvider, LoginState, ManagerMessage, ManagerPhase, ManagerSettings,
    ManagerStatus, PairCode, PendingAction, PendingState, Presence, Role, SecretName,
    TelegramState, TelegramStatus, VoiceCall, VoiceCaption,
};
pub use panevoice::{
    PaneVoiceCall, PaneVoicePhase, PaneVoiceRole, PaneVoiceTranscript, PaneVoiceUpdate,
};
pub use projects::{
    HostInfo, ProjectDraft, ProjectInfo, ProjectStage, ProjectStageSet, SyncBadge, SyncReport,
    WorkspaceDraft, WorkspaceInfo,
};
pub use signin::{SignInError, SignInLink};
pub use tasks::{
    Actor, Gate, HistoryEntry, Priority, RunOutcome, ScheduleDraft, ScheduleInfo, ScheduleKind,
    ScheduleRun, Step, StepMode, StepSpec, StepState, StepStatus, TaskDraft, TaskInfo, TaskPatch,
    TaskStatus, TaskWorkspace, UsageReport, UsageState, UsageWindowInfo, Weekday,
};

/// The protocol number. Both sides must agree, or the hello fails.
pub const PROTO: u32 = 1;
/// The version of these crates. The app and `deck` must match (SPEC 8.2).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// A hash of the wire types' source. It changes with every change to the
/// protocol, even when [`VERSION`] does not, so a deckd started by an older
/// build is found out at the hello and replaced (`deck attach`).
pub const BUILD: &str = env!("DECK_WIRE_BUILD");
/// The longest line either side reads. A longer line ends the connection.
pub const MAX_LINE: usize = 1 << 20;
/// Limits for untrusted text.
pub const MAX_TITLE: usize = 200;
pub const MAX_SUMMARY: usize = 300;
pub const MAX_PASTE: usize = 64 * 1024;
pub const MAX_CAPTURE_LINES: u16 = 2000;

#[derive(Debug, thiserror::Error)]
pub enum ProtoError {
    #[error("line longer than {MAX_LINE} bytes")]
    TooLong,
    #[error("bad JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Id(#[from] IdError),
    #[error("{0}")]
    Invalid(String),
}

pub(crate) fn invalid(msg: impl Into<String>) -> ProtoError {
    ProtoError::Invalid(msg.into())
}

/// For `skip_serializing_if`: leave a false flag out.
pub(crate) fn is_false(b: &bool) -> bool {
    !*b
}

/// Who is on the other end. Each kind has a scope (see [`Request::allowed`]).
/// The scope guards against mistakes; it is not a security boundary, since
/// every client runs as the same user (SPEC 20).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    Window,
    Cli,
    Hook,
    Manager,
    /// A harness's voice extension inside a pane (SPEC 13.8). Its hello
    /// names the pane, and deckd links it only when the connecting process
    /// is the program in the front of that pane's terminal.
    PaneExt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub proto: u32,
    pub version: String,
    /// [`BUILD`] of the client. Empty from a client older than this field.
    #[serde(default)]
    pub build: String,
    pub client: ClientKind,
    /// New for each start of the app; empty for the CLI and hooks.
    #[serde(default)]
    pub instance: String,
    /// The last event this window saw, to get the ones it missed (SPEC 8.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<Seq>,
    /// The pane of a `pane_ext` client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<PaneId>,
}

impl Hello {
    pub fn new(client: ClientKind) -> Self {
        Self {
            proto: PROTO,
            version: VERSION.to_owned(),
            build: BUILD.to_owned(),
            client,
            instance: String::new(),
            since: None,
            pane: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloAnswer {
    pub ok: bool,
    pub proto: u32,
    pub version: String,
    /// [`BUILD`] of the server. Empty from a deckd older than this field.
    #[serde(default)]
    pub build: String,
    /// The server's boot id: new for each start of deckd.
    pub boot: u64,
    /// True when the server will send the events missed since `Hello::since`.
    #[serde(default)]
    pub resumed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// An event's place: the server's boot id and a counter. On the wire: `[boot, n]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Seq(pub u64, pub u64);

/// What a pane runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneKind {
    Agent,
    Shell,
}

/// The state of a pane (SPEC 11.3). Shells only use `Running`, `Ended` and `Error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lamp {
    Working,
    NeedsYou,
    YourTurn,
    Idle,
    Limit,
    Error,
    Ended,
    Running,
}

impl Lamp {
    /// Lamps that ask for you: turning one on marks the pane unseen.
    pub fn wants_you(self) -> bool {
        self.urgency().is_some()
    }

    /// The order of "next waiting": Needs you, Limit, Error, Your turn.
    pub fn urgency(self) -> Option<u8> {
        match self {
            Lamp::NeedsYou => Some(0),
            Lamp::Limit => Some(1),
            Lamp::Error => Some(2),
            Lamp::YourTurn => Some(3),
            Lamp::Working | Lamp::Idle | Lamp::Ended | Lamp::Running => None,
        }
    }
}

/// What a harness hook reports through `deck state` (SPEC 11.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StateEvent {
    /// A session started; carries the session id. The lamp does not change.
    Session,
    Working,
    Needs,
    Turn,
    Failure,
    Limit,
    /// A file was edited. The lamp does not change.
    Edited,
}

impl StateEvent {
    pub fn lamp(self) -> Option<Lamp> {
        match self {
            StateEvent::Working => Some(Lamp::Working),
            StateEvent::Needs => Some(Lamp::NeedsYou),
            StateEvent::Turn => Some(Lamp::YourTurn),
            StateEvent::Failure => Some(Lamp::Error),
            StateEvent::Limit => Some(Lamp::Limit),
            StateEvent::Session | StateEvent::Edited => None,
        }
    }
}

/// Open a pane: a command in a folder, in its own tmux session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneOpen {
    pub kind: PaneKind,
    pub title: String,
    /// An absolute folder on the host.
    pub cwd: String,
    /// The program and its arguments. Never run through a shell.
    pub argv: Vec<String>,
    /// Extra environment. Names that start with `DECK_` are refused.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Link the new pane to this task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskId>,
}

impl PaneOpen {
    pub fn validate(&self) -> Result<(), ProtoError> {
        check_title(&self.title)?;
        check_cwd(&self.cwd)?;
        if self.argv.first().is_none_or(String::is_empty) {
            return Err(invalid("no program to run"));
        }
        if self.argv.len() > 256
            || self
                .argv
                .iter()
                .any(|a| a.contains('\0') || a.len() > 32 * 1024)
        {
            return Err(invalid("bad arguments"));
        }
        if self.env.len() > 64 {
            return Err(invalid("too many env variables"));
        }
        for (k, v) in &self.env {
            ids::check_env_name(k)?;
            if v.contains('\0') || v.len() > 32 * 1024 {
                return Err(invalid(format!("bad value for {k}")));
            }
        }
        if let Some(h) = &self.harness {
            ids::check_slug("harness", h, 32)?;
        }
        if let Some(m) = &self.model {
            ids::check_model(m)?;
        }
        if let Some(w) = &self.workspace {
            ids::check_slug("workspace", w, 64)?;
        }
        Ok(())
    }
}

pub(crate) fn check_title(title: &str) -> Result<(), ProtoError> {
    if title.trim().is_empty() || title.chars().count() > MAX_TITLE {
        return Err(invalid("the title must have 1 to 200 characters"));
    }
    if title.chars().any(char::is_control) {
        return Err(invalid("the title has a control character"));
    }
    Ok(())
}

pub(crate) fn check_cwd(cwd: &str) -> Result<(), ProtoError> {
    if !cwd.starts_with('/') || cwd.contains('\0') || cwd.len() > 4096 {
        return Err(invalid("the folder must be an absolute path"));
    }
    Ok(())
}

/// How much an agent may do without asking (SPEC 11.2). The flags for each
/// level come from the harness manifest. On the VPS the default is `Auto`,
/// or `Skip` when the harness has no auto mode; on the laptop it is `Normal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionLevel {
    Normal,
    Auto,
    Skip,
}

/// Open an agent pane: deckd builds the argv from the harness manifest, so
/// a client never sends a raw command for an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOpen {
    pub harness: String,
    pub title: String,
    /// An absolute folder on the host.
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// One of the harness's efforts (see [`HarnessInfo::efforts`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// `None` takes the host's default (see [`PermissionLevel`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<PermissionLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

impl AgentOpen {
    pub fn validate(&self) -> Result<(), ProtoError> {
        ids::check_slug("harness", &self.harness, 32)?;
        check_title(&self.title)?;
        check_cwd(&self.cwd)?;
        if let Some(m) = &self.model {
            ids::check_model(m)?;
        }
        if let Some(e) = &self.effort {
            ids::check_slug("effort", e, 16)?;
        }
        if let Some(w) = &self.workspace {
            ids::check_slug("workspace", w, 64)?;
        }
        Ok(())
    }
}

/// A harness as the window lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessInfo {
    pub id: String,
    pub name: String,
    pub binary: String,
    /// The binary was found on the host's `PATH`.
    pub installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The install command, shown to you before it runs in a visible pane.
    pub install: String,
    /// The level an agent gets on this host when you do not pick one.
    pub default_permission: PermissionLevel,
    /// Models offered in the launcher; any valid model name also works.
    #[serde(default)]
    pub models: Vec<String>,
    /// Reasoning efforts the harness takes, lowest first; empty when it has none.
    #[serde(default)]
    pub efforts: Vec<String>,
    /// The argv that signs you in (run in a visible pane on the host).
    #[serde(default)]
    pub login: Vec<String>,
}

/// A hook's report (SPEC 11.4). `summary` is untrusted text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateReport {
    pub pane: PaneId,
    pub event: StateEvent,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Unix seconds.
    pub time: i64,
}

impl StateReport {
    /// Check the ids and clean the summary in place.
    pub fn sanitize(&mut self) -> Result<(), ProtoError> {
        if let Some(s) = &self.session {
            ids::check_session(s)?;
        }
        if let Some(s) = &self.summary {
            let clean = text::clean_line(s, MAX_SUMMARY);
            self.summary = if clean.is_empty() { None } else { Some(clean) };
        }
        Ok(())
    }
}

/// Everything a client can ask. The tag is `cmd`, the fields are `args`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", content = "args", rename_all = "snake_case")]
pub enum Request {
    /// Answer: [`Pong`].
    Ping,
    /// Answer: [`Snapshot`].
    Snapshot,
    /// The harnesses this host knows. Answer: `Vec<`[`HarnessInfo`]`>`.
    HarnessList,
    /// Answer: the new pane's [`PaneInfo`]. For shells and plain commands.
    PaneOpen(PaneOpen),
    /// Answer: the new pane's [`PaneInfo`]. For agents: argv from the manifest.
    AgentOpen(AgentOpen),
    /// Stop the pane's process and forget the pane. Answer: `null`.
    PaneClose { pane: PaneId },
    /// The last lines of the screen. Answer: [`Captured`].
    PaneCapture { pane: PaneId, lines: u16 },
    /// You looked at the pane: clears unseen. Answer: `null`.
    PaneSeen { pane: PaneId },
    /// Paste text as one bracketed paste, then Enter when asked. Answer: `null`.
    PanePaste {
        pane: PaneId,
        text: String,
        enter: bool,
    },
    /// Link a pane to a task, or unlink it with `null`. Shown on the tile
    /// and in the task. Answer: the updated [`PaneInfo`].
    PaneTask { pane: PaneId, task: Option<TaskId> },
    /// A hook's report. Answer: `null`.
    StateReport(StateReport),
    /// Start an ended agent again in its pane with the manifest's resume
    /// template and the stored session id. Answer: the updated [`PaneInfo`].
    PaneResume { pane: PaneId },

    /// Answer: `Vec<`[`TaskInfo`]`>`, archived tasks left out.
    TaskList,
    /// Answer: [`TaskInfo`].
    TaskGet { task: TaskId },
    /// Answer: the new [`TaskInfo`].
    TaskCreate(TaskDraft),
    /// Answer: the updated [`TaskInfo`].
    TaskUpdate { task: TaskId, patch: TaskPatch },
    /// Set the status. Done and Cancelled come only from the window. Answer: [`TaskInfo`].
    TaskMove { task: TaskId, status: TaskStatus },
    /// Add a note to the history. Answer: [`TaskInfo`].
    TaskNote { task: TaskId, text: String },
    /// Move to the archive, with its history. Answer: `null`.
    TaskArchive { task: TaskId },
    /// Answer: `Vec<`[`HistoryEntry`]`>`.
    TaskHistory { task: TaskId },
    /// Run the next step now, in the task's workspace. Answer: [`TaskInfo`].
    TaskStart { task: TaskId },
    /// Stop the running step; the task becomes Blocked. Answer: [`TaskInfo`].
    TaskStop { task: TaskId },
    /// You finished the running interactive step. Answer: [`TaskInfo`].
    StepDone { task: TaskId },
    /// Let a step that waits at a manual gate run. Answer: [`TaskInfo`].
    StepApprove { task: TaskId },

    /// Answer: the queue, first to last, as `Vec<`[`TaskId`]`>`.
    QueueList,
    /// Add a Ready task at the end. Answer: the queue.
    QueueAdd { task: TaskId },
    /// Answer: the queue.
    QueueRemove { task: TaskId },
    /// Move to place `rank` (0 is first). Answer: the queue.
    QueueMove { task: TaskId, rank: u32 },

    /// Answer: `Vec<`[`ScheduleInfo`]`>`.
    ScheduleList,
    /// Answer: the new [`ScheduleInfo`].
    ScheduleCreate(ScheduleDraft),
    /// Answer: [`ScheduleInfo`].
    SchedulePause { schedule: ScheduleId, paused: bool },
    /// Skip the next planned run once. Answer: [`ScheduleInfo`].
    ScheduleSkipNext { schedule: ScheduleId },
    /// Answer: `null`.
    ScheduleDelete { schedule: ScheduleId },

    /// The last usage read of every harness with a usage command.
    /// Answer: `Vec<`[`UsageReport`]`>`.
    UsageList,
    /// Read the usage of one harness now. Answer: [`UsageReport`].
    UsageRefresh { harness: String },

    /// Answer: [`HostInfo`].
    HostInfo,
    /// Answer: `Vec<`[`ProjectInfo`]`>`.
    ProjectList,
    /// Take a repo in, in stage Added. Answer: the new [`ProjectInfo`].
    ProjectAdd(ProjectDraft),
    /// The laptop moved the project to a new stage. Answer: [`ProjectInfo`].
    ProjectStage(ProjectStageSet),
    /// Forget the project and delete its seed on the host. Refused while it
    /// has workspaces. Answer: `null`.
    ProjectRemove { project: ProjectId },
    /// Answer: `Vec<`[`WorkspaceInfo`]`>`.
    WorkspaceList,
    /// Make the host workdir: a copy of the project seed in remote mode, the
    /// laptop folder itself in local mode. Answer: the new [`WorkspaceInfo`].
    WorkspaceCreate(WorkspaceDraft),
    /// Delete the host workdir. Refused while a pane works in it. Answer: `null`.
    WorkspaceRemove { workspace: WorkspaceId },
    /// Delete one path inside the host workdir: the losing copy of a sync
    /// conflict when you keep the laptop's (SPEC 9.8). Answer: `null`.
    WorkspaceRemovePath {
        workspace: WorkspaceId,
        path: String,
    },
    /// The laptop's view of the workspace's sync. Answer: `null`.
    SyncReport {
        workspace: WorkspaceId,
        report: SyncReport,
    },

    /// The tools this host has and the ones projects need, with how to
    /// install the missing ones. Answer: `Vec<`[`ToolInfo`]`>`.
    HostTools,
    /// Install one tool in a visible pane: its official script as you, or
    /// `sudo` where you type your password. Answer: the pane's [`PaneInfo`].
    ToolInstall { tool: String },
    /// What under the root can be deleted. Answer: `Vec<`[`SweepItem`]`>`.
    SweepList,
    /// Delete paths from the sweep list (checked again first). Answer: the
    /// bytes freed, as a number.
    SweepDelete { paths: Vec<String> },

    /// Say something to the manager in the dock. The answer comes as
    /// `manager_message` events; this answers `null` once the turn ends.
    ManagerSend { text: String },
    /// The last messages of a channel, oldest first. Answer: `Vec<`[`ManagerMessage`]`>`.
    ManagerHistory { channel: Channel },
    /// Answer: `Vec<`[`PendingAction`]`>` still waiting.
    PendingList,
    /// Approve a pending action; deckd runs it now. Answer: the action.
    PendingApprove { id: String },
    /// Answer: the action.
    PendingReject { id: String },
    /// Answer: [`ManagerSettings`].
    ManagerSettingsGet,
    /// `key_set` is ignored. Answer: [`ManagerSettings`].
    ManagerSettingsSet(ManagerSettings),
    /// Store a secret on the host (a literal, `env:NAME` or `!program args`).
    /// It is never sent back. Answer: `null`.
    SecretSet { name: SecretName, value: String },
    /// Remove a stored secret. Answer: `null`.
    SecretClear { name: SecretName },
    /// Answer: [`TelegramStatus`].
    TelegramStatus,
    /// A new one-time pairing code, valid for 10 minutes. Answer: [`PairCode`].
    TelegramPairCode,
    /// Forget the paired user. Answer: `null`.
    TelegramUnpair,
    /// Send a test message to the paired chat. Answer: `null`.
    TelegramTest,
    /// The window's focus and last input, for the notification policy. Answer: `null`.
    Presence(Presence),
    /// Start a voice call: the webview's SDP offer. Answer: [`VoiceCall`].
    VoiceStart { sdp: String },
    /// End the voice call. Answer: `null`.
    VoiceEnd { call_id: String },
    /// Mute or open the call's microphone: the webview silences its track,
    /// and deckd starts or stops the call's idle window. A muted call stays
    /// up for that window, so the next press talks at once. Answer: `null`.
    VoiceMute { call_id: String, muted: bool },
    /// The manager's sign-in (`chatgpt`) and who is signed in. Answer:
    /// `Vec<`[`LoginProvider`]`>`.
    ManagerLoginProviders,
    /// Start deckd's own ChatGPT sign-in: `chatgpt` (a device code, else a
    /// browser link) or `chatgpt-browser` (the browser link). Progress (the
    /// link to open, a code to enter, a prompt to answer) comes as
    /// `manager_login` events. Answer: `null`.
    ManagerLogin { provider: String },
    /// Answer the sign-in's prompt: the address the browser ended on.
    /// Answer: `null`.
    ManagerLoginInput { provider: String, value: String },
    /// Stop a sign-in that is waiting. Answer: `null`.
    ManagerLoginCancel,
    /// Sign out: deckd forgets its own ChatGPT tokens. Answer: `null`.
    ManagerLogout { provider: String },

    /// Start the call a pane asked for (SPEC 13.8): the webview's SDP offer
    /// goes to the pane's voice extension, which signals the call with the
    /// harness's own sign-in. Refused unless the pane asks for a call now
    /// (`/live` in it). Starting a call ends any other pane call. Answer:
    /// [`PaneVoiceCall`].
    PaneVoiceStart { pane: PaneId, sdp_offer: String },
    /// End the pane's call: the one with id `call` when given, else any.
    /// Answer: `null`.
    PaneVoiceStop {
        pane: PaneId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call: Option<String>,
    },
    /// The tmux pane (`%12`) the deck started for `pane`, as deckd recorded
    /// it: `deck pane-attach` attaches to it, never to the session's current
    /// window. Answer: the optional server generation and the pane id.
    PaneTmux { pane: PaneId },
    /// A program in `pane` opened a sign-in page (`deck` called as
    /// `xdg-open`, SPEC 11.6): the windows open now show a button for it.
    /// Only a remote deck takes it, and only while a window is open.
    /// Answer: `null`.
    PaneSignIn { pane: PaneId, link: SignInLink },
    /// From `deck attach` of the Mac app: start new panes on the tmux
    /// server `<socket>-<generation>`, which that attach started, so they
    /// run under the app run that is open now (SPEC 12). Panes stay on
    /// their own server. A remote deck refuses it. Answer: `null`.
    TmuxServer { generation: u64 },
    /// The commands below come only from a pane's voice extension, on its
    /// own connection, and act on that pane only.
    ///
    /// Whether the harness can make calls; with `true` the window may keep
    /// an offer ready for the pane. Answer: `null`.
    PaneVoiceRegister { supported: bool },
    /// The SDP answer of the call deckd offered. Answer: `null`.
    PaneVoiceAnswer { call: String, sdp_answer: String },
    /// The call's phase changed. Answer: `null`.
    PaneVoicePhase { call: String, phase: PaneVoicePhase },
    /// What the call heard or says now. Answer: `null`.
    PaneVoiceTranscript {
        call: String,
        transcript: PaneVoiceTranscript,
    },
    /// The call ended, with the reason when it failed. Answer: `null`.
    PaneVoiceEnded {
        call: String,
        #[serde(default)]
        error: Option<String>,
    },
    /// `/live` in the harness: ask the window for a call. The window starts
    /// it at once when you look at the pane's tile in the focused window,
    /// else when you click the tile; then `pane_voice_offer` comes, or
    /// `pane_voice_declined` when the ask ends without a call. Answer:
    /// `null`, or an error when no window is open or this pane asks or
    /// talks already.
    PaneVoiceAsk,
}

impl Request {
    pub fn name(&self) -> &'static str {
        match self {
            Request::Ping => "ping",
            Request::Snapshot => "snapshot",
            Request::HarnessList => "harness_list",
            Request::PaneOpen(_) => "pane_open",
            Request::AgentOpen(_) => "agent_open",
            Request::PaneClose { .. } => "pane_close",
            Request::PaneCapture { .. } => "pane_capture",
            Request::PaneSeen { .. } => "pane_seen",
            Request::PanePaste { .. } => "pane_paste",
            Request::PaneTask { .. } => "pane_task",
            Request::StateReport(_) => "state_report",
            Request::PaneResume { .. } => "pane_resume",
            Request::TaskList => "task_list",
            Request::TaskGet { .. } => "task_get",
            Request::TaskCreate(_) => "task_create",
            Request::TaskUpdate { .. } => "task_update",
            Request::TaskMove { .. } => "task_move",
            Request::TaskNote { .. } => "task_note",
            Request::TaskArchive { .. } => "task_archive",
            Request::TaskHistory { .. } => "task_history",
            Request::TaskStart { .. } => "task_start",
            Request::TaskStop { .. } => "task_stop",
            Request::StepDone { .. } => "step_done",
            Request::StepApprove { .. } => "step_approve",
            Request::QueueList => "queue_list",
            Request::QueueAdd { .. } => "queue_add",
            Request::QueueRemove { .. } => "queue_remove",
            Request::QueueMove { .. } => "queue_move",
            Request::ScheduleList => "schedule_list",
            Request::ScheduleCreate(_) => "schedule_create",
            Request::SchedulePause { .. } => "schedule_pause",
            Request::ScheduleSkipNext { .. } => "schedule_skip_next",
            Request::ScheduleDelete { .. } => "schedule_delete",
            Request::UsageList => "usage_list",
            Request::UsageRefresh { .. } => "usage_refresh",
            Request::HostInfo => "host_info",
            Request::ProjectList => "project_list",
            Request::ProjectAdd(_) => "project_add",
            Request::ProjectStage(_) => "project_stage",
            Request::ProjectRemove { .. } => "project_remove",
            Request::WorkspaceList => "workspace_list",
            Request::WorkspaceCreate(_) => "workspace_create",
            Request::WorkspaceRemove { .. } => "workspace_remove",
            Request::WorkspaceRemovePath { .. } => "workspace_remove_path",
            Request::SyncReport { .. } => "sync_report",
            Request::HostTools => "host_tools",
            Request::ToolInstall { .. } => "tool_install",
            Request::SweepList => "sweep_list",
            Request::SweepDelete { .. } => "sweep_delete",
            Request::ManagerSend { .. } => "manager_send",
            Request::ManagerHistory { .. } => "manager_history",
            Request::PendingList => "pending_list",
            Request::PendingApprove { .. } => "pending_approve",
            Request::PendingReject { .. } => "pending_reject",
            Request::ManagerSettingsGet => "manager_settings_get",
            Request::ManagerSettingsSet(_) => "manager_settings_set",
            Request::SecretSet { .. } => "secret_set",
            Request::SecretClear { .. } => "secret_clear",
            Request::TelegramStatus => "telegram_status",
            Request::TelegramPairCode => "telegram_pair_code",
            Request::TelegramUnpair => "telegram_unpair",
            Request::TelegramTest => "telegram_test",
            Request::Presence(_) => "presence",
            Request::VoiceStart { .. } => "voice_start",
            Request::VoiceEnd { .. } => "voice_end",
            Request::VoiceMute { .. } => "voice_mute",
            Request::ManagerLoginProviders => "manager_login_providers",
            Request::ManagerLogin { .. } => "manager_login",
            Request::ManagerLoginInput { .. } => "manager_login_input",
            Request::ManagerLoginCancel => "manager_login_cancel",
            Request::ManagerLogout { .. } => "manager_logout",
            Request::PaneVoiceStart { .. } => "pane_voice_start",
            Request::PaneVoiceStop { .. } => "pane_voice_stop",
            Request::PaneTmux { .. } => "pane_tmux",
            Request::PaneSignIn { .. } => "pane_sign_in",
            Request::TmuxServer { .. } => "tmux_server",
            Request::PaneVoiceRegister { .. } => "pane_voice_register",
            Request::PaneVoiceAnswer { .. } => "pane_voice_answer",
            Request::PaneVoicePhase { .. } => "pane_voice_phase",
            Request::PaneVoiceTranscript { .. } => "pane_voice_transcript",
            Request::PaneVoiceEnded { .. } => "pane_voice_ended",
            Request::PaneVoiceAsk => "pane_voice_ask",
        }
    }

    /// The scope of each command (SPEC 22). No wildcard arm: a new command
    /// must name who may call it. Actions that spend quota or stop work stay
    /// with the window until the manager's approval flow exists (SPEC 16.2).
    pub fn allowed(&self, client: ClientKind) -> bool {
        use ClientKind::*;
        match self {
            Request::Ping => true,
            Request::Snapshot | Request::HarnessList => matches!(client, Window | Cli | Manager),
            Request::PaneCapture { .. } => matches!(client, Window | Cli | Manager),
            Request::PaneSeen { .. } => matches!(client, Window | Cli),
            Request::PaneOpen(_)
            | Request::AgentOpen(_)
            | Request::PaneClose { .. }
            | Request::PanePaste { .. }
            | Request::PaneTask { .. }
            | Request::PaneResume { .. } => client == Window,
            Request::StateReport(_) => client == Hook,
            Request::TaskList
            | Request::TaskGet { .. }
            | Request::TaskCreate(_)
            | Request::TaskMove { .. }
            | Request::TaskNote { .. }
            | Request::TaskHistory { .. }
            | Request::QueueList
            | Request::ScheduleList
            | Request::UsageList => matches!(client, Window | Cli | Manager),
            Request::TaskUpdate { .. }
            | Request::QueueAdd { .. }
            | Request::QueueRemove { .. }
            | Request::QueueMove { .. }
            | Request::UsageRefresh { .. } => matches!(client, Window | Manager),
            Request::HostInfo
            | Request::ProjectList
            | Request::WorkspaceList
            | Request::HostTools
            | Request::SweepList => {
                matches!(client, Window | Cli | Manager)
            }
            Request::TaskArchive { .. }
            | Request::TaskStart { .. }
            | Request::TaskStop { .. }
            | Request::StepDone { .. }
            | Request::StepApprove { .. }
            | Request::ScheduleCreate(_)
            | Request::SchedulePause { .. }
            | Request::ScheduleSkipNext { .. }
            | Request::ScheduleDelete { .. }
            | Request::ProjectAdd(_)
            | Request::ProjectStage(_)
            | Request::ProjectRemove { .. }
            | Request::WorkspaceCreate(_)
            | Request::WorkspaceRemove { .. }
            | Request::WorkspaceRemovePath { .. }
            | Request::SyncReport { .. }
            | Request::ToolInstall { .. }
            | Request::SweepDelete { .. }
            | Request::ManagerSend { .. }
            | Request::ManagerHistory { .. }
            | Request::PendingList
            | Request::PendingApprove { .. }
            | Request::PendingReject { .. }
            | Request::ManagerSettingsGet
            | Request::ManagerSettingsSet(_)
            | Request::SecretSet { .. }
            | Request::SecretClear { .. }
            | Request::TelegramStatus
            | Request::TelegramPairCode
            | Request::TelegramUnpair
            | Request::TelegramTest
            | Request::Presence(_)
            | Request::VoiceStart { .. }
            | Request::VoiceEnd { .. }
            | Request::VoiceMute { .. }
            | Request::ManagerLoginProviders
            | Request::ManagerLogin { .. }
            | Request::ManagerLoginInput { .. }
            | Request::ManagerLoginCancel
            | Request::ManagerLogout { .. }
            | Request::PaneVoiceStart { .. }
            | Request::PaneVoiceStop { .. } => client == Window,
            Request::PaneTmux { .. } | Request::PaneSignIn { .. } | Request::TmuxServer { .. } => {
                client == Cli
            }
            Request::PaneVoiceRegister { .. }
            | Request::PaneVoiceAnswer { .. }
            | Request::PaneVoicePhase { .. }
            | Request::PaneVoiceTranscript { .. }
            | Request::PaneVoiceEnded { .. }
            | Request::PaneVoiceAsk => client == PaneExt,
        }
    }

    /// Commands that touch a pane's input run in the order sent (SPEC 22).
    pub fn ordered(&self) -> bool {
        matches!(self, Request::PanePaste { .. } | Request::PaneSeen { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    pub id: u64,
    #[serde(flatten)]
    pub req: Request,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Answer {
    pub id: u64,
    #[serde(flatten)]
    pub outcome: Outcome,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok(serde_json::Value),
    Err(String),
}

impl Answer {
    pub fn ok<T: Serialize>(id: u64, value: &T) -> Self {
        match serde_json::to_value(value) {
            Ok(v) => Self {
                id,
                outcome: Outcome::Ok(v),
            },
            Err(e) => Self::err(id, e.to_string()),
        }
    }

    pub fn err(id: u64, message: impl Into<String>) -> Self {
        Self {
            id,
            outcome: Outcome::Err(message.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pong {
    pub version: String,
    pub boot: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub boot: u64,
    /// The last event sent before this snapshot.
    pub seq: Seq,
    pub panes: Vec<PaneInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Captured {
    pub text: String,
}

/// A pane as clients see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneInfo {
    pub id: PaneId,
    pub kind: PaneKind,
    pub title: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub lamp: Lamp,
    pub unseen: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The exit code once the process ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    /// The task this pane works on, when you linked one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskId>,
    /// Unix seconds.
    pub created: i64,
    /// The pane's voice extension is connected: the window can start a call
    /// with the agent (SPEC 13.8). Never stored.
    #[serde(default, skip_serializing_if = "is_false")]
    pub voice: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

/// Pushed to window clients. Exceptions: `pane_voice` goes only to the
/// window that started that call; `pane_voice_request` and `pane_sign_in`
/// go to the windows open now; `pane_voice_offer`, `pane_voice_hangup` and
/// `pane_voice_declined` go only to one pane's voice extension. None of
/// them enters the event ring or moves `seq` on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", content = "payload", rename_all = "snake_case")]
pub enum Event {
    PaneOpened(PaneInfo),
    /// The lamp, unseen mark, summary, session or exit code changed.
    PaneUpdated(PaneInfo),
    /// The pane was closed and forgotten.
    PaneRemoved {
        pane: PaneId,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
    /// A task was made or changed (status, steps, queue place, workspace).
    TaskUpdated(Box<TaskInfo>),
    /// The task went to the archive.
    TaskRemoved {
        task: TaskId,
    },
    /// The queue order changed.
    QueueChanged {
        order: Vec<TaskId>,
    },
    ScheduleUpdated(Box<ScheduleInfo>),
    ScheduleRemoved {
        schedule: ScheduleId,
    },
    UsageUpdated(UsageReport),
    ProjectUpdated(Box<ProjectInfo>),
    ProjectRemoved {
        project: ProjectId,
    },
    /// A workspace was made, or its sync report or task changed.
    WorkspaceUpdated(Box<WorkspaceInfo>),
    WorkspaceRemoved {
        workspace: WorkspaceId,
    },
    /// A new line in a manager conversation.
    ManagerMessage(ManagerMessage),
    /// A pending action appeared or changed state.
    PendingUpdated(PendingAction),
    ManagerStatus(ManagerStatus),
    TelegramStatus(TelegramStatus),
    /// The live caption of a voice call.
    VoiceCaption(VoiceCaption),
    /// Progress of a manager sign-in.
    ManagerLogin(LoginState),
    /// A pane call's phase, transcript or end, for the window that started
    /// the call.
    PaneVoice(PaneVoiceUpdate),
    /// `/live` in a pane: it asks for a call (`asking`), or the ask ended
    /// (the call started, or it timed out, or its link closed). With
    /// `click`, the call starts only when you click (a shell pane, or a
    /// pane or link made in the last seconds). `program` is the asking
    /// program's file, cleaned and cut.
    PaneVoiceRequest {
        pane: PaneId,
        asking: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        click: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        program: Option<String>,
    },
    /// A program in the pane opened a sign-in page: you open it with a
    /// click. A later one for the same pane takes its place.
    PaneSignIn {
        pane: PaneId,
        link: SignInLink,
    },
    /// To a pane's voice extension only: start a call from this offer.
    PaneVoiceOffer {
        call: String,
        sdp_offer: String,
    },
    /// To a pane's voice extension only: end this call, with why when it
    /// was not you (`voice moved to p4`).
    PaneVoiceHangup {
        call: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// To a pane's voice extension only: its ask ended without a call.
    PaneVoiceDeclined {
        why: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventFrame {
    #[serde(flatten)]
    pub event: Event,
    pub seq: Seq,
}

/// A line from a client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientFrame {
    Hello(Hello),
    Command(Command),
}

impl ClientFrame {
    pub fn parse(line: &str) -> Result<Self, ProtoError> {
        if line.len() > MAX_LINE {
            return Err(ProtoError::TooLong);
        }
        let mut v: serde_json::Value = serde_json::from_str(line)?;
        if let Some(h) = v.get_mut("hello") {
            return Ok(Self::Hello(serde_json::from_value(h.take())?));
        }
        Ok(Self::Command(serde_json::from_value(v)?))
    }

    /// One JSON line, without the newline.
    pub fn to_line(&self) -> String {
        let r = match self {
            Self::Hello(h) => serde_json::to_string(&serde_json::json!({ "hello": h })),
            Self::Command(c) => serde_json::to_string(c),
        };
        r.unwrap_or_default()
    }
}

/// A line from the server.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerFrame {
    Hello(HelloAnswer),
    Answer(Answer),
    Event(EventFrame),
}

impl ServerFrame {
    pub fn parse(line: &str) -> Result<Self, ProtoError> {
        if line.len() > MAX_LINE {
            return Err(ProtoError::TooLong);
        }
        let mut v: serde_json::Value = serde_json::from_str(line)?;
        if let Some(h) = v.get_mut("hello") {
            return Ok(Self::Hello(serde_json::from_value(h.take())?));
        }
        if v.get("event").is_some() {
            return Ok(Self::Event(serde_json::from_value(v)?));
        }
        Ok(Self::Answer(serde_json::from_value(v)?))
    }

    /// One JSON line, without the newline.
    pub fn to_line(&self) -> String {
        let r = match self {
            Self::Hello(h) => serde_json::to_string(&serde_json::json!({ "hello": h })),
            Self::Answer(a) => serde_json::to_string(a),
            Self::Event(e) => serde_json::to_string(e),
        };
        r.unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(id: u64) -> PaneInfo {
        PaneInfo {
            id: PaneId::new(id),
            kind: PaneKind::Agent,
            title: "T-42 rate limiting".into(),
            cwd: "/home/me/api-wt/rate-limit".into(),
            harness: Some("omp".into()),
            model: Some("opus".into()),
            workspace: None,
            lamp: Lamp::NeedsYou,
            unseen: true,
            summary: None,
            session: None,
            exit: None,
            task: None,
            created: 1_800_000_000,
            voice: false,
        }
    }

    #[test]
    fn hello_round_trip() {
        let f = ClientFrame::Hello(Hello::new(ClientKind::Window));
        let line = f.to_line();
        assert!(line.starts_with("{\"hello\":{"), "{line}");
        assert_eq!(ClientFrame::parse(&line).unwrap(), f);
    }

    #[test]
    fn commands_have_the_documented_shape() {
        let ping = ClientFrame::Command(Command {
            id: 1,
            req: Request::Ping,
        });
        assert_eq!(ping.to_line(), r#"{"id":1,"cmd":"ping"}"#);
        assert_eq!(
            ClientFrame::parse(r#"{"id":1,"cmd":"ping"}"#).unwrap(),
            ping
        );

        let close =
            ClientFrame::parse(r#"{"id":2,"cmd":"pane_close","args":{"pane":"p3"}}"#).unwrap();
        assert_eq!(
            close,
            ClientFrame::Command(Command {
                id: 2,
                req: Request::PaneClose {
                    pane: PaneId::new(3)
                }
            })
        );
        assert!(
            ClientFrame::parse(r#"{"id":2,"cmd":"pane_close","args":{"pane":"p3;x"}}"#).is_err()
        );
        assert!(ClientFrame::parse(r#"{"id":2,"cmd":"rm_rf"}"#).is_err());
    }

    #[test]
    fn every_request_round_trips() {
        let reqs = vec![
            Request::Ping,
            Request::Snapshot,
            Request::HarnessList,
            Request::AgentOpen(AgentOpen {
                harness: "omp".into(),
                title: "T-42".into(),
                cwd: "/srv/work".into(),
                model: Some("opus".into()),
                permission: Some(PermissionLevel::Auto),
                effort: Some("high".into()),
                workspace: None,
            }),
            Request::PaneOpen(PaneOpen {
                kind: PaneKind::Shell,
                title: "shell".into(),
                cwd: "/tmp".into(),
                argv: vec!["/bin/sh".into()],
                env: BTreeMap::new(),
                harness: None,
                model: None,
                workspace: None,
                task: Some(TaskId::new(42)),
            }),
            Request::PaneClose {
                pane: PaneId::new(1),
            },
            Request::PaneCapture {
                pane: PaneId::new(1),
                lines: 40,
            },
            Request::PaneSeen {
                pane: PaneId::new(1),
            },
            Request::PanePaste {
                pane: PaneId::new(1),
                text: "hi".into(),
                enter: false,
            },
            Request::PaneTask {
                pane: PaneId::new(1),
                task: Some(TaskId::new(42)),
            },
            Request::PaneTask {
                pane: PaneId::new(1),
                task: None,
            },
            Request::StateReport(StateReport {
                pane: PaneId::new(1),
                event: StateEvent::Turn,
                session: Some("abc".into()),
                summary: Some("done".into()),
                time: 5,
            }),
            Request::VoiceMute {
                call_id: "v0123456789abcdef".into(),
                muted: true,
            },
        ];
        for (i, req) in reqs.into_iter().enumerate() {
            let f = ClientFrame::Command(Command { id: i as u64, req });
            let back = ClientFrame::parse(&f.to_line()).unwrap();
            assert_eq!(back, f);
        }
    }

    #[test]
    fn answers_and_events_have_the_documented_shape() {
        let ok = ServerFrame::Answer(Answer::ok(7, &Captured { text: "x".into() }));
        assert_eq!(ok.to_line(), r#"{"id":7,"ok":{"text":"x"}}"#);
        assert_eq!(ServerFrame::parse(&ok.to_line()).unwrap(), ok);

        let err = ServerFrame::Answer(Answer::err(8, "no such pane"));
        assert_eq!(err.to_line(), r#"{"id":8,"err":"no such pane"}"#);
        assert_eq!(ServerFrame::parse(&err.to_line()).unwrap(), err);

        let ev = ServerFrame::Event(EventFrame {
            event: Event::PaneUpdated(pane(4)),
            seq: Seq(9, 3),
        });
        let line = ev.to_line();
        assert!(
            line.starts_with(r#"{"event":"pane_updated","payload":{"id":"p4""#),
            "{line}"
        );
        assert!(line.ends_with(r#""seq":[9,3]}"#), "{line}");
        assert_eq!(ServerFrame::parse(&line).unwrap(), ev);

        let hello = ServerFrame::Hello(HelloAnswer {
            ok: false,
            proto: PROTO,
            version: VERSION.into(),
            build: BUILD.into(),
            boot: 1,
            resumed: false,
            why: Some("proto 2 wanted".into()),
        });
        assert_eq!(ServerFrame::parse(&hello.to_line()).unwrap(), hello);

        let caption = ServerFrame::Event(EventFrame {
            event: Event::VoiceCaption(VoiceCaption {
                role: Role::You,
                text: "What waits".into(),
                r#final: false,
            }),
            seq: Seq(9, 4),
        });
        let line = caption.to_line();
        assert!(
            line.starts_with(
                r#"{"event":"voice_caption","payload":{"role":"you","text":"What waits","final":false}"#
            ),
            "{line}"
        );
        assert_eq!(ServerFrame::parse(&line).unwrap(), caption);
        assert!(
            Request::VoiceMute {
                call_id: "v1".into(),
                muted: false
            }
            .allowed(ClientKind::Window)
        );
        assert!(
            !Request::VoiceMute {
                call_id: "v1".into(),
                muted: false
            }
            .allowed(ClientKind::Manager)
        );
    }

    #[test]
    fn long_lines_are_refused() {
        let line = "x".repeat(MAX_LINE + 1);
        assert!(matches!(
            ClientFrame::parse(&line),
            Err(ProtoError::TooLong)
        ));
        assert!(matches!(
            ServerFrame::parse(&line),
            Err(ProtoError::TooLong)
        ));
    }

    #[test]
    fn scopes() {
        let open = Request::PaneOpen(PaneOpen {
            kind: PaneKind::Shell,
            title: "s".into(),
            cwd: "/".into(),
            argv: vec!["sh".into()],
            env: BTreeMap::new(),
            harness: None,
            model: None,
            workspace: None,
            task: None,
        });
        assert!(open.allowed(ClientKind::Window));
        assert!(!open.allowed(ClientKind::Hook));
        assert!(!open.allowed(ClientKind::Manager));
        let report = Request::StateReport(StateReport {
            pane: PaneId::new(1),
            event: StateEvent::Working,
            session: None,
            summary: None,
            time: 0,
        });
        assert!(report.allowed(ClientKind::Hook));
        assert!(!report.allowed(ClientKind::Window));
        assert!(Request::Ping.allowed(ClientKind::Hook));
    }

    #[test]
    fn pane_voice_commands_are_split_between_window_and_extension() {
        let start = Request::PaneVoiceStart {
            pane: PaneId::new(2),
            sdp_offer: "v=0\r\n".into(),
        };
        assert!(start.allowed(ClientKind::Window));
        assert!(!start.allowed(ClientKind::PaneExt));
        assert!(!start.allowed(ClientKind::Manager));
        let answer = Request::PaneVoiceAnswer {
            call: "c0123456789abcdef".into(),
            sdp_answer: "v=0\r\n".into(),
        };
        assert!(answer.allowed(ClientKind::PaneExt));
        for client in [
            ClientKind::Window,
            ClientKind::Cli,
            ClientKind::Hook,
            ClientKind::Manager,
        ] {
            assert!(!answer.allowed(client), "{client:?}");
            assert!(!Request::PaneVoiceAsk.allowed(client), "{client:?}");
        }
        // The extension reaches nothing else.
        assert!(!Request::Snapshot.allowed(ClientKind::PaneExt));
        assert!(
            !Request::PaneSeen {
                pane: PaneId::new(1)
            }
            .allowed(ClientKind::PaneExt)
        );
        assert!(Request::Ping.allowed(ClientKind::PaneExt));
        // Only `deck pane-attach` (the CLI) asks deckd for a pane's tmux pane.
        let target = Request::PaneTmux {
            pane: PaneId::new(1),
        };
        assert!(target.allowed(ClientKind::Cli));
        for client in [
            ClientKind::Window,
            ClientKind::Hook,
            ClientKind::Manager,
            ClientKind::PaneExt,
        ] {
            assert!(!target.allowed(client), "{client:?}");
        }
    }

    #[test]
    fn a_pane_extension_hello_carries_its_pane_and_others_leave_it_out() {
        let plain = ClientFrame::Hello(Hello::new(ClientKind::Window)).to_line();
        assert!(!plain.contains("pane"), "{plain}");
        let mut h = Hello::new(ClientKind::PaneExt);
        h.pane = Some(PaneId::new(7));
        let line = ClientFrame::Hello(h.clone()).to_line();
        assert!(line.contains(r#""client":"pane_ext""#), "{line}");
        assert!(line.contains(r#""pane":"p7""#), "{line}");
        assert_eq!(
            ClientFrame::parse(&line).unwrap(),
            ClientFrame::Hello(h.clone())
        );

        let hangup = |reason: Option<&str>| {
            ServerFrame::Event(EventFrame {
                event: Event::PaneVoiceHangup {
                    call: "c0123456789abcdef".into(),
                    reason: reason.map(str::to_owned),
                },
                seq: Seq(1, 0),
            })
            .to_line()
        };
        assert!(!hangup(None).contains("reason"), "{}", hangup(None));
        assert!(hangup(Some("voice moved to p4")).contains(r#""reason":"voice moved to p4""#));

        let offer = ServerFrame::Event(EventFrame {
            event: Event::PaneVoiceOffer {
                call: "c0123456789abcdef".into(),
                sdp_offer: "v=0\r\n".into(),
            },
            seq: Seq(1, 0),
        });
        assert_eq!(ServerFrame::parse(&offer.to_line()).unwrap(), offer);
        let ended = r#"{"id":4,"cmd":"pane_voice_ended","args":{"call":"c0123456789abcdef"}}"#;
        match ClientFrame::parse(ended).unwrap() {
            ClientFrame::Command(c) => assert_eq!(
                c.req,
                Request::PaneVoiceEnded {
                    call: "c0123456789abcdef".into(),
                    error: None
                }
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn agent_open_validation() {
        let mut a = AgentOpen {
            harness: "claude".into(),
            title: "T-1".into(),
            cwd: "/srv/work".into(),
            model: None,
            permission: None,
            effort: None,
            workspace: None,
        };
        assert!(a.validate().is_ok());
        a.harness = "../claude".into();
        assert!(a.validate().is_err());
        a.harness = "claude".into();
        a.model = Some("-p".into());
        assert!(a.validate().is_err());
        assert!(!Request::AgentOpen(a).allowed(ClientKind::Manager));
    }

    #[test]
    fn pane_open_validation() {
        let mut p = PaneOpen {
            kind: PaneKind::Agent,
            title: "T-1".into(),
            cwd: "/srv/work".into(),
            argv: vec!["claude".into(), "--model".into(), "opus".into()],
            env: BTreeMap::from([("NODE_ENV".into(), "test".into())]),
            harness: Some("claude".into()),
            model: Some("opus".into()),
            workspace: Some("api-rate-limit".into()),
            task: None,
        };
        assert!(p.validate().is_ok());
        p.env.insert("DECK_PANE".into(), "p9".into());
        assert!(p.validate().is_err(), "a client cannot set DECK_ variables");
        p.env.remove("DECK_PANE");
        p.cwd = "relative".into();
        assert!(p.validate().is_err());
        p.cwd = "/srv".into();
        p.title = "a\x1b]0;x\x07".into();
        assert!(p.validate().is_err());
        p.title = "ok".into();
        p.model = Some("--yolo".into());
        assert!(p.validate().is_err());
    }

    #[test]
    fn state_reports_are_cleaned() {
        let mut r = StateReport {
            pane: PaneId::new(1),
            event: StateEvent::Turn,
            session: Some("4f2a-9c".into()),
            summary: Some("Moved links\n\x1b[2Jto SQLite.".into()),
            time: 0,
        };
        r.sanitize().unwrap();
        assert_eq!(r.summary.as_deref(), Some("Moved links [2Jto SQLite."));
        r.session = Some("../../x".into());
        assert!(r.sanitize().is_err());
    }

    #[test]
    fn lamps() {
        assert!(Lamp::NeedsYou.wants_you());
        assert!(!Lamp::Working.wants_you());
        assert!(Lamp::NeedsYou.urgency() < Lamp::YourTurn.urgency());
        assert_eq!(StateEvent::Turn.lamp(), Some(Lamp::YourTurn));
        assert_eq!(StateEvent::Session.lamp(), None);
    }
}
