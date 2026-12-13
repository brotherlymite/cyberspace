//! `deck task`, `deck schedule` and `deck usage` (SPEC 14.6, 15.8, 11.7).
//! Each connects to deckd as a CLI client and prints readable text, or
//! the protocol's JSON with `--json`.

use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::Subcommand;
use deck_proto::{
    ClientKind, HistoryEntry, Priority, Request, ScheduleInfo, ScheduleKind, StepMode, TaskDraft,
    TaskId, TaskInfo, TaskStatus, TaskWorkspace, UsageReport,
    tasks::{MAX_NOTE, MAX_SPEC},
};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::conn::Conn;
use crate::log::utc;
use crate::paths::Paths;
use crate::tasks::{status_name, step_status_name};

/// How long a CLI call may wait for deckd.
const WAIT: Duration = Duration::from_secs(10);

#[derive(Subcommand)]
pub enum TaskCmd {
    /// List the tasks that are not archived.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show a task: its fields, steps, history and spec.
    Show {
        /// The task id, for example T-3.
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Make a task. It starts in Backlog, or Ready with --ready.
    Add {
        #[arg(long)]
        title: String,
        /// A Markdown file with the spec; `-` reads stdin.
        #[arg(long)]
        spec_file: Option<PathBuf>,
        /// The repo on the laptop.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// The workspace folder the task runs in.
        #[arg(long)]
        folder: Option<PathBuf>,
        #[arg(long)]
        ready: bool,
        #[arg(long)]
        json: bool,
    },
    /// Add a note to a task's history.
    Note {
        id: String,
        /// The note; several words are joined with spaces.
        #[arg(required = true, num_args = 1..)]
        text: Vec<String>,
    },
    /// Set a task's status: backlog, ready, blocked or review. Done and
    /// cancelled are set in the window only.
    Move {
        id: String,
        status: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum ScheduleCmd {
    /// List the schedules and their next runs.
    List {
        #[arg(long)]
        json: bool,
    },
}

fn connect() -> Result<Conn, String> {
    let paths = Paths::from_env()?;
    Conn::open(&paths.client_sock(), ClientKind::Cli, Instant::now() + WAIT)
}

fn call<T: DeserializeOwned>(conn: &mut Conn, req: Request) -> Result<(T, Value), String> {
    let value = conn.call(req)?;
    let typed = serde_json::from_value(value.clone())
        .map_err(|e| format!("deckd sent an answer this deck cannot read: {e}"))?;
    Ok((typed, value))
}

fn print_json(v: &Value) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(v).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn task_id(s: &str) -> Result<TaskId, String> {
    TaskId::try_from(s).map_err(|e| e.to_string())
}

pub fn task(cmd: TaskCmd) -> Result<(), String> {
    let mut conn = connect()?;
    match cmd {
        TaskCmd::List { json } => {
            let (tasks, raw): (Vec<TaskInfo>, _) = call(&mut conn, Request::TaskList)?;
            if json {
                return print_json(&raw);
            }
            if tasks.is_empty() {
                println!("no tasks");
            }
            for t in &tasks {
                println!("{}", task_line(t));
            }
            Ok(())
        }
        TaskCmd::Show { id, json } => {
            let task = task_id(&id)?;
            let (info, raw): (TaskInfo, _) =
                call(&mut conn, Request::TaskGet { task: task.clone() })?;
            let (history, raw_history): (Vec<HistoryEntry>, _) =
                call(&mut conn, Request::TaskHistory { task })?;
            if json {
                let mut v = raw;
                if let Value::Object(map) = &mut v {
                    map.insert("history".into(), raw_history);
                }
                return print_json(&v);
            }
            print!("{}", task_text(&info, &history));
            Ok(())
        }
        TaskCmd::Add {
            title,
            spec_file,
            repo,
            folder,
            ready,
            json,
        } => {
            let spec = match spec_file {
                Some(path) => read_spec(&path)?,
                None => String::new(),
            };
            let draft = TaskDraft {
                title,
                spec,
                priority: Priority::Normal,
                labels: Vec::new(),
                repo: repo.map(|p| absolute(&p)).transpose()?,
                workspace: folder
                    .map(|p| absolute(&p))
                    .transpose()?
                    .map(|folder| TaskWorkspace {
                        folder,
                        laptop_folder: None,
                        branch: None,
                    }),
                scope: Vec::new(),
                steps: Vec::new(),
                status: if ready {
                    TaskStatus::Ready
                } else {
                    TaskStatus::Backlog
                },
            };
            let (info, raw): (TaskInfo, _) = call(&mut conn, Request::TaskCreate(draft))?;
            if json {
                return print_json(&raw);
            }
            println!("{}", task_line(&info));
            Ok(())
        }
        TaskCmd::Note { id, text } => {
            let text = text.join(" ");
            if text.len() > MAX_NOTE {
                return Err(format!("a note has at most {MAX_NOTE} bytes"));
            }
            let (info, _): (TaskInfo, _) = call(
                &mut conn,
                Request::TaskNote {
                    task: task_id(&id)?,
                    text,
                },
            )?;
            println!("noted on {}", info.id);
            Ok(())
        }
        TaskCmd::Move { id, status, json } => {
            let status: TaskStatus = serde_json::from_value(Value::String(
                status.to_ascii_lowercase(),
            ))
            .map_err(|_| {
                format!(
                    "bad status {status:?}: want backlog, ready, blocked, review, done or cancelled"
                )
            })?;
            let (info, raw): (TaskInfo, _) = call(
                &mut conn,
                Request::TaskMove {
                    task: task_id(&id)?,
                    status,
                },
            )?;
            if json {
                return print_json(&raw);
            }
            println!("{}", task_line(&info));
            Ok(())
        }
    }
}

pub fn schedule(cmd: ScheduleCmd) -> Result<(), String> {
    let mut conn = connect()?;
    match cmd {
        ScheduleCmd::List { json } => {
            let (list, raw): (Vec<ScheduleInfo>, _) = call(&mut conn, Request::ScheduleList)?;
            if json {
                return print_json(&raw);
            }
            if list.is_empty() {
                println!("no schedules");
            }
            for s in &list {
                println!("{}", schedule_line(s));
            }
            Ok(())
        }
    }
}

pub fn usage(json: bool) -> Result<(), String> {
    let mut conn = connect()?;
    let (list, raw): (Vec<UsageReport>, _) = call(&mut conn, Request::UsageList)?;
    if json {
        return print_json(&raw);
    }
    if list.is_empty() {
        println!("no usage reads yet");
    }
    for r in &list {
        print!("{}", usage_text(r));
    }
    Ok(())
}

/// The spec from a file or stdin, at most the protocol's limit.
fn read_spec(path: &Path) -> Result<String, String> {
    let mut text = String::new();
    let limit = MAX_SPEC as u64 + 1;
    let read = if path == Path::new("-") {
        std::io::stdin().take(limit).read_to_string(&mut text)
    } else {
        std::fs::File::open(path).and_then(|f| f.take(limit).read_to_string(&mut text))
    };
    read.map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if text.len() > MAX_SPEC {
        return Err(format!("the spec is longer than {MAX_SPEC} bytes"));
    }
    Ok(text)
}

/// An absolute path: a relative one is taken from the current folder, and
/// links are resolved when the path exists.
fn absolute(path: &Path) -> Result<String, String> {
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("cannot read the current folder: {e}"))?
            .join(path)
    };
    let full = std::fs::canonicalize(&full).unwrap_or(full);
    full.to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{} is not a UTF-8 path", full.display()))
}

fn priority_name(p: Priority) -> &'static str {
    match p {
        Priority::High => "high",
        Priority::Normal => "normal",
        Priority::Low => "low",
    }
}

/// One line: id, status, priority, title, step progress, queue place.
pub fn task_line(t: &TaskInfo) -> String {
    let mut line = format!(
        "{:<7} {:<9} {:<6} {}",
        t.id.as_str(),
        status_name(t.status),
        priority_name(t.priority),
        t.title
    );
    if !t.steps.is_empty() {
        let done = t
            .steps
            .iter()
            .filter(|s| s.state.status == deck_proto::StepStatus::Done)
            .count();
        let _ = write!(line, "  [{done}/{} steps]", t.steps.len());
    }
    if let Some(q) = t.queued {
        let _ = write!(line, "  queue #{}", q + 1);
    }
    if let Some(b) = &t.blocked {
        let _ = write!(line, "  ({b})");
    }
    line
}

fn task_text(t: &TaskInfo, history: &[HistoryEntry]) -> String {
    let mut out = format!("{}  {}\n", t.id, t.title);
    let field = |out: &mut String, name: &str, value: &str| {
        let _ = writeln!(out, "  {name:<10} {value}");
    };
    field(&mut out, "status", status_name(t.status));
    if let Some(b) = &t.blocked {
        field(&mut out, "blocked", b);
    }
    field(&mut out, "priority", priority_name(t.priority));
    if !t.labels.is_empty() {
        field(&mut out, "labels", &t.labels.join(", "));
    }
    if let Some(r) = &t.repo {
        field(&mut out, "repo", r);
    }
    if let Some(w) = &t.workspace {
        field(&mut out, "folder", &w.folder);
    }
    if !t.scope.is_empty() {
        field(&mut out, "scope", &t.scope.join(", "));
    }
    if let Some(q) = t.queued {
        field(&mut out, "queue", &format!("#{}", q + 1));
    }
    field(&mut out, "created", &utc(t.created));
    if !t.steps.is_empty() {
        out.push_str("\nsteps\n");
        for (i, s) in t.steps.iter().enumerate() {
            let mode = match s.spec.mode {
                StepMode::Interactive => "interactive",
                StepMode::Headless => "headless",
            };
            let _ = write!(
                out,
                "  {}. {}  {} {}  {}",
                i + 1,
                s.spec.name,
                s.spec.harness,
                mode,
                step_status_name(s.state.status)
            );
            if let Some(p) = &s.state.pane {
                let _ = write!(out, "  pane {p}");
            }
            if let Some(code) = s.state.exit {
                let _ = write!(out, "  exit {code}");
            }
            out.push('\n');
            if let Some(r) = &s.state.result {
                for line in r.lines() {
                    let _ = writeln!(out, "       {line}");
                }
            }
        }
    }
    if !history.is_empty() {
        out.push_str("\nhistory\n");
        for h in history {
            let who = serde_json::to_value(h.who)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            let _ = writeln!(out, "  {}  {who:<8} {}", utc(h.at), h.text);
        }
    }
    if !t.spec.trim().is_empty() {
        out.push_str("\nspec\n");
        out.push_str(&t.spec);
        if !t.spec.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

fn schedule_line(s: &ScheduleInfo) -> String {
    let when = match &s.kind {
        ScheduleKind::Once { at } => format!("once at {}", utc(*at)),
        ScheduleKind::Repeat {
            days,
            time,
            time_zone,
        } => {
            let days: Vec<String> = days
                .iter()
                .map(|d| {
                    serde_json::to_value(d)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_default()
                })
                .collect();
            format!("{} at {time} {time_zone}", days.join(","))
        }
        ScheduleKind::BeforeReset {
            harness,
            window,
            hours_before,
            min_percent,
            reserve_percent,
            ..
        } => format!(
            "{hours_before} h before {harness} {window:?} resets, if {min_percent}% is left, keep {reserve_percent}%"
        ),
    };
    let mut line = format!("{:<6} {:<7} {when}", s.id.as_str(), s.task.as_str());
    if s.paused {
        line.push_str("  paused");
    }
    match s.next_run {
        Some(at) => {
            let _ = write!(line, "  next {}", utc(at));
        }
        None => line.push_str("  no next run"),
    }
    if let Some(last) = &s.last {
        let outcome = serde_json::to_value(last.outcome)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        let _ = write!(line, "  last {outcome}");
        if let Some(r) = &last.reason {
            let _ = write!(line, " ({r})");
        }
    }
    line
}

/// One harness's usage, its windows under the account they belong to.
fn usage_text(r: &UsageReport) -> String {
    let mut out = format!("{}  read {}\n", r.harness, utc(r.read_at));
    if let Some(e) = &r.error {
        // A plain state (not installed, signed out) is no error.
        let label = if r.state.is_some() { "" } else { "error: " };
        let _ = writeln!(out, "  {label}{e}");
    }
    for group in r.windows.chunk_by(|a, b| a.account == b.account) {
        let indent = match group.first().and_then(|w| w.account.as_deref()) {
            Some(account) => {
                let _ = writeln!(out, "  {account}");
                "    "
            }
            None => "  ",
        };
        for w in group {
            let left = w
                .remaining_percent
                .map_or("unknown".to_owned(), |p| format!("{p}% left"));
            let reset = w
                .resets_at
                .map_or(String::new(), |t| format!(", resets {}", utc(t)));
            let name = if w.name.is_empty() { "-" } else { &w.name };
            let _ = writeln!(out, "{indent}{name}: {left}{reset}");
        }
    }
    for account in &r.accounts_without_usage {
        let _ = writeln!(out, "  {account}\n    no usage numbers");
    }
    out
}

#[cfg(test)]
mod tests {
    use deck_proto::{Actor, Step, StepSpec, StepState, StepStatus};

    use super::*;

    #[test]
    fn task_lines_show_progress_queue_and_why_blocked() {
        let mut t = TaskInfo {
            id: TaskId::new(4),
            title: "Fix login".into(),
            spec: String::new(),
            status: TaskStatus::Blocked,
            priority: Priority::High,
            labels: vec![],
            repo: None,
            workspace: None,
            scope: vec![],
            steps: vec![],
            blocked: Some("step 1 failed".into()),
            created_by: Actor::Cli,
            created: 0,
            updated: 0,
            started: None,
            done: None,
            queued: Some(0),
        };
        let spec = StepSpec {
            name: "a".into(),
            harness: "h".into(),
            model: None,
            effort: None,
            permission: None,
            mode: StepMode::Headless,
            readonly: false,
            gate: deck_proto::Gate::Auto,
            prompt: "p".into(),
            max_minutes: None,
        };
        t.steps = vec![
            Step {
                spec: spec.clone(),
                state: StepState {
                    status: StepStatus::Done,
                    ..Default::default()
                },
            },
            Step {
                spec,
                state: StepState::default(),
            },
        ];
        assert_eq!(
            task_line(&t),
            "T-4     blocked   high   Fix login  [1/2 steps]  queue #1  (step 1 failed)"
        );
    }
}
