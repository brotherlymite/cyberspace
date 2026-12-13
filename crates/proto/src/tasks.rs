//! Tasks, steps, the queue, schedules and usage (SPEC 14, 15, 11.7).
//!
//! Every type that comes from a client has a `validate` that checks sizes,
//! names and paths before deckd stores it.

use serde::{Deserialize, Deserializer, Serialize};

use crate::ids::{self, PaneId, ScheduleId, TaskId};
use crate::{PermissionLevel, ProtoError, check_cwd, check_title, invalid};

/// Limits for task text.
pub const MAX_SPEC: usize = 64 * 1024;
pub const MAX_PROMPT: usize = 32 * 1024;
pub const MAX_RESULT: usize = 16 * 1024;
pub const MAX_NOTE: usize = 4 * 1024;
pub const MAX_STEPS: usize = 12;
pub const MAX_LABELS: usize = 12;
pub const MAX_SCOPE: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Backlog,
    Ready,
    Running,
    Blocked,
    Review,
    Done,
    Cancelled,
}

impl TaskStatus {
    /// Statuses that only you may set: the deck and other clients never do (SPEC 14.2).
    pub fn window_only(self) -> bool {
        matches!(self, TaskStatus::Done | TaskStatus::Cancelled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    High,
    #[default]
    Normal,
    Low,
}

/// Who made a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    You,
    Manager,
    Telegram,
    Cli,
    Agent,
    Deck,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepMode {
    #[default]
    Interactive,
    Headless,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gate {
    #[default]
    Auto,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    #[default]
    Pending,
    /// A manual gate waits for your OK.
    Waiting,
    Running,
    Done,
    Failed,
    /// deckd stopped while the step ran, or the run was stopped.
    Interrupted,
    Skipped,
}

/// What a step runs: one harness run in the task's workspace (SPEC 15.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepSpec {
    pub name: String,
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// `None` takes the host's default for the harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<PermissionLevel>,
    #[serde(default)]
    pub mode: StepMode,
    /// Use the manifest's read-only flags.
    #[serde(default)]
    pub readonly: bool,
    #[serde(default)]
    pub gate: Gate,
    /// The prompt template: `{{task.title}}`, `{{task.spec}}`, `{{prev.result}}`,
    /// `{{changes}}`, `{{workdir}}`.
    pub prompt: String,
    /// A headless run that takes longer is stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_minutes: Option<u32>,
}

impl StepSpec {
    pub fn validate(&self) -> Result<(), ProtoError> {
        check_title(&self.name)?;
        ids::check_slug("harness", &self.harness, 32)?;
        if let Some(m) = &self.model {
            ids::check_model(m)?;
        }
        if let Some(e) = &self.effort {
            ids::check_slug("effort", e, 16)?;
        }
        check_text("prompt", &self.prompt, MAX_PROMPT)?;
        if self.prompt.trim().is_empty() {
            return Err(invalid("a step needs a prompt"));
        }
        if self.max_minutes.is_some_and(|m| m == 0 || m > 24 * 60) {
            return Err(invalid("max_minutes must be 1 to 1440"));
        }
        Ok(())
    }
}

/// What happened to a step. Set by deckd only.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StepState {
    #[serde(default)]
    pub status: StepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<PaneId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    /// The final text of a headless run, cleaned and cut to [`MAX_RESULT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    #[serde(flatten)]
    pub spec: StepSpec,
    #[serde(default)]
    pub state: StepState,
}

/// Where a task works. `folder` is on the host; in local mode it is the
/// laptop folder too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskWorkspace {
    pub folder: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub laptop_folder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

impl TaskWorkspace {
    pub fn validate(&self) -> Result<(), ProtoError> {
        check_cwd(&self.folder)?;
        if let Some(f) = &self.laptop_folder {
            check_cwd(f)?;
        }
        if let Some(b) = &self.branch {
            check_text("branch", b, 200)?;
        }
        Ok(())
    }
}

/// A task as clients see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskInfo {
    pub id: TaskId,
    pub title: String,
    /// Markdown (SPEC 14.3).
    pub spec: String,
    pub status: TaskStatus,
    pub priority: Priority,
    #[serde(default)]
    pub labels: Vec<String>,
    /// The repo on the laptop, for lanes and workspace preparation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<TaskWorkspace>,
    /// Paths or globs the task should touch (SPEC 10.7). Empty: the whole repo.
    #[serde(default)]
    pub scope: Vec<String>,
    #[serde(default)]
    pub steps: Vec<Step>,
    /// Why the task is Blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
    pub created_by: Actor,
    pub created: i64,
    pub updated: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<i64>,
    /// Place in the queue, from 0; `None` when not queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued: Option<u32>,
}

/// A new task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDraft {
    pub title: String,
    #[serde(default)]
    pub spec: String,
    #[serde(default)]
    pub priority: Priority,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<TaskWorkspace>,
    #[serde(default)]
    pub scope: Vec<String>,
    #[serde(default)]
    pub steps: Vec<StepSpec>,
    /// Backlog or Ready.
    #[serde(default = "backlog")]
    pub status: TaskStatus,
}

fn backlog() -> TaskStatus {
    TaskStatus::Backlog
}

impl TaskDraft {
    pub fn validate(&self) -> Result<(), ProtoError> {
        check_title(&self.title)?;
        check_text("spec", &self.spec, MAX_SPEC)?;
        check_labels(&self.labels)?;
        if let Some(r) = &self.repo {
            check_cwd(r)?;
        }
        if let Some(w) = &self.workspace {
            w.validate()?;
        }
        check_scope(&self.scope)?;
        check_steps(&self.steps)?;
        if !matches!(self.status, TaskStatus::Backlog | TaskStatus::Ready) {
            return Err(invalid("a new task starts in Backlog or Ready"));
        }
        Ok(())
    }
}

/// A change to a task. Missing fields stay as they are; `repo` and
/// `workspace` set to `null` clear them. Steps can only change while no step runs.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TaskPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<Priority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
    #[serde(
        default,
        deserialize_with = "nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub repo: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace: Option<Option<TaskWorkspace>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<Vec<StepSpec>>,
}

/// `null` becomes `Some(None)`; a missing field stays `None` (with `default`).
fn nullable<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

impl TaskPatch {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if let Some(t) = &self.title {
            check_title(t)?;
        }
        if let Some(s) = &self.spec {
            check_text("spec", s, MAX_SPEC)?;
        }
        if let Some(l) = &self.labels {
            check_labels(l)?;
        }
        if let Some(Some(r)) = &self.repo {
            check_cwd(r)?;
        }
        if let Some(Some(w)) = &self.workspace {
            w.validate()?;
        }
        if let Some(s) = &self.scope {
            check_scope(s)?;
        }
        if let Some(s) = &self.steps {
            check_steps(s)?;
        }
        Ok(())
    }
}

/// One line of a task's history (SPEC 14.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub at: i64,
    pub who: Actor,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Weekday {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

/// When a schedule runs (SPEC 15.6, 15.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleKind {
    /// Once, at a Unix time in seconds.
    Once { at: i64 },
    /// On these days at `time` ("HH:MM") in an IANA time zone.
    Repeat {
        days: Vec<Weekday>,
        time: String,
        time_zone: String,
    },
    /// In the last `hours_before` hours before a usage window of `harness`
    /// resets, when at least `min_percent` is left; stop when `reserve_percent` is reached.
    BeforeReset {
        harness: String,
        /// Matches a usage window by name, or by account and name
        /// (`anthropic · you@example.com · Claude 7 Day`), case-insensitive
        /// (`weekly`, `Gemini Pro`).
        window: String,
        hours_before: u32,
        min_percent: u8,
        reserve_percent: u8,
        /// Run even when the usage cannot be read.
        #[serde(default)]
        when_unknown_run: bool,
    },
}

impl ScheduleKind {
    pub fn validate(&self) -> Result<(), ProtoError> {
        match self {
            ScheduleKind::Once { at } => {
                if *at <= 0 {
                    return Err(invalid("a time is needed"));
                }
            }
            ScheduleKind::Repeat {
                days,
                time,
                time_zone,
            } => {
                if days.is_empty() {
                    return Err(invalid("pick at least one day"));
                }
                let mut sorted = days.clone();
                sorted.sort();
                sorted.dedup();
                if sorted.len() != days.len() {
                    return Err(invalid("a day is listed twice"));
                }
                parse_hhmm(time)?;
                check_time_zone(time_zone)?;
            }
            ScheduleKind::BeforeReset {
                harness,
                window,
                hours_before,
                min_percent,
                reserve_percent,
                ..
            } => {
                ids::check_slug("harness", harness, 32)?;
                check_text("window", window, 64)?;
                if window.trim().is_empty() {
                    return Err(invalid("name the usage window, for example weekly"));
                }
                if !(1..=168).contains(hours_before) {
                    return Err(invalid("hours before the reset must be 1 to 168"));
                }
                if *min_percent > 100 || reserve_percent >= min_percent {
                    return Err(invalid(
                        "the reserve must be below the least percent left, both 0 to 100",
                    ));
                }
            }
        }
        Ok(())
    }
}

/// `HH:MM` on a 24-hour clock, as `(hour, minute)`.
pub fn parse_hhmm(s: &str) -> Result<(u8, u8), ProtoError> {
    let bad = || invalid(format!("bad time {s:?}: want HH:MM"));
    let (h, m) = s.split_once(':').ok_or_else(bad)?;
    if h.len() != 2 || m.len() != 2 {
        return Err(bad());
    }
    let h: u8 = h.parse().map_err(|_| bad())?;
    let m: u8 = m.parse().map_err(|_| bad())?;
    if h > 23 || m > 59 {
        return Err(bad());
    }
    Ok((h, m))
}

/// An IANA zone name such as `Europe/Berlin` or `UTC`. deckd checks that it exists.
fn check_time_zone(s: &str) -> Result<(), ProtoError> {
    let ok = !s.is_empty()
        && s.len() <= 64
        && !s.starts_with(['/', '.', '-'])
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_+-/".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(invalid(format!("bad time zone {s:?}")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleDraft {
    pub task: TaskId,
    #[serde(flatten)]
    pub kind: ScheduleKind,
    /// How late a missed run may still start, in minutes (default 60).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace_minutes: Option<u32>,
    /// Put a run that hit a limit back in line, 5 minutes after the reset.
    #[serde(default)]
    pub retry_after_reset: bool,
}

impl ScheduleDraft {
    pub fn validate(&self) -> Result<(), ProtoError> {
        self.kind.validate()?;
        if self.grace_minutes.is_some_and(|g| g > 24 * 60) {
            return Err(invalid("grace must be at most 1440 minutes"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunOutcome {
    Started,
    Finished,
    Skipped,
    Missed,
    Failed,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRun {
    pub planned_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<i64>,
    pub outcome: RunOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleInfo {
    pub id: ScheduleId,
    pub task: TaskId,
    #[serde(flatten)]
    pub kind: ScheduleKind,
    pub grace_minutes: u32,
    pub retry_after_reset: bool,
    pub paused: bool,
    /// The next planned start, Unix seconds. For "before reset" it follows the
    /// last usage read and moves when the reset time moves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<ScheduleRun>,
    pub created: i64,
}

/// One quota window of a harness (SPEC 11.7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageWindowInfo {
    pub name: String,
    /// Whose window it is when the harness signs in to several accounts,
    /// such as `anthropic · you@example.com`. Untrusted text from the
    /// harness, cleaned and cut. It may hold an email: never log it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_percent: Option<u8>,
    /// Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
}

/// Why a usage read has no windows, when that is a plain state of the
/// harness rather than a failure. [`UsageReport::error`] says it in words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageState {
    /// The usage command's program is not on the host.
    NotInstalled,
    /// The harness answered, but no account is signed in.
    SignedOut,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageReport {
    pub harness: String,
    pub read_at: i64,
    #[serde(default)]
    pub windows: Vec<UsageWindowInfo>,
    /// Signed-in accounts that gave no numbers (their read failed, or the
    /// harness turned them off), named like [`UsageWindowInfo::account`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts_without_usage: Vec<String>,
    /// Why the last read failed, or the words for `state`. Either way
    /// there are no windows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Set when `error` is a plain state, not a failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<UsageState>,
}

fn check_text(what: &str, s: &str, max: usize) -> Result<(), ProtoError> {
    if s.len() > max {
        return Err(invalid(format!("the {what} is longer than {max} bytes")));
    }
    if s.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
        return Err(invalid(format!("the {what} has a control character")));
    }
    Ok(())
}

fn check_labels(labels: &[String]) -> Result<(), ProtoError> {
    if labels.len() > MAX_LABELS {
        return Err(invalid(format!("at most {MAX_LABELS} labels")));
    }
    labels
        .iter()
        .try_for_each(|l| ids::check_slug("label", l, 32).map_err(ProtoError::from))
}

fn check_scope(scope: &[String]) -> Result<(), ProtoError> {
    if scope.len() > MAX_SCOPE {
        return Err(invalid(format!("at most {MAX_SCOPE} scope paths")));
    }
    for s in scope {
        let ok = !s.trim().is_empty()
            && s.len() <= 200
            && !s.starts_with('/')
            && !s.split('/').any(|part| part == "..")
            && !s.chars().any(char::is_control);
        if !ok {
            return Err(invalid(format!(
                "bad scope path {s:?}: use a relative path or glob"
            )));
        }
    }
    Ok(())
}

fn check_steps(steps: &[StepSpec]) -> Result<(), ProtoError> {
    if steps.len() > MAX_STEPS {
        return Err(invalid(format!("at most {MAX_STEPS} steps")));
    }
    steps.iter().try_for_each(StepSpec::validate)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step() -> StepSpec {
        StepSpec {
            name: "implement".into(),
            harness: "omp".into(),
            model: Some("opus".into()),
            effort: Some("high".into()),
            permission: None,
            mode: StepMode::Headless,
            readonly: false,
            gate: Gate::Auto,
            prompt: "Do it.\n\n{{task.spec}}".into(),
            max_minutes: Some(90),
        }
    }

    #[test]
    fn task_ids_and_schedule_ids_are_strict() {
        assert!(TaskId::try_from("T-42").is_ok());
        assert!(TaskId::try_from("T-0").is_err());
        assert!(TaskId::try_from("T42").is_err());
        assert!(TaskId::try_from("S-1").is_err());
        assert!(ScheduleId::try_from("S-7").is_ok());
        assert_eq!(TaskId::new(5).number(), 5);
    }

    #[test]
    fn drafts_start_in_backlog_and_validate() {
        let d: TaskDraft = serde_json::from_str(r#"{"title":"Add rate limiting"}"#).unwrap();
        assert_eq!(d.status, TaskStatus::Backlog);
        assert!(d.validate().is_ok());
        let mut bad = d.clone();
        bad.status = TaskStatus::Done;
        assert!(bad.validate().is_err());
        let mut bad = d.clone();
        bad.scope = vec!["../etc".into()];
        assert!(bad.validate().is_err());
        let mut bad = d;
        bad.steps = vec![StepSpec {
            prompt: " ".into(),
            ..step()
        }];
        assert!(bad.validate().is_err());
    }

    #[test]
    fn patch_null_clears_and_missing_keeps() {
        let p: TaskPatch = serde_json::from_str(r#"{"workspace":null}"#).unwrap();
        assert_eq!(p.workspace, Some(None));
        assert_eq!(p.repo, None);
        let p: TaskPatch = serde_json::from_str(r#"{}"#).unwrap();
        assert_eq!(p.workspace, None);
    }

    #[test]
    fn steps_check_names_and_limits() {
        assert!(step().validate().is_ok());
        assert!(
            StepSpec {
                harness: "-x".into(),
                ..step()
            }
            .validate()
            .is_err()
        );
        assert!(
            StepSpec {
                model: Some("--yolo".into()),
                ..step()
            }
            .validate()
            .is_err()
        );
        assert!(
            StepSpec {
                max_minutes: Some(0),
                ..step()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn schedules_have_a_kind_tag_and_validate() {
        let d: ScheduleDraft = serde_json::from_str(
            r#"{"task":"T-1","kind":"before_reset","harness":"agy","window":"weekly",
                "hours_before":8,"min_percent":20,"reserve_percent":5}"#,
        )
        .unwrap();
        assert!(d.validate().is_ok());
        assert!(!d.retry_after_reset);
        let bad = ScheduleKind::BeforeReset {
            harness: "agy".into(),
            window: "weekly".into(),
            hours_before: 8,
            min_percent: 5,
            reserve_percent: 5,
            when_unknown_run: false,
        };
        assert!(bad.validate().is_err());
        let rep = ScheduleKind::Repeat {
            days: vec![Weekday::Mon, Weekday::Fri],
            time: "07:30".into(),
            time_zone: "Europe/Berlin".into(),
        };
        assert!(rep.validate().is_ok());
        let twice = ScheduleKind::Repeat {
            days: vec![Weekday::Mon, Weekday::Mon],
            time: "07:30".into(),
            time_zone: "UTC".into(),
        };
        assert!(twice.validate().is_err());
        let zone = ScheduleKind::Repeat {
            days: vec![Weekday::Mon],
            time: "07:30".into(),
            time_zone: "../../etc/passwd".into(),
        };
        assert!(zone.validate().is_err());
    }

    #[test]
    fn hhmm() {
        assert_eq!(parse_hhmm("00:00").unwrap(), (0, 0));
        assert_eq!(parse_hhmm("23:59").unwrap(), (23, 59));
        assert!(parse_hhmm("24:00").is_err());
        assert!(parse_hhmm("7:30").is_err());
        assert!(parse_hhmm("07-30").is_err());
    }

    #[test]
    fn window_only_statuses() {
        assert!(TaskStatus::Done.window_only());
        assert!(TaskStatus::Cancelled.window_only());
        assert!(!TaskStatus::Review.window_only());
    }
}
