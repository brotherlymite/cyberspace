//! Tasks, steps and pipelines in deckd (SPEC 14, 15.2 to 15.5): the task
//! commands, step starts and ends, stops, and the queue commands.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use deck_proto::tasks::{MAX_NOTE, Step, StepState};
use deck_proto::text::clean_paste;
use deck_proto::{
    Actor, AgentOpen, ClientKind, Event, HistoryEntry, Lamp, MAX_PASTE, NoticeLevel, PaneId,
    PaneKind, RunOutcome, ScheduleRun, StepMode, StepStatus, TaskDraft, TaskId, TaskInfo,
    TaskPatch, TaskStatus, UsageReport, ids,
};
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::{Pid, getpgid};

use super::{Deckd, Launch, State, Stopping};
use crate::log::Log;
use crate::paths::{mkdir_private, now, write_private};
use crate::runstep::{MAX_LOG, PROMPT_MARKER};
use crate::tasks::{self as rules, After, PromptValues, RunBy, Stop, TaskRow};
use crate::{agents, changes, lamps, lanes, scheduler};

/// `{{changes}}` is put in the prompt as it is when smaller than this;
/// else it goes to `changes.diff` and its path goes in.
const INLINE_DIFF: usize = 64 * 1024;
/// The largest diff written to `changes.diff`.
const MAX_DIFF: usize = 8 << 20;
/// How long a new interactive agent may take to show its prompt before
/// the step's prompt is pasted.
const READY_WAIT: Duration = Duration::from_secs(3);
/// Screen lines read to see that a new agent is ready.
const READY_LINES: u16 = 40;
/// A step's process that does not stop gets a harder signal this often.
const STOP_STAGE: Duration = Duration::from_secs(10);
/// After Step done, the old agent gets this long to end before the next
/// step starts in its folder.
const END_WAIT: Duration = Duration::from_secs(5);
/// The reason of a schedule run that is the one-off retry after a limit.
pub(super) const RETRY_REASON: &str = "retry after the usage limit reset";

/// How a step start came about.
#[derive(Debug, Clone, Copy)]
pub(super) struct Start {
    pub who: Actor,
    pub by: RunBy,
    /// A client asked for it: a manual gate counts as your OK, and an
    /// error goes back to the client instead of blocking the task.
    pub asked: bool,
    /// The caller already marked the task busy (a pipeline going on).
    pub claimed: bool,
}

impl Start {
    pub fn asked(who: Actor) -> Self {
        Self {
            who,
            by: RunBy::You,
            asked: true,
            claimed: false,
        }
    }

    pub fn auto(by: RunBy) -> Self {
        Self {
            who: Actor::Deck,
            by,
            asked: false,
            claimed: false,
        }
    }
}

/// How a step ended, for [`Deckd::end_step`].
struct StepEnd {
    status: StepStatus,
    exit: Option<i32>,
    result: Option<String>,
    reason: Option<String>,
    /// The harness, when the step hit a usage limit.
    limited: Option<String>,
    /// An extra history line.
    note: Option<String>,
    who: Actor,
}

/// What a headless step's log held.
#[derive(Default)]
struct LogRead {
    result: Option<String>,
    session: Option<String>,
    limit: bool,
    note: Option<String>,
}

pub(super) fn no_task(id: &TaskId) -> String {
    format!("no task {id}")
}

fn limit_reason(pane: &PaneId) -> String {
    format!("pane {pane} hit a usage limit")
}

/// Send `sig` to a process, or to its whole group when it leads one (a
/// pane's process does), so its children get it too.
fn signal(pid: u32, sig: Signal, group: bool) {
    let Ok(raw) = i32::try_from(pid) else {
        return;
    };
    let pid = Pid::from_raw(raw);
    if group && getpgid(Some(pid)).is_ok_and(|g| g == pid) {
        let _ = killpg(pid, sig);
    } else {
        let _ = kill(pid, sig);
    }
}

/// The next stage of a stop. A headless step runs `deck run-step`, which
/// passes Ctrl-C and stop signals on to the harness and kills it 5 s
/// after a stop signal: Ctrl-C, then a stop signal, then kill all. An
/// interactive agent: a stop signal to its group, then kill.
fn next_stage(s: &mut Stopping, pid: u32) {
    let step = match (s.headless, s.stage) {
        (true, 0) => Some((Signal::SIGINT, false)),
        (true, 1) => Some((Signal::SIGTERM, false)),
        (true, 2) | (false, 1) => Some((Signal::SIGKILL, true)),
        (false, 0) => Some((Signal::SIGTERM, true)),
        _ => None,
    };
    if let Some((sig, group)) = step {
        signal(pid, sig, group);
        s.stage += 1;
        s.since = Instant::now();
    }
}

impl State {
    /// A task as clients see it, with its queue place.
    pub(super) fn view(&self, id: &TaskId) -> Option<TaskInfo> {
        let mut info = self.tasks.get(id)?.info.clone();
        info.queued = self
            .queue
            .iter()
            .position(|q| q == id)
            .and_then(|p| u32::try_from(p).ok());
        Some(info)
    }

    fn view_or(&self, id: &TaskId) -> Result<TaskInfo, String> {
        self.view(id).ok_or_else(|| no_task(id))
    }

    /// Save a changed task and tell the windows.
    pub(super) fn task_changed(&mut self, id: &TaskId, log: &Log) {
        let Some(row) = self.tasks.get_mut(id) else {
            return;
        };
        row.info.updated = now();
        if let Err(e) = self.store.put_task(row) {
            log.line(format!("cannot save {id}: {e}"));
        }
        if let Some(info) = self.view(id) {
            self.emit(Event::TaskUpdated(Box::new(info)));
        }
    }

    /// Append a line to a task's history (SPEC 14.7).
    pub(super) fn note(&mut self, id: &TaskId, who: Actor, text: impl Into<String>, log: &Log) {
        let entry = HistoryEntry {
            at: now(),
            who,
            text: text.into(),
        };
        if let Err(e) = self.store.add_history(id, &entry) {
            log.line(format!("cannot save the history of {id}: {e}"));
        }
    }

    pub(super) fn notice(&mut self, level: NoticeLevel, text: String) {
        self.emit(Event::Notice { level, text });
    }

    /// Set the queue order; save it and tell the windows, with every task
    /// whose place changed.
    pub(super) fn set_queue(&mut self, order: Vec<TaskId>, log: &Log) {
        if order == self.queue {
            return;
        }
        let old = std::mem::replace(&mut self.queue, order);
        if let Err(e) = self.store.set_queue(&self.queue) {
            log.line(format!("cannot save the queue: {e}"));
        }
        self.emit(Event::QueueChanged {
            order: self.queue.clone(),
        });
        let place = |q: &[TaskId], id: &TaskId| q.iter().position(|x| x == id);
        let moved: BTreeSet<TaskId> = old
            .iter()
            .chain(&self.queue)
            .filter(|id| place(&old, id) != place(&self.queue, id))
            .cloned()
            .collect();
        for id in moved {
            if let Some(info) = self.view(&id) {
                self.emit(Event::TaskUpdated(Box::new(info)));
            }
        }
    }

    /// Take a task out of the queue, when it is in it.
    pub(super) fn unqueue(&mut self, id: &TaskId, log: &Log) {
        if self.queue.contains(id) {
            let order = self.queue.iter().filter(|q| *q != id).cloned().collect();
            self.set_queue(order, log);
        }
    }

    pub(super) fn usage_list(&self) -> Vec<UsageReport> {
        self.usage.values().cloned().collect()
    }

    /// Tasks that run now: a step runs, or a start or an end is under way.
    pub(super) fn running(&self) -> Vec<&TaskInfo> {
        self.tasks
            .values()
            .filter(|r| {
                self.busy.contains(&r.info.id) || rules::running_step(&r.info.steps).is_some()
            })
            .map(|r| &r.info)
            .collect()
    }

    /// Why a task cannot start now: it runs, its repo lane is busy, or
    /// another agent works in its folder. None when it can.
    pub(super) fn lane_block(&self, id: &TaskId) -> Option<String> {
        let row = self.tasks.get(id)?;
        if self.busy.contains(id) || rules::running_step(&row.info.steps).is_some() {
            return Some(format!("{id} still runs"));
        }
        if let Some(why) = lanes::lane_conflict(&row.info, self.running()) {
            return Some(why);
        }
        let folder = &row.info.workspace.as_ref()?.folder;
        self.folder_owner(&agents::real_folder(folder))
    }

    /// The panes of headless steps that run.
    pub(super) fn headless_panes(&self) -> BTreeSet<PaneId> {
        self.tasks
            .values()
            .flat_map(|r| &r.info.steps)
            .filter(|s| s.spec.mode == StepMode::Headless && s.state.status == StepStatus::Running)
            .filter_map(|s| s.state.pane.clone())
            .collect()
    }

    /// After a restart: a step that ran when deckd stopped, and whose pane
    /// is gone now, becomes Interrupted. No blind retries (SPEC 11.5).
    pub(super) fn recover(&mut self, live: &BTreeSet<&str>, log: &Log) {
        let cut: Vec<(TaskId, usize)> =
            self.tasks
                .values()
                .filter_map(|r| {
                    let idx = rules::running_step(&r.info.steps)?;
                    let gone =
                        r.info.steps[idx].state.pane.as_ref().is_none_or(|p| {
                            !self.panes.contains_key(p) || !live.contains(p.as_str())
                        });
                    gone.then(|| (r.info.id.clone(), idx))
                })
                .collect();
        for (id, idx) in cut {
            let reason = format!(
                "step {} was cut off: its pane was gone when deckd started",
                idx + 1
            );
            self.interrupt(&id, idx, &reason, Actor::Deck, log);
        }
    }

    /// Mark a running step Interrupted and block its task.
    fn interrupt(&mut self, id: &TaskId, idx: usize, reason: &str, who: Actor, log: &Log) {
        let Some(row) = self.tasks.get_mut(id) else {
            return;
        };
        if let Some(step) = row.info.steps.get_mut(idx) {
            step.state.status = StepStatus::Interrupted;
            step.state.ended = Some(now());
        }
        row.info.status = TaskStatus::Blocked;
        row.info.blocked = Some(reason.to_owned());
        self.note(id, who, reason, log);
        self.run_over(id, RunOutcome::Stopped, Some(reason.to_owned()), None, log);
        self.task_changed(id, log);
    }

    /// The run of a task is over: it left Running. A schedule's run gets
    /// its outcome, and one that hit a limit may get its one-off retry.
    pub(super) fn run_over(
        &mut self,
        id: &TaskId,
        outcome: RunOutcome,
        reason: Option<String>,
        limited: Option<&str>,
        log: &Log,
    ) {
        if let Some(row) = self.tasks.get_mut(id) {
            row.run_by = None;
        }
        self.end_schedule_run(id, outcome, reason, limited, log);
    }

    /// Record the outcome of the schedule run that started this task, when
    /// one did.
    pub(super) fn end_schedule_run(
        &mut self,
        id: &TaskId,
        outcome: RunOutcome,
        reason: Option<String>,
        limited: Option<&str>,
        log: &Log,
    ) {
        let Some(sid) = self
            .schedules
            .values()
            .find(|s| s.active_run.is_some() && s.info.task == *id)
            .map(|s| s.info.id.clone())
        else {
            return;
        };
        let at = now();
        let usage = self.usage_list();
        let Some(s) = self.schedules.get_mut(&sid) else {
            return;
        };
        let Some(run_row) = s.active_run.take() else {
            return;
        };
        let started = s
            .info
            .last
            .clone()
            .filter(|r| r.outcome == RunOutcome::Started);
        let was_retry = started
            .as_ref()
            .is_some_and(|r| r.reason.as_deref() == Some(RETRY_REASON));
        let run = ScheduleRun {
            planned_at: started.as_ref().map_or(at, |r| r.planned_at),
            started_at: started.as_ref().and_then(|r| r.started_at),
            outcome,
            reason: reason.clone(),
        };
        if let Some(h) = limited.filter(|_| s.info.retry_after_reset && !was_retry) {
            s.retry_at = scheduler::retry_time(&s.info.kind, Some(h), &usage, at);
        }
        s.info.last = Some(run.clone());
        let row = s.clone();
        if let Err(e) = self.store.update_run(run_row, &run) {
            log.line(format!("cannot save a run of {sid}: {e}"));
        }
        if let Err(e) = self.store.put_schedule(&row) {
            log.line(format!("cannot save {sid}: {e}"));
        }
        self.emit(Event::ScheduleUpdated(Box::new(row.info)));
        if matches!(outcome, RunOutcome::Stopped | RunOutcome::Failed) {
            let why = reason.unwrap_or_default();
            let verb = if outcome == RunOutcome::Stopped {
                "stopped"
            } else {
                "failed"
            };
            self.notice(
                NoticeLevel::Warning,
                format!("the {sid} run of {id} {verb}: {why}"),
            );
        }
    }
}

impl Deckd {
    pub(super) fn wake_queue(&self) {
        let _ = self.queue_wake.send(());
    }

    pub(super) fn wake_scheduler(&self) {
        let _ = self.sched_wake.send(());
    }

    /// `<root>/tasks/<id>` (`~/.cyberspace/tasks/<id>` without a root):
    /// logs, prompts and `changes.diff`.
    fn task_dir(&self, id: &TaskId) -> PathBuf {
        self.paths.layout.tasks().join(id.as_str())
    }

    /// `<root>/baselines/<id>`: the workdir as the first step found it.
    fn baseline_dir(&self, id: &TaskId) -> PathBuf {
        self.paths.layout.baselines().join(id.as_str())
    }

    // ---- task commands ----

    pub(super) fn task_list(&self) -> Vec<TaskInfo> {
        let st = self.lock();
        st.tasks.keys().filter_map(|id| st.view(id)).collect()
    }

    pub(super) fn task_get(&self, id: &TaskId) -> Result<TaskInfo, String> {
        let st = self.lock();
        if let Some(info) = st.view(id) {
            return Ok(info);
        }
        if st.store.is_archived(id).unwrap_or(false) {
            Err(format!("{id} is in the archive"))
        } else {
            Err(no_task(id))
        }
    }

    pub(super) fn task_history(&self, id: &TaskId) -> Result<Vec<HistoryEntry>, String> {
        let st = self.lock();
        if !st.tasks.contains_key(id) && !st.store.is_archived(id).unwrap_or(false) {
            return Err(no_task(id));
        }
        st.store.history(id).map_err(|e| e.to_string())
    }

    pub(super) fn task_create(&self, draft: TaskDraft, who: Actor) -> Result<TaskInfo, String> {
        draft.validate().map_err(|e| e.to_string())?;
        rules::check_prompts(&draft.steps)?;
        let mut st = self.lock();
        let id = st.store.next_task().map_err(|e| e.to_string())?;
        let at = now();
        let ready = draft.status == TaskStatus::Ready;
        let gaps = if ready {
            rules::spec_gaps(&draft.spec)
        } else {
            Vec::new()
        };
        let info = TaskInfo {
            id: id.clone(),
            title: draft.title,
            spec: draft.spec,
            status: draft.status,
            priority: draft.priority,
            labels: draft.labels,
            repo: draft.repo,
            workspace: draft.workspace,
            scope: draft.scope,
            steps: draft
                .steps
                .into_iter()
                .map(|spec| Step {
                    spec,
                    state: StepState::default(),
                })
                .collect(),
            blocked: None,
            created_by: who,
            created: at,
            updated: at,
            started: None,
            done: None,
            queued: None,
        };
        st.tasks.insert(id.clone(), TaskRow { info, run_by: None });
        st.note(&id, who, "made the task", &self.log);
        st.task_changed(&id, &self.log);
        warn_gaps(&mut st, &id, &gaps);
        st.view_or(&id)
    }

    pub(super) fn task_update(
        &self,
        id: &TaskId,
        patch: TaskPatch,
        who: Actor,
    ) -> Result<TaskInfo, String> {
        patch.validate().map_err(|e| e.to_string())?;
        if let Some(steps) = &patch.steps {
            rules::check_prompts(steps)?;
        }
        let mut st = self.lock();
        let busy = st.busy.contains(id);
        let row = st.tasks.get_mut(id).ok_or_else(|| no_task(id))?;
        let t = &mut row.info;
        let running = busy || rules::running_step(&t.steps).is_some();
        if running && patch.steps.is_some() {
            return Err("a step runs: the steps cannot change until it ends".into());
        }
        if running && patch.workspace.is_some() {
            return Err("a step runs: the workspace cannot change until it ends".into());
        }
        let mut changed: Vec<&str> = Vec::new();
        fn set<T: PartialEq>(
            field: &mut T,
            value: Option<T>,
            name: &'static str,
            out: &mut Vec<&'static str>,
        ) {
            if let Some(v) = value {
                if *field != v {
                    *field = v;
                    out.push(name);
                }
            }
        }
        set(&mut t.title, patch.title, "title", &mut changed);
        set(&mut t.spec, patch.spec, "spec", &mut changed);
        set(&mut t.priority, patch.priority, "priority", &mut changed);
        set(&mut t.labels, patch.labels, "labels", &mut changed);
        set(&mut t.repo, patch.repo, "repo", &mut changed);
        set(&mut t.workspace, patch.workspace, "workspace", &mut changed);
        set(&mut t.scope, patch.scope, "scope", &mut changed);
        if let Some(steps) = patch.steps {
            let new = rules::replace_steps(&t.steps, steps);
            if new != t.steps {
                t.steps = new;
                changed.push("steps");
            }
        }
        if changed.is_empty() {
            return st.view_or(id);
        }
        let no_workspace = t.workspace.is_none();
        st.note(
            id,
            who,
            format!("changed the {}", changed.join(", ")),
            &self.log,
        );
        if no_workspace {
            st.unqueue(id, &self.log);
        }
        st.task_changed(id, &self.log);
        let info = st.view_or(id);
        drop(st);
        self.wake_queue();
        info
    }

    pub(super) fn task_move(
        &self,
        id: &TaskId,
        to: TaskStatus,
        client: ClientKind,
    ) -> Result<TaskInfo, String> {
        let who = rules::actor(client);
        let mut st = self.lock();
        let busy = st.busy.contains(id);
        let row = st.tasks.get_mut(id).ok_or_else(|| no_task(id))?;
        let from = row.info.status;
        let running = busy || rules::running_step(&row.info.steps).is_some();
        rules::check_move(from, to, client, running)?;
        if from == to {
            return st.view_or(id);
        }
        let gaps = if to == TaskStatus::Ready {
            rules::spec_gaps(&row.info.spec)
        } else {
            Vec::new()
        };
        row.info.status = to;
        if to != TaskStatus::Blocked {
            row.info.blocked = None;
        }
        row.info.done = (to == TaskStatus::Done).then(now);
        st.note(
            id,
            who,
            format!(
                "moved from {} to {}",
                rules::status_name(from),
                rules::status_name(to)
            ),
            &self.log,
        );
        if to != TaskStatus::Ready {
            st.unqueue(id, &self.log);
        }
        st.task_changed(id, &self.log);
        warn_gaps(&mut st, id, &gaps);
        let info = st.view_or(id);
        drop(st);
        self.wake_queue();
        info
    }

    pub(super) fn task_note(
        &self,
        id: &TaskId,
        text: &str,
        who: Actor,
    ) -> Result<TaskInfo, String> {
        let text = clean_paste(text, MAX_NOTE);
        let text = text.trim();
        if text.is_empty() {
            return Err("the note is empty".into());
        }
        let mut st = self.lock();
        if !st.tasks.contains_key(id) {
            return Err(no_task(id));
        }
        st.note(id, who, format!("note: {text}"), &self.log);
        st.task_changed(id, &self.log);
        st.view_or(id)
    }

    pub(super) fn task_archive(&self, id: &TaskId, who: Actor) -> Result<(), String> {
        let mut st = self.lock();
        let row = st.tasks.get(id).ok_or_else(|| no_task(id))?;
        if st.busy.contains(id) || rules::running_step(&row.info.steps).is_some() {
            return Err("a step runs: stop it first".into());
        }
        let schedules: Vec<String> = st
            .schedules
            .values()
            .filter(|s| s.info.task == *id)
            .map(|s| s.info.id.to_string())
            .collect();
        if !schedules.is_empty() {
            return Err(format!(
                "{id} has schedules ({}); delete them first",
                schedules.join(", ")
            ));
        }
        st.note(id, who, "moved to the archive", &self.log);
        st.unqueue(id, &self.log);
        st.store.archive_task(id).map_err(|e| e.to_string())?;
        st.tasks.remove(id);
        st.emit(Event::TaskRemoved { task: id.clone() });
        // A link always names a live task.
        let linked: Vec<PaneId> = st
            .panes
            .iter()
            .filter(|(_, l)| l.row.info.task.as_ref() == Some(id))
            .map(|(p, _)| p.clone())
            .collect();
        for pane in &linked {
            st.change(pane, &self.log, |row| row.info.task.take().is_some());
        }
        drop(st);
        self.log.line(format!("archive {id}"));
        Ok(())
    }

    pub(super) fn task_stop(&self, id: &TaskId, who: Actor) -> Result<TaskInfo, String> {
        self.stop_task(id, who, Stop::You, None)
    }

    /// Stop the running step: its process gets Ctrl-C (or a stop signal),
    /// then harder signals while it does not end; the pane stays so you
    /// can read it. The step becomes Interrupted and the task Blocked.
    pub(super) fn stop_task(
        &self,
        id: &TaskId,
        who: Actor,
        why: Stop,
        run_reason: Option<String>,
    ) -> Result<TaskInfo, String> {
        let mut st = self.lock();
        if st.busy.contains(id) {
            return Err(format!("{id} is starting or ending a step; try again"));
        }
        let row = st.tasks.get(id).ok_or_else(|| no_task(id))?;
        let idx =
            rules::running_step(&row.info.steps).ok_or_else(|| format!("no step of {id} runs"))?;
        let step = &row.info.steps[idx];
        let pane = step.state.pane.clone();
        let headless = step.spec.mode == StepMode::Headless;
        let (status, reason) = rules::step_end(idx + 1, None, Some(why), false);
        let reason = reason.unwrap_or_else(|| "stopped".into());
        if let Some(row) = st.tasks.get_mut(id) {
            if let Some(step) = row.info.steps.get_mut(idx) {
                step.state.status = status;
                step.state.ended = Some(now());
            }
            row.info.status = TaskStatus::Blocked;
            row.info.blocked = Some(reason.clone());
        }
        st.note(id, who, reason.clone(), &self.log);
        st.run_over(
            id,
            RunOutcome::Stopped,
            Some(run_reason.unwrap_or_else(|| reason.clone())),
            None,
            &self.log,
        );
        st.task_changed(id, &self.log);
        if let Some(p) = pane {
            begin_stop(&mut st, p, why, headless, id, idx);
        }
        let info = st.view_or(id);
        drop(st);
        self.wake_queue();
        info
    }

    /// You finished the running interactive step.
    pub(super) fn step_done(self: &Arc<Self>, id: &TaskId, who: Actor) -> Result<TaskInfo, String> {
        let (info, next, old_pane) = {
            let mut st = self.lock();
            if st.busy.contains(id) {
                return Err(format!("{id} is starting or ending a step; try again"));
            }
            let row = st.tasks.get(id).ok_or_else(|| no_task(id))?;
            let idx = rules::running_step(&row.info.steps)
                .ok_or_else(|| format!("no step of {id} runs"))?;
            let step = &row.info.steps[idx];
            if step.spec.mode == StepMode::Headless {
                return Err(format!(
                    "step {} runs headless: it ends by itself, or stop it",
                    idx + 1
                ));
            }
            let pane = step.state.pane.clone();
            let end = StepEnd {
                status: StepStatus::Done,
                exit: None,
                result: None,
                reason: None,
                limited: None,
                note: None,
                who,
            };
            let next = self.end_step(&mut st, id, idx, pane.as_ref(), end);
            if next {
                // The next step needs the folder: the old agent ends first.
                st.busy.insert(id.clone());
                if let Some(p) = &pane {
                    begin_stop(&mut st, p.clone(), Stop::You, false, id, idx);
                }
            }
            (st.view_or(id)?, next, pane)
        };
        self.wake_queue();
        if next {
            self.continue_pipeline(id.clone(), old_pane);
        }
        Ok(info)
    }

    /// Let a step that waits at a manual gate run.
    pub(super) fn step_approve(
        self: &Arc<Self>,
        id: &TaskId,
        who: Actor,
    ) -> Result<TaskInfo, String> {
        {
            let mut st = self.lock();
            let row = st.tasks.get(id).ok_or_else(|| no_task(id))?;
            let waiting = row
                .info
                .steps
                .iter()
                .position(|s| s.state.status == StepStatus::Waiting)
                .ok_or_else(|| format!("no step of {id} waits for your OK"))?;
            st.note(id, who, format!("approved step {}", waiting + 1), &self.log);
        }
        self.start_task(id, Start::asked(who))
    }

    // ---- steps ----

    /// Run the next step of a task (SPEC 14.5, 15.2).
    pub(super) fn start_task(
        self: &Arc<Self>,
        id: &TaskId,
        how: Start,
    ) -> Result<TaskInfo, String> {
        let (task, idx, fresh) = {
            let mut st = self.lock();
            if let Some(e) = start_conflict(&st, id, how) {
                return Err(self.refuse(&mut st, id, how, e));
            }
            match self.claim_start(&mut st, id, how) {
                Ok(Some(claimed)) => claimed,
                Ok(None) => return st.view_or(id),
                Err(e) => return Err(self.fail_start(&mut st, id, how, e)),
            }
        };
        let launched = self.launch_step(&task, idx, fresh);
        let mut st = self.lock();
        st.busy.remove(id);
        let (pane, paste) = match launched {
            Ok(l) => l,
            Err(e) => {
                let e = format!("step {} could not start: {e}", idx + 1);
                return Err(self.fail_start(&mut st, id, how, e));
            }
        };
        let at = now();
        let n = idx + 1;
        let Some(row) = st.tasks.get_mut(id) else {
            return Err(no_task(id));
        };
        let name = row.info.steps[idx].spec.name.clone();
        row.info.steps[idx].state = rules::running_state(pane.clone(), at);
        row.info.status = TaskStatus::Running;
        row.info.blocked = None;
        row.info.done = None;
        row.info.started.get_or_insert(at);
        if row.run_by.is_none() || !how.claimed {
            row.run_by = Some(how.by);
        }
        st.note(
            id,
            how.who,
            format!("step {n} ({name}) started in pane {pane}"),
            &self.log,
        );
        if paste.as_ref().is_some_and(|p| p.len() > MAX_PASTE) {
            st.note(
                id,
                Actor::Deck,
                format!("the prompt of step {n} was cut to {MAX_PASTE} bytes for the paste"),
                &self.log,
            );
        }
        st.unqueue(id, &self.log);
        st.task_changed(id, &self.log);
        let info = st.view_or(id);
        drop(st);
        if let Some(prompt) = paste {
            self.paste_when_ready(pane, prompt);
        }
        info
    }

    /// Check that the task can run its next step and mark it busy. `None`
    /// when the step waits at a manual gate instead. The bool asks for a
    /// fresh baseline.
    fn claim_start(
        &self,
        st: &mut State,
        id: &TaskId,
        how: Start,
    ) -> Result<Option<(TaskInfo, usize, bool)>, String> {
        let row = st.tasks.get_mut(id).ok_or_else(|| no_task(id))?;
        let t = &mut row.info;
        if t.steps.is_empty() {
            return Err(format!(
                "{id} has no steps: add one, with its harness and prompt"
            ));
        }
        if t.workspace.is_none() {
            return Err(format!("{id} has no workspace folder"));
        }
        // A scheduled run runs every step again, from a fresh baseline.
        let fresh = how.by == RunBy::Schedule && !how.claimed;
        if fresh {
            for s in &mut t.steps {
                s.state = StepState::default();
            }
        }
        let idx =
            rules::next_step(&t.steps).ok_or_else(|| format!("every step of {id} is done"))?;
        if !how.asked && t.steps[idx].spec.gate == deck_proto::Gate::Manual {
            let n = idx + 1;
            let reason = format!("Step {n} waits for your OK");
            t.steps[idx].state.status = StepStatus::Waiting;
            t.status = TaskStatus::Blocked;
            t.blocked = Some(reason.clone());
            if how.claimed {
                st.busy.remove(id);
            }
            st.note(id, Actor::Deck, reason.clone(), &self.log);
            st.unqueue(id, &self.log);
            st.run_over(id, RunOutcome::Finished, Some(reason), None, &self.log);
            st.task_changed(id, &self.log);
            return Ok(None);
        }
        let task = t.clone();
        st.busy.insert(id.clone());
        Ok(Some((task, idx, fresh)))
    }

    /// A start that cannot happen now. Nothing about the task changes; a
    /// schedule's run that asked for it ends as Failed.
    fn refuse(&self, st: &mut State, id: &TaskId, how: Start, e: String) -> String {
        if how.by == RunBy::Schedule && !how.claimed {
            st.end_schedule_run(id, RunOutcome::Failed, Some(e.clone()), None, &self.log);
        }
        e
    }

    /// A start that failed: note it, and when nobody asked for it (the
    /// queue, a schedule, a pipeline), block the task with the reason so it
    /// is not tried again blindly.
    fn fail_start(&self, st: &mut State, id: &TaskId, how: Start, e: String) -> String {
        if how.claimed {
            st.busy.remove(id);
        }
        if !st.tasks.contains_key(id) {
            return e;
        }
        st.note(id, how.who, e.clone(), &self.log);
        if !how.asked {
            if let Some(row) = st.tasks.get_mut(id) {
                row.info.status = TaskStatus::Blocked;
                row.info.blocked = Some(e.clone());
            }
            st.unqueue(id, &self.log);
            st.run_over(id, RunOutcome::Failed, Some(e.clone()), None, &self.log);
            st.notice(NoticeLevel::Warning, format!("{id}: {e}"));
        }
        st.task_changed(id, &self.log);
        e
    }

    /// Open the step's pane: take the baseline at the first step, fill in
    /// the prompt, then an interactive agent or a headless run. Returns the
    /// pane and, for an interactive step, the prompt to paste.
    fn launch_step(
        &self,
        task: &TaskInfo,
        idx: usize,
        fresh: bool,
    ) -> Result<(PaneId, Option<String>), String> {
        let n = idx + 1;
        let step = &task.steps[idx];
        let ws = task.workspace.as_ref().ok_or("no workspace folder")?;
        let folder = fs::canonicalize(&ws.folder)
            .map_err(|e| format!("the workspace folder {} cannot be opened: {e}", ws.folder))?;
        if !folder.is_dir() {
            return Err(format!("the workspace {} is not a folder", ws.folder));
        }
        let cwd = folder
            .to_str()
            .ok_or("the workspace folder is not a UTF-8 path")?
            .to_owned();
        let baseline = self.baseline_dir(&task.id);
        if fresh || task.started.is_none() || !baseline.is_dir() {
            mkdir_private(&self.paths.layout.baselines())
                .map_err(|e| format!("cannot make the baselines folder: {e}"))?;
            changes::take_baseline(&folder, &baseline)
                .map_err(|e| format!("cannot take the baseline: {e}"))?;
        }
        let changes = if rules::uses_changes(&step.spec.prompt) {
            self.changes_text(&task.id, &folder, &baseline)?
        } else {
            String::new()
        };
        let prev = idx
            .checked_sub(1)
            .and_then(|i| task.steps.get(i))
            .and_then(|s| s.state.result.as_deref())
            .unwrap_or("");
        let prompt = rules::render(
            &step.spec.prompt,
            &PromptValues {
                title: &task.title,
                spec: &task.spec,
                prev_result: prev,
                changes: &changes,
                workdir: &cwd,
            },
        )?;
        let title = rules::pane_title(&task.id, &step.spec);
        match step.spec.mode {
            StepMode::Interactive => {
                let open = AgentOpen {
                    harness: step.spec.harness.clone(),
                    title,
                    cwd,
                    model: step.spec.model.clone(),
                    effort: step.spec.effort.clone(),
                    permission: step.spec.permission,
                    workspace: None,
                };
                let info = self.open_agent(open, Some(task.id.clone()))?;
                Ok((info.id, Some(prompt)))
            }
            StepMode::Headless => {
                if prompt.len() > deck_harness::MAX_PROMPT {
                    return Err(format!(
                        "the prompt is {} bytes, more than a harness takes ({})",
                        prompt.len(),
                        deck_harness::MAX_PROMPT
                    ));
                }
                if prompt.contains('\0') {
                    return Err("the prompt holds a NUL byte".into());
                }
                let plan = self.harnesses.headless_plan(n, &step.spec, PROMPT_MARKER)?;
                let dir = self.task_dir(&task.id);
                mkdir_private(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
                let log = dir.join(format!("step-{n}.log"));
                let prompt_file = dir.join(format!("step-{n}.prompt"));
                write_private(&prompt_file, prompt.as_bytes())
                    .map_err(|e| format!("cannot write {}: {e}", prompt_file.display()))?;
                let utf8 = |p: &Path| {
                    p.to_str()
                        .map(str::to_owned)
                        .ok_or_else(|| format!("{} is not a UTF-8 path", p.display()))
                };
                let mut argv = vec![
                    self.deck_str()?.to_owned(),
                    "run-step".to_owned(),
                    "--log".to_owned(),
                    utf8(&log)?,
                    "--prompt-file".to_owned(),
                    utf8(&prompt_file)?,
                    "--".to_owned(),
                ];
                argv.extend(plan.argv);
                let info = self.launch(Launch {
                    kind: PaneKind::Agent,
                    title,
                    cwd,
                    argv,
                    env: plan.env,
                    harness: Some(step.spec.harness.clone()),
                    model: step.spec.model.clone(),
                    workspace: None,
                    lamp: Lamp::Working,
                    task: Some(task.id.clone()),
                })?;
                Ok((info.id, None))
            }
        }
    }

    /// The text for `{{changes}}`: the diff itself when it is small, else
    /// the path of `changes.diff` (SPEC 15.5).
    fn changes_text(&self, id: &TaskId, folder: &Path, baseline: &Path) -> Result<String, String> {
        let c = changes::diff(folder, baseline, MAX_DIFF)?;
        if c.text.len() < INLINE_DIFF && !c.truncated {
            return Ok(c.text);
        }
        let dir = self.task_dir(id);
        mkdir_private(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        let path = dir.join("changes.diff");
        write_private(&path, c.text.as_bytes())
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(path.to_string_lossy().into_owned())
    }

    /// Paste an interactive step's prompt without Enter once the agent is
    /// ready: its lamp moved, or its screen holds still, or 3 s passed.
    fn paste_when_ready(self: &Arc<Self>, pane: PaneId, prompt: String) {
        let me = self.clone();
        thread::spawn(move || {
            let text = clean_paste(&prompt, MAX_PASTE);
            let end = Instant::now() + READY_WAIT;
            let first = lamps::first_lamp(PaneKind::Agent);
            let mut last: Option<String> = None;
            let mut target = None;
            while Instant::now() < end {
                thread::sleep(Duration::from_millis(150));
                let lamp = me
                    .lock()
                    .panes
                    .get(&pane)
                    .map(|l| (l.row.ended, l.row.info.lamp, l.tmux_pane));
                let tp = match lamp {
                    None | Some((true, _, _)) => return,
                    Some((false, lamp, tp)) if lamp != first => {
                        target = tp;
                        break;
                    }
                    Some((_, _, tp)) => tp,
                };
                target = tp;
                let Some(tp) = tp else { continue };
                let Ok(screen) = me.tmux.capture(tp, READY_LINES, false) else {
                    continue;
                };
                if !screen.trim().is_empty() && last.as_deref() == Some(screen.as_str()) {
                    break;
                }
                last = Some(screen);
            }
            let Some(tp) = target else {
                me.log
                    .line(format!("paste into {pane}: its terminal is not ready"));
                return;
            };
            if let Err(e) = me.tmux.paste(tp, &text, false) {
                me.log.line(format!("paste into {pane}: {e}"));
            }
        });
    }

    /// Start the next step of a pipeline in its own thread. The task is
    /// already marked busy. After Step done, the old agent must end first,
    /// since one folder takes one agent.
    fn continue_pipeline(self: &Arc<Self>, id: TaskId, wait_for: Option<PaneId>) {
        let me = self.clone();
        thread::spawn(move || {
            if let Some(p) = wait_for {
                let end = Instant::now() + END_WAIT;
                while Instant::now() < end {
                    let ended = me.lock().panes.get(&p).is_none_or(|l| l.row.ended);
                    if ended {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
            let by = me
                .lock()
                .tasks
                .get(&id)
                .and_then(|r| r.run_by)
                .unwrap_or(RunBy::You);
            let how = Start {
                claimed: true,
                ..Start::auto(by)
            };
            if let Err(e) = me.start_task(&id, how) {
                me.log.line(format!("{id}: {e}"));
            }
            me.wake_queue();
        });
    }

    /// Record how a step ended and decide what follows (SPEC 15.4). True
    /// when the next step should run now. Nothing happens when the step no
    /// longer runs in `pane`.
    fn end_step(
        &self,
        st: &mut State,
        id: &TaskId,
        idx: usize,
        pane: Option<&PaneId>,
        end: StepEnd,
    ) -> bool {
        let n = idx + 1;
        let Some(row) = st.tasks.get_mut(id) else {
            return false;
        };
        let Some(step) = row.info.steps.get_mut(idx) else {
            return false;
        };
        if step.state.status != StepStatus::Running
            || (pane.is_some() && step.state.pane.as_ref() != pane)
        {
            return false;
        }
        step.state.status = end.status;
        step.state.exit = end.exit;
        step.state.result = end.result;
        step.state.ended = Some(now());
        let name = step.spec.name.clone();
        let after = rules::after_step(&row.info.steps, idx, end.reason.clone());
        let mut lines = vec![match (end.status, end.exit) {
            (StepStatus::Done, Some(code)) => {
                format!("step {n} ({name}) is done, exit code {code}")
            }
            (StepStatus::Done, None) => format!("step {n} ({name}) is done"),
            _ => end
                .reason
                .clone()
                .unwrap_or_else(|| format!("step {n} ({name}) did not finish")),
        }];
        lines.extend(end.note);
        let mut run_next = false;
        let mut over = None;
        let mut notice = None;
        match after {
            After::Done => {
                row.info.status = TaskStatus::Done;
                row.info.blocked = None;
                lines.push("every step is done: the task is done".into());
                over = Some((RunOutcome::Finished, None));
                notice = Some((
                    NoticeLevel::Info,
                    format!("{id} {} is done", row.info.title),
                ));
            }
            After::Blocked(reason) => {
                row.info.status = TaskStatus::Blocked;
                row.info.blocked = Some(reason.clone());
                notice = Some((NoticeLevel::Warning, format!("{id} is blocked: {reason}")));
                over = Some((RunOutcome::Failed, Some(reason)));
            }
            After::Wait(k) => {
                let reason = format!("Step {} waits for your OK", k + 1);
                row.info.steps[k].state.status = StepStatus::Waiting;
                row.info.status = TaskStatus::Blocked;
                row.info.blocked = Some(reason.clone());
                lines.push(reason.clone());
                over = Some((RunOutcome::Finished, Some(reason)));
            }
            After::Run(_) => run_next = true,
        }
        for line in lines {
            st.note(id, end.who, line, &self.log);
        }
        if let Some((outcome, reason)) = over {
            st.run_over(id, outcome, reason, end.limited.as_deref(), &self.log);
        }
        st.task_changed(id, &self.log);
        if let Some((level, text)) = notice {
            st.notice(level, text);
        }
        run_next
    }

    /// One pass over the running steps (every second, after the lamps):
    /// ended panes finish their step, a limit lamp blocks an interactive
    /// step's task, and a headless step past `max_minutes` is stopped.
    pub(super) fn check_steps(self: &Arc<Self>) {
        let at = now();
        let mut ended = Vec::new();
        {
            let mut st = self.lock();
            let ids: Vec<TaskId> = st
                .tasks
                .values()
                .filter(|r| rules::running_step(&r.info.steps).is_some())
                .map(|r| r.info.id.clone())
                .filter(|id| !st.busy.contains(id))
                .collect();
            for id in ids {
                let Some(row) = st.tasks.get(&id) else {
                    continue;
                };
                let Some(idx) = rules::running_step(&row.info.steps) else {
                    continue;
                };
                let step = &row.info.steps[idx];
                let mode = step.spec.mode;
                let max = step.spec.max_minutes;
                let started = step.state.started;
                let status = row.info.status;
                let blocked = row.info.blocked.clone();
                let Some(pane) = step.state.pane.clone() else {
                    st.interrupt(
                        &id,
                        idx,
                        &format!("step {} lost its pane", idx + 1),
                        Actor::Deck,
                        &self.log,
                    );
                    continue;
                };
                let Some((gone, exit, lamp)) = st
                    .panes
                    .get(&pane)
                    .map(|l| (l.row.ended, l.row.info.exit, l.row.info.lamp))
                else {
                    let reason =
                        format!("step {} was stopped: its pane {pane} was closed", idx + 1);
                    st.interrupt(&id, idx, &reason, Actor::Deck, &self.log);
                    continue;
                };
                if gone {
                    st.busy.insert(id.clone());
                    let stop = st.stops.remove(&pane).map(|s| s.why);
                    ended.push((id, idx, pane, exit, stop));
                    continue;
                }
                match mode {
                    StepMode::Interactive => {
                        let reason = limit_reason(&pane);
                        if lamp == Lamp::Limit && status == TaskStatus::Running {
                            if let Some(row) = st.tasks.get_mut(&id) {
                                row.info.status = TaskStatus::Blocked;
                                row.info.blocked = Some(reason.clone());
                            }
                            st.note(&id, Actor::Deck, reason.clone(), &self.log);
                            st.task_changed(&id, &self.log);
                            st.notice(NoticeLevel::Warning, format!("{id} is blocked: {reason}"));
                        } else if lamp == Lamp::Working
                            && status == TaskStatus::Blocked
                            && blocked.as_deref() == Some(reason.as_str())
                        {
                            if let Some(row) = st.tasks.get_mut(&id) {
                                row.info.status = TaskStatus::Running;
                                row.info.blocked = None;
                            }
                            st.note(
                                &id,
                                Actor::Deck,
                                format!("pane {pane} works again"),
                                &self.log,
                            );
                            st.task_changed(&id, &self.log);
                        }
                    }
                    StepMode::Headless => {
                        let (Some(m), Some(s)) = (max, started) else {
                            continue;
                        };
                        if at - s >= i64::from(m) * 60 && !st.stops.contains_key(&pane) {
                            st.note(
                                &id,
                                Actor::Deck,
                                format!(
                                    "step {} ran longer than {m} minutes: stopping it",
                                    idx + 1
                                ),
                                &self.log,
                            );
                            begin_stop(&mut st, pane, Stop::Timeout(m), true, &id, idx);
                        }
                    }
                }
            }
        }
        for (id, idx, pane, exit, stop) in ended {
            let me = self.clone();
            thread::spawn(move || me.finish_step(id, idx, pane, exit, stop));
        }
    }

    /// A step's pane ended: read a headless run's log, record the step,
    /// and go on with the pipeline.
    fn finish_step(
        self: &Arc<Self>,
        id: TaskId,
        idx: usize,
        pane: PaneId,
        exit: Option<i32>,
        stop: Option<Stop>,
    ) {
        let task = self.lock().tasks.get(&id).map(|r| r.info.clone());
        let Some(step) = task.as_ref().and_then(|t| t.steps.get(idx)) else {
            self.lock().busy.remove(&id);
            return;
        };
        let n = idx + 1;
        let harness = step.spec.harness.clone();
        let read = match step.spec.mode {
            StepMode::Headless => self.read_log(&id, n, &harness, exit),
            StepMode::Interactive => LogRead {
                limit: exit != Some(0)
                    && task
                        .as_ref()
                        .and_then(|t| t.blocked.as_deref())
                        .is_some_and(|b| b == limit_reason(&pane)),
                ..LogRead::default()
            },
        };
        let (status, reason) = rules::step_end(n, exit, stop, read.limit);
        let next = {
            let mut st = self.lock();
            st.busy.remove(&id);
            if let Some(s) = read.session.filter(|s| ids::check_session(s).is_ok()) {
                st.change(&pane, &self.log, |row| {
                    row.info.session.is_none() && {
                        row.info.session = Some(s);
                        true
                    }
                });
            }
            let end = StepEnd {
                status,
                exit,
                result: read.result,
                reason,
                limited: read.limit.then_some(harness),
                note: read.note,
                who: Actor::Deck,
            };
            let next = self.end_step(&mut st, &id, idx, Some(&pane), end);
            if next {
                st.busy.insert(id.clone());
            }
            next
        };
        self.wake_queue();
        if next {
            self.continue_pipeline(id, None);
        }
    }

    /// Read a headless step's log with the manifest's `[result]` rules.
    fn read_log(&self, id: &TaskId, n: usize, harness: &str, exit: Option<i32>) -> LogRead {
        let mut out = LogRead::default();
        let path = self.task_dir(id).join(format!("step-{n}.log"));
        let mut bytes = Vec::new();
        if let Err(e) = File::open(&path).and_then(|f| f.take(MAX_LOG).read_to_end(&mut bytes)) {
            out.note = Some(format!("cannot read the log of step {n}: {e}"));
            return out;
        }
        let text = String::from_utf8_lossy(&bytes);
        let loaded = self.harnesses.current();
        let manifest = match agents::manifest(&loaded, harness) {
            Ok(m) => m,
            Err(e) => {
                out.note = Some(e);
                return out;
            }
        };
        out.limit = exit != Some(0) && rules::hits_limit(&text, manifest.limit_patterns());
        match manifest.parse_result(&text) {
            Ok(r) => {
                out.result = r.text;
                out.session = r.session;
            }
            Err(e) if exit == Some(0) => {
                out.note = Some(format!("the result of step {n} could not be read: {e}"));
            }
            Err(_) => {}
        }
        out
    }

    /// Move each stopping process on to its next signal while it does not
    /// end. A stopped headless run's log still names its session, so the
    /// pane can resume it.
    pub(super) fn escalate_stops(&self) {
        let mut harvest = Vec::new();
        {
            let mut st = self.lock();
            let panes: Vec<PaneId> = st.stops.keys().cloned().collect();
            for p in panes {
                let (ended, pid) = st
                    .panes
                    .get(&p)
                    .map_or((true, None), |l| (l.row.ended, l.pid));
                if ended {
                    if let Some(s) = st.stops.remove(&p).filter(|s| s.headless) {
                        harvest.push((s.task, s.step, p));
                    }
                    continue;
                }
                let (Some(s), Some(pid)) = (st.stops.get_mut(&p), pid) else {
                    continue;
                };
                if s.stage == 0 || s.since.elapsed() >= STOP_STAGE {
                    next_stage(s, pid);
                }
            }
        }
        for (task, idx, pane) in harvest {
            let harness = self
                .lock()
                .tasks
                .get(&task)
                .and_then(|r| r.info.steps.get(idx))
                .map(|s| s.spec.harness.clone());
            let Some(harness) = harness else {
                continue;
            };
            let read = self.read_log(&task, idx + 1, &harness, None);
            if let Some(s) = read.session.filter(|s| ids::check_session(s).is_ok()) {
                let mut st = self.lock();
                st.change(&pane, &self.log, |row| {
                    row.info.session.is_none() && {
                        row.info.session = Some(s);
                        true
                    }
                });
            }
        }
    }

    // ---- the queue ----

    pub(super) fn queue_add(&self, id: &TaskId, who: Actor) -> Result<Vec<TaskId>, String> {
        let mut st = self.lock();
        let row = st.tasks.get(id).ok_or_else(|| no_task(id))?;
        if row.info.status != TaskStatus::Ready {
            return Err(format!(
                "only a ready task can be queued; {id} is {}",
                rules::status_name(row.info.status)
            ));
        }
        if row.info.workspace.is_none() {
            return Err(format!("{id} has no workspace folder; set one first"));
        }
        if !st.queue.contains(id) {
            let mut order = st.queue.clone();
            order.push(id.clone());
            st.note(id, who, "added to the queue", &self.log);
            st.set_queue(order, &self.log);
        }
        let order = st.queue.clone();
        drop(st);
        self.wake_queue();
        Ok(order)
    }

    pub(super) fn queue_remove(&self, id: &TaskId, who: Actor) -> Result<Vec<TaskId>, String> {
        let mut st = self.lock();
        if !st.queue.contains(id) {
            return Err(format!("{id} is not in the queue"));
        }
        st.note(id, who, "taken out of the queue", &self.log);
        st.unqueue(id, &self.log);
        Ok(st.queue.clone())
    }

    pub(super) fn queue_move(
        &self,
        id: &TaskId,
        rank: u32,
        who: Actor,
    ) -> Result<Vec<TaskId>, String> {
        let mut st = self.lock();
        let mut order = st.queue.clone();
        let at = order
            .iter()
            .position(|q| q == id)
            .ok_or_else(|| format!("{id} is not in the queue"))?;
        let moved = order.remove(at);
        let to = usize::try_from(rank).unwrap_or(usize::MAX).min(order.len());
        order.insert(to, moved);
        if order != st.queue {
            st.note(
                id,
                who,
                format!("moved to place {} in the queue", to + 1),
                &self.log,
            );
            st.set_queue(order, &self.log);
        }
        let order = st.queue.clone();
        drop(st);
        self.wake_queue();
        Ok(order)
    }
}

/// Why a task cannot start at all right now: a step runs or is starting or
/// ending, or the task is Done or Cancelled.
fn start_conflict(st: &State, id: &TaskId, how: Start) -> Option<String> {
    if st.busy.contains(id) && !how.claimed {
        return Some(format!("{id} is starting or ending a step; try again"));
    }
    let t = &st.tasks.get(id)?.info;
    if matches!(t.status, TaskStatus::Done | TaskStatus::Cancelled) {
        return Some(format!(
            "{id} is {}; move it back first",
            rules::status_name(t.status)
        ));
    }
    rules::running_step(&t.steps).map(|i| format!("step {} of {id} already runs", i + 1))
}

/// Start stopping a step's process; [`Deckd::escalate_stops`] goes on.
fn begin_stop(st: &mut State, pane: PaneId, why: Stop, headless: bool, task: &TaskId, step: usize) {
    let pid = st.panes.get(&pane).and_then(|l| l.pid);
    let mut s = Stopping {
        since: Instant::now(),
        stage: 0,
        why,
        headless,
        task: task.clone(),
        step,
    };
    if let Some(pid) = pid {
        next_stage(&mut s, pid);
    }
    st.stops.insert(pane, s);
}

/// A move to Ready warns when the goal or the acceptance criteria are empty.
fn warn_gaps(st: &mut State, id: &TaskId, gaps: &[&str]) {
    if !gaps.is_empty() {
        st.notice(
            NoticeLevel::Warning,
            format!("{id} is ready, but its {} is empty", gaps.join(" and ")),
        );
    }
}
