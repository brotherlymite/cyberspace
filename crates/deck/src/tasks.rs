//! Task rules that need no I/O (SPEC 14, 15.2, 15.4): who may move a task
//! where, prompt templates, and what happens after a step.

use deck_proto::{
    Actor, ClientKind, Gate, Step, StepSpec, StepState, StepStatus, TaskId, TaskInfo, TaskStatus,
};
use serde::{Deserialize, Serialize};

/// The placeholders a step prompt may use.
const PLACEHOLDERS: &[&str] = &[
    "task.title",
    "task.spec",
    "prev.result",
    "changes",
    "workdir",
];

/// Who started the current run of a task. Only queue runs count against
/// `[queue] concurrency`; schedule runs report their outcome to the schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunBy {
    You,
    Queue,
    Schedule,
}

/// A task as deckd keeps it: what clients see, plus who started its run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRow {
    /// `queued` is always `None` here: the queue order fills it in on the way out.
    pub info: TaskInfo,
    /// Set while a run that a start began is going: from the start until
    /// the task leaves Running.
    pub run_by: Option<RunBy>,
}

/// The actor of a client's changes (SPEC 14.7).
pub fn actor(client: ClientKind) -> Actor {
    match client {
        ClientKind::Window => Actor::You,
        ClientKind::Cli => Actor::Cli,
        ClientKind::Manager => Actor::Manager,
        ClientKind::Hook | ClientKind::PaneExt => Actor::Agent,
    }
}

pub fn status_name(s: TaskStatus) -> &'static str {
    match s {
        TaskStatus::Backlog => "backlog",
        TaskStatus::Ready => "ready",
        TaskStatus::Running => "running",
        TaskStatus::Blocked => "blocked",
        TaskStatus::Review => "review",
        TaskStatus::Done => "done",
        TaskStatus::Cancelled => "cancelled",
    }
}

pub fn step_status_name(s: StepStatus) -> &'static str {
    match s {
        StepStatus::Pending => "pending",
        StepStatus::Waiting => "waiting",
        StepStatus::Running => "running",
        StepStatus::Done => "done",
        StepStatus::Failed => "failed",
        StepStatus::Interrupted => "interrupted",
        StepStatus::Skipped => "skipped",
    }
}

/// Whether `client` may move a task from `from` to `to` (SPEC 14.2).
/// Done and Cancelled come only from the window; Running only from a start.
pub fn check_move(
    from: TaskStatus,
    to: TaskStatus,
    client: ClientKind,
    step_running: bool,
) -> Result<(), String> {
    if to.window_only() && client != ClientKind::Window {
        return Err(format!(
            "only you can move a task to {}, in the window",
            status_name(to)
        ));
    }
    if to == TaskStatus::Running {
        return Err("a task becomes running when a step starts; start it instead".into());
    }
    if step_running && from != to {
        return Err("a step runs: stop it first".into());
    }
    Ok(())
}

/// The template sections that a move to Ready warns about when they are
/// empty (SPEC 14.3). A spec with no text at all counts as empty.
pub fn spec_gaps(spec: &str) -> Vec<&'static str> {
    if spec.trim().is_empty() {
        return vec!["goal", "acceptance criteria"];
    }
    let mut gaps = Vec::new();
    for (heading, name) in [
        ("## goal", "goal"),
        ("## acceptance criteria", "acceptance criteria"),
    ] {
        if section_body(spec, heading).is_some_and(|body| !has_content(body)) {
            gaps.push(name);
        }
    }
    gaps
}

/// The text under a `## heading` line, up to the next heading.
fn section_body<'a>(spec: &'a str, heading: &str) -> Option<&'a str> {
    let mut start = None;
    let mut offset = 0;
    for line in spec.split_inclusive('\n') {
        let trimmed = line.trim();
        match start {
            None if trimmed.eq_ignore_ascii_case(heading) => start = Some(offset + line.len()),
            Some(s) if trimmed.starts_with('#') => return Some(&spec[s..offset]),
            _ => {}
        }
        offset += line.len();
    }
    start.map(|s| &spec[s..])
}

/// Text other than empty checklist items (`- [ ]`) and blank lines.
fn has_content(body: &str) -> bool {
    body.lines().any(|l| {
        let l = l.trim();
        let item = l
            .strip_prefix("- [ ]")
            .or_else(|| l.strip_prefix("- [x]"))
            .or_else(|| l.strip_prefix('-'))
            .unwrap_or(l);
        !item.trim().is_empty()
    })
}

/// Each `{{name}}` in a template, in order, with its byte range. `Err`
/// for a `{{` that is never closed.
fn placeholders(template: &str) -> Result<Vec<(usize, usize, &str)>, String> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(i) = template[at..].find("{{") {
        let start = at + i;
        let Some(j) = template[start + 2..].find("}}") else {
            return Err("a {{ is never closed with }}".into());
        };
        let end = start + 2 + j + 2;
        out.push((start, end, template[start + 2..end - 2].trim()));
        at = end;
    }
    Ok(out)
}

/// Check every step's prompt when a task is saved: only the known
/// placeholders, and no `{{prev.result}}` in the first step.
pub fn check_prompts(steps: &[StepSpec]) -> Result<(), String> {
    for (i, step) in steps.iter().enumerate() {
        let n = i + 1;
        for (_, _, name) in placeholders(&step.prompt).map_err(|e| format!("step {n}: {e}"))? {
            if !PLACEHOLDERS.contains(&name) {
                return Err(format!(
                    "step {n} uses an unknown placeholder {{{{{name}}}}}; known: {}",
                    PLACEHOLDERS
                        .iter()
                        .map(|p| format!("{{{{{p}}}}}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            if name == "prev.result" && i == 0 {
                return Err(format!(
                    "step {n} uses {{{{prev.result}}}}, but no step comes before it"
                ));
            }
        }
    }
    Ok(())
}

/// The template uses `{{changes}}`, so the diff must be made first.
pub fn uses_changes(template: &str) -> bool {
    placeholders(template).is_ok_and(|p| p.iter().any(|(_, _, n)| *n == "changes"))
}

/// The values a prompt is filled with.
#[derive(Debug, Clone, Copy)]
pub struct PromptValues<'a> {
    pub title: &'a str,
    pub spec: &'a str,
    pub prev_result: &'a str,
    pub changes: &'a str,
    pub workdir: &'a str,
}

/// Fill a checked template. Values are put in as they are, so a value
/// that holds `{{…}}` is never read as a placeholder.
pub fn render(template: &str, v: &PromptValues<'_>) -> Result<String, String> {
    let mut out = String::with_capacity(template.len() + v.spec.len());
    let mut at = 0;
    for (start, end, name) in placeholders(template)? {
        out.push_str(&template[at..start]);
        out.push_str(match name {
            "task.title" => v.title,
            "task.spec" => v.spec,
            "prev.result" => v.prev_result,
            "changes" => v.changes,
            "workdir" => v.workdir,
            other => return Err(format!("unknown placeholder {{{{{other}}}}}")),
        });
        at = end;
    }
    out.push_str(&template[at..]);
    Ok(out)
}

/// New steps for a task. A step whose spec did not change at its place
/// keeps its state; the others start over.
pub fn replace_steps(old: &[Step], new: Vec<StepSpec>) -> Vec<Step> {
    new.into_iter()
        .enumerate()
        .map(|(i, spec)| {
            let state = old
                .get(i)
                .filter(|s| s.spec == spec)
                .map(|s| s.state.clone())
                .unwrap_or_default();
            Step { spec, state }
        })
        .collect()
}

pub fn running_step(steps: &[Step]) -> Option<usize> {
    steps
        .iter()
        .position(|s| s.state.status == StepStatus::Running)
}

/// The step a start runs: the first one that is not done or skipped.
pub fn next_step(steps: &[Step]) -> Option<usize> {
    steps
        .iter()
        .position(|s| !matches!(s.state.status, StepStatus::Done | StepStatus::Skipped))
}

/// What follows a step that ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum After {
    /// Run this step now.
    Run(usize),
    /// This step waits at a manual gate.
    Wait(usize),
    /// Every step is done: so is the task.
    Done,
    /// The task stops for you, with the reason.
    Blocked(String),
}

/// The pipeline rule (SPEC 15.4): after a step that is done, the next one
/// runs unless its gate is manual; the last one makes the task Done.
/// A step that did not finish blocks the task with `reason`.
pub fn after_step(steps: &[Step], idx: usize, reason: Option<String>) -> After {
    let done = steps
        .get(idx)
        .is_some_and(|s| s.state.status == StepStatus::Done);
    if !done {
        return After::Blocked(
            reason.unwrap_or_else(|| format!("step {} did not finish", idx + 1)),
        );
    }
    match steps
        .iter()
        .skip(idx + 1)
        .position(|s| !matches!(s.state.status, StepStatus::Done | StepStatus::Skipped))
    {
        None => After::Done,
        Some(k) => {
            let next = idx + 1 + k;
            if steps[next].spec.gate == Gate::Manual {
                After::Wait(next)
            } else {
                After::Run(next)
            }
        }
    }
}

/// How a step ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// You stopped it (TaskStop) or the pane was closed.
    You,
    /// It ran past `max_minutes`.
    Timeout(u32),
    /// A "before reset" schedule stopped it to keep its reserve.
    Reserve(u8),
}

/// The status and the blocking reason of a step whose process ended.
pub fn step_end(
    n: usize,
    exit: Option<i32>,
    stop: Option<Stop>,
    limit: bool,
) -> (StepStatus, Option<String>) {
    match stop {
        Some(Stop::You) => (
            StepStatus::Interrupted,
            Some(format!("step {n} was stopped")),
        ),
        Some(Stop::Reserve(p)) => (
            StepStatus::Interrupted,
            Some(format!("stopped to keep your {p}% reserve")),
        ),
        Some(Stop::Timeout(m)) => (
            StepStatus::Failed,
            Some(format!(
                "step {n} ran longer than {m} minutes and was stopped"
            )),
        ),
        None if exit == Some(0) => (StepStatus::Done, None),
        None if limit => (
            StepStatus::Failed,
            Some(format!("step {n} hit a usage limit")),
        ),
        None => (
            StepStatus::Failed,
            Some(match exit {
                Some(code) => format!("step {n} failed with exit code {code}"),
                None => format!("step {n} ended without an exit code"),
            }),
        ),
    }
}

/// True when `text` holds one of the manifest's limit patterns, without
/// regard to case.
pub fn hits_limit(text: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let lower = text.to_lowercase();
    patterns
        .iter()
        .any(|p| !p.is_empty() && lower.contains(&p.to_lowercase()))
}

/// The title of a step's pane: `T-3 implement`.
pub fn pane_title(task: &TaskId, step: &StepSpec) -> String {
    let title = format!("{task} {}", step.name);
    title.chars().take(deck_proto::MAX_TITLE).collect()
}

/// A fresh state for a step about to run.
pub fn running_state(pane: deck_proto::PaneId, at: i64) -> StepState {
    StepState {
        status: StepStatus::Running,
        pane: Some(pane),
        exit: None,
        result: None,
        started: Some(at),
        ended: None,
    }
}

#[cfg(test)]
mod tests {
    use deck_proto::{PermissionLevel, StepMode};

    use super::*;

    fn spec(prompt: &str) -> StepSpec {
        StepSpec {
            name: "s".into(),
            harness: "h".into(),
            model: None,
            effort: None,
            permission: Some(PermissionLevel::Auto),
            mode: StepMode::Headless,
            readonly: false,
            gate: Gate::Auto,
            prompt: prompt.into(),
            max_minutes: None,
        }
    }

    fn step(status: StepStatus, gate: Gate) -> Step {
        let mut s = spec("x");
        s.gate = gate;
        Step {
            spec: s,
            state: StepState {
                status,
                ..Default::default()
            },
        }
    }

    #[test]
    fn done_and_cancelled_only_come_from_the_window() {
        use TaskStatus::*;
        for client in [ClientKind::Cli, ClientKind::Manager, ClientKind::Hook] {
            for to in [Done, Cancelled] {
                let err = check_move(Review, to, client, false).unwrap_err();
                assert!(err.contains("only you"), "{err}");
            }
            assert!(check_move(Backlog, Ready, client, false).is_ok());
        }
        assert!(check_move(Review, Done, ClientKind::Window, false).is_ok());
        assert!(check_move(Ready, Running, ClientKind::Window, false).is_err());
        assert!(
            check_move(Running, Backlog, ClientKind::Window, true).is_err(),
            "not while a step runs"
        );
    }

    #[test]
    fn prompts_only_take_known_placeholders() {
        assert!(
            check_prompts(&[spec("Do {{task.title}}: {{ task.spec }} in {{workdir}}")]).is_ok()
        );
        let err = check_prompts(&[spec("{{task.titel}}")]).unwrap_err();
        assert!(
            err.contains("step 1") && err.contains("task.titel"),
            "{err}"
        );
        assert!(check_prompts(&[spec("open {{task.title")]).is_err());
        let err = check_prompts(&[spec("{{prev.result}}")]).unwrap_err();
        assert!(err.contains("no step comes before"), "{err}");
        assert!(check_prompts(&[spec("a"), spec("review {{prev.result}} {{changes}}")]).is_ok());
    }

    #[test]
    fn rendering_never_expands_inserted_text() {
        let v = PromptValues {
            title: "T {{workdir}}",
            spec: "spec",
            prev_result: "",
            changes: "diff",
            workdir: "/w",
        };
        let out = render("{{task.title}} | {{ changes }} | {{workdir}}", &v).unwrap();
        assert_eq!(out, "T {{workdir}} | diff | /w");
        assert!(uses_changes("x {{changes}}"));
        assert!(!uses_changes("x {{workdir}}"));
    }

    #[test]
    fn unchanged_steps_keep_their_state() {
        let mut done = step(StepStatus::Done, Gate::Auto);
        done.state.result = Some("ok".into());
        let old = vec![done.clone(), step(StepStatus::Failed, Gate::Auto)];
        let mut changed = old[1].spec.clone();
        changed.prompt = "new".into();
        let new = replace_steps(&old, vec![old[0].spec.clone(), changed]);
        assert_eq!(new[0].state, done.state);
        assert_eq!(new[1].state.status, StepStatus::Pending);
    }

    #[test]
    fn the_pipeline_stops_at_manual_gates_and_ends_in_review() {
        let steps = vec![
            step(StepStatus::Done, Gate::Auto),
            step(StepStatus::Pending, Gate::Auto),
            step(StepStatus::Pending, Gate::Manual),
        ];
        assert_eq!(after_step(&steps, 0, None), After::Run(1));
        let mut steps = steps;
        steps[1].state.status = StepStatus::Done;
        assert_eq!(after_step(&steps, 1, None), After::Wait(2));
        steps[2].state.status = StepStatus::Done;
        assert_eq!(after_step(&steps, 2, None), After::Done);
        steps[1].state.status = StepStatus::Failed;
        assert_eq!(
            after_step(&steps, 1, Some("boom".into())),
            After::Blocked("boom".into())
        );
        assert_eq!(next_step(&steps), Some(1));
    }

    #[test]
    fn step_ends_follow_exit_codes_stops_and_limits() {
        assert_eq!(step_end(1, Some(0), None, false).0, StepStatus::Done);
        let (s, why) = step_end(2, Some(1), None, true);
        assert_eq!(s, StepStatus::Failed);
        assert_eq!(why.as_deref(), Some("step 2 hit a usage limit"));
        let (s, why) = step_end(1, Some(0), Some(Stop::Reserve(5)), false);
        assert_eq!(s, StepStatus::Interrupted);
        assert_eq!(why.as_deref(), Some("stopped to keep your 5% reserve"));
        assert_eq!(
            step_end(1, Some(130), Some(Stop::Timeout(3)), false).0,
            StepStatus::Failed
        );
        assert!(hits_limit(
            "Error: Usage LIMIT reached",
            &["usage limit".into()]
        ));
        assert!(!hits_limit("fine", &["usage limit".into()]));
    }

    #[test]
    fn ready_warns_about_an_empty_goal_or_criteria() {
        let template = "## Goal\n## Context\n## Acceptance criteria\n- [ ]\n## Constraints\n";
        assert_eq!(spec_gaps(template), vec!["goal", "acceptance criteria"]);
        let full = "## Goal\nFix login.\n## Acceptance criteria\n- [ ] it logs in\n";
        assert!(spec_gaps(full).is_empty());
        assert_eq!(spec_gaps(""), vec!["goal", "acceptance criteria"]);
        assert!(spec_gaps("Just fix the login bug.").is_empty());
    }
}
