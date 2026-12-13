//! deckd's timed work (SPEC 15.1, 15.6, 15.7, 11.7): the queue loop, the
//! scheduler, and the usage polls, with the schedule commands.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use deck_harness::Manifest;
use deck_proto::{
    Actor, Event, NoticeLevel, RunOutcome, ScheduleDraft, ScheduleId, ScheduleInfo, ScheduleKind,
    ScheduleRun, StepMode, TaskId, TaskInfo, UsageReport, UsageState, ids,
};

use super::engine::{RETRY_REASON, Start, no_task};
use super::{Deckd, State};
use crate::log::Log;
use crate::paths::now;
use crate::scheduler::{self, Verdict};
use crate::store::SchedRow;
use crate::tasks::{RunBy, Stop};
use crate::{agents, lanes, schedule, usage};

/// The queue looks for work this often, and at once after a change.
const QUEUE_TICK: Duration = Duration::from_secs(5);
/// The scheduler looks for due runs this often, and at once after a change.
const SCHEDULER_TICK: Duration = Duration::from_secs(30);
/// Each harness's usage is read this often (SPEC 11.7).
const USAGE_EVERY: i64 = 15 * 60;
/// The usage poll looks for harnesses that are due this often.
const USAGE_CHECK: Duration = Duration::from_secs(60);
/// A usage command that takes longer is stopped.
const USAGE_TIMEOUT: Duration = Duration::from_secs(20);
/// A schedule's grace when the draft names none.
const DEFAULT_GRACE: u32 = 60;

/// Wait for a wake or a timeout; false once deckd stops.
fn wait(rx: &Receiver<()>, every: Duration) -> bool {
    match rx.recv_timeout(every) {
        Ok(()) | Err(RecvTimeoutError::Timeout) => {
            while rx.try_recv().is_ok() {}
            true
        }
        Err(RecvTimeoutError::Disconnected) => false,
    }
}

/// What one scheduler pass must do.
#[derive(Debug, Default, PartialEq, Eq)]
struct TickPlan {
    /// Harnesses whose usage is read first.
    refresh: BTreeSet<String>,
    /// "Before reset" runs that go: their reserve is checked.
    reserve: Vec<ScheduleId>,
    /// Runs that are due: the planned time, and whether it is the retry
    /// after a limit.
    due: Vec<(ScheduleId, (i64, bool))>,
}

impl State {
    /// What the scheduler must do at `at`.
    fn tick_plan(&self, at: i64) -> TickPlan {
        let mut plan = TickPlan::default();
        for (id, s) in &self.schedules {
            let due = scheduler::due(s, at);
            let ScheduleKind::BeforeReset { harness, .. } = &s.info.kind else {
                plan.due.extend(due.map(|d| (id.clone(), d)));
                continue;
            };
            let read_at = self.usage.get(harness).map(|u| u.read_at);
            if s.active_run.is_some() {
                plan.reserve.push(id.clone());
                if scheduler::reserve_read_due(read_at, at) {
                    plan.refresh.insert(harness.clone());
                }
            } else if !s.info.paused
                && scheduler::refresh_due(&s.info.kind, s.info.next_run, at, read_at)
            {
                plan.refresh.insert(harness.clone());
            }
            if let Some(d) = due {
                // A run that comes due without a recent read reads first.
                if read_at.is_none_or(|r| r < d.0 - scheduler::REFRESH_BEFORE) {
                    plan.refresh.insert(harness.clone());
                }
                plan.due.push((id.clone(), d));
            }
        }
        plan
    }

    /// The verdict on a run of schedule `id` planned at `planned`, and its task.
    fn judge(&self, id: &ScheduleId, planned: i64, at: i64) -> Option<(Verdict, TaskId)> {
        let s = self.schedules.get(id)?;
        let task = s.info.task.clone();
        let mut lane = if self.tasks.contains_key(&task) {
            self.lane_block(&task)
        } else {
            Some(format!("{task} no longer exists"))
        };
        // "Before reset" runs on one harness go one at a time (SPEC 15.7).
        if let ScheduleKind::BeforeReset { harness, .. } = &s.info.kind {
            let other = self.schedules.values().find(|o| {
                o.info.id != *id
                    && o.active_run.is_some()
                    && matches!(&o.info.kind, ScheduleKind::BeforeReset { harness: h, .. } if h == harness)
            });
            if let Some(o) = other.filter(|_| lane.is_none()) {
                lane = Some(format!("{} runs on {harness} now", o.info.id));
            }
        }
        let verdict = scheduler::verdict(
            &s.info.kind,
            planned,
            s.info.grace_minutes,
            at,
            &self.usage_list(),
            lane.as_deref(),
        );
        Some((verdict, task))
    }

    /// Record a run that starts now, and plan the next one.
    fn begin_run(&mut self, id: &ScheduleId, due: (i64, bool), at: i64, log: &Log) {
        let (planned, retry) = due;
        let run = ScheduleRun {
            planned_at: planned,
            started_at: Some(at),
            outcome: RunOutcome::Started,
            reason: retry.then(|| RETRY_REASON.to_owned()),
        };
        let row = self.record_run(id, run, log);
        if let Some(s) = self.schedules.get_mut(id) {
            s.active_run = row;
        }
        self.advance(id, planned, retry, at, log);
    }

    /// Record a run that will not happen (Skipped or Missed), tell you, and
    /// plan the next one.
    fn close_run(
        &mut self,
        id: &ScheduleId,
        due: (i64, bool),
        at: i64,
        outcome: RunOutcome,
        why: String,
        log: &Log,
    ) {
        let (planned, retry) = due;
        let task = self.schedules.get(id).map(|s| s.info.task.clone());
        let run = ScheduleRun {
            planned_at: planned,
            started_at: None,
            outcome,
            reason: Some(why.clone()),
        };
        self.record_run(id, run, log);
        self.advance(id, planned, retry, at, log);
        let verb = if outcome == RunOutcome::Skipped {
            "skipped"
        } else {
            "missed"
        };
        let of = task.map(|t| format!(" of {t}")).unwrap_or_default();
        self.notice(
            NoticeLevel::Warning,
            format!("the {id} run{of} was {verb}: {why}"),
        );
    }

    /// The task to stop, why, and the reserve, when a "before reset" run
    /// that goes has reached its reserve.
    fn reserve_hit(&self, id: &ScheduleId) -> Option<(TaskId, String, u8)> {
        let s = self.schedules.get(id).filter(|s| s.active_run.is_some())?;
        let ScheduleKind::BeforeReset {
            reserve_percent, ..
        } = s.info.kind
        else {
            return None;
        };
        let why = schedule::reserve_hit(&s.info.kind, &self.usage_list(), now())?;
        Some((s.info.task.clone(), why, reserve_percent))
    }

    /// Plan the next run of a schedule after one was handled at `planned`.
    fn advance(&mut self, id: &ScheduleId, planned: i64, retry: bool, at: i64, log: &Log) {
        let usage = self.usage_list();
        let Some(s) = self.schedules.get_mut(id) else {
            return;
        };
        if retry {
            s.retry_at = None;
        } else {
            s.not_before = scheduler::floor_after(&s.info.kind, planned, &usage);
        }
        s.info.next_run = scheduler::next(&s.info.kind, at, s.not_before, &usage);
        let row = s.clone();
        self.save_schedule(&row, log);
    }

    fn save_schedule(&mut self, row: &SchedRow, log: &Log) {
        if let Err(e) = self.store.put_schedule(row) {
            log.line(format!("cannot save {}: {e}", row.info.id));
        }
        self.emit(Event::ScheduleUpdated(Box::new(row.info.clone())));
    }

    /// Record a run of a schedule; returns its store row.
    fn record_run(&mut self, id: &ScheduleId, run: ScheduleRun, log: &Log) -> Option<i64> {
        let row = match self.store.add_run(id, &run) {
            Ok(row) => Some(row),
            Err(e) => {
                log.line(format!("cannot save a run of {id}: {e}"));
                None
            }
        };
        if let Some(s) = self.schedules.get_mut(id) {
            s.info.last = Some(run);
        }
        row
    }

    /// New usage numbers move "before reset" runs of that harness.
    fn replan(&mut self, harness: &str, at: i64, log: &Log) {
        let usage = self.usage_list();
        let changed: Vec<SchedRow> = self
            .schedules
            .values_mut()
            .filter(|s| {
                matches!(&s.info.kind, ScheduleKind::BeforeReset { harness: h, .. } if h == harness)
                    && !s.info.paused
                    && s.active_run.is_none()
            })
            .filter_map(|s| {
                let next = scheduler::next(&s.info.kind, at, s.not_before, &usage);
                (next != s.info.next_run).then(|| {
                    s.info.next_run = next;
                    s.clone()
                })
            })
            .collect();
        for row in changed {
            self.save_schedule(&row, log);
        }
    }
}

impl Deckd {
    // ---- the queue ----

    pub(super) fn queue_loop(self: Arc<Self>, rx: &Receiver<()>) {
        loop {
            self.queue_tick();
            if self.stop.load(Ordering::Relaxed) || !wait(rx, QUEUE_TICK) {
                break;
            }
        }
    }

    /// Start queued tasks in order while there is room (SPEC 15.1) and
    /// their lane is free (SPEC 10.7).
    fn queue_tick(self: &Arc<Self>) {
        let picks = {
            let st = self.lock();
            let queued: Vec<&TaskInfo> = st
                .queue
                .iter()
                .filter(|id| !st.busy.contains(*id))
                .filter_map(|id| st.tasks.get(id))
                .map(|r| &r.info)
                .collect();
            let running = st.running();
            let queue_runs = st
                .tasks
                .values()
                .filter(|r| r.run_by == Some(RunBy::Queue))
                .count();
            lanes::pick(&queued, &running, queue_runs, self.concurrency, |t| {
                t.workspace
                    .as_ref()
                    .and_then(|w| st.folder_owner(&agents::real_folder(&w.folder)))
                    .is_some()
            })
        };
        for id in picks {
            if let Err(e) = self.start_task(&id, Start::auto(RunBy::Queue)) {
                self.log.line(format!("queue: {e}"));
            }
        }
    }

    // ---- schedules ----

    pub(super) fn scheduler_loop(self: Arc<Self>, rx: &Receiver<()>) {
        // The first pass runs at once: runs missed while deckd was down are
        // handled before anything else (SPEC 15.6).
        loop {
            self.scheduler_tick(now());
            if self.stop.load(Ordering::Relaxed) || !wait(rx, SCHEDULER_TICK) {
                break;
            }
        }
    }

    /// One pass of the scheduler at time `at`: usage reads that "before
    /// reset" runs need, reserve checks of the runs that go, then the
    /// runs that are due.
    pub(super) fn scheduler_tick(self: &Arc<Self>, at: i64) {
        let plan = self.lock().tick_plan(at);
        for h in &plan.refresh {
            if let Err(e) = self.refresh_usage(h) {
                self.log.line(format!("usage {h}: {e}"));
            }
        }
        for id in plan.reserve {
            self.check_reserve(&id);
        }
        for (id, due) in plan.due {
            self.run_schedule(&id, due, at);
        }
    }

    /// Stop a "before reset" run that reached its reserve (SPEC 15.7).
    fn check_reserve(&self, id: &ScheduleId) {
        let hit = self.lock().reserve_hit(id);
        if let Some((task, why, percent)) = hit {
            if let Err(e) = self.stop_task(&task, Actor::Deck, Stop::Reserve(percent), Some(why)) {
                self.log.line(format!("{id}: cannot stop {task}: {e}"));
            }
        }
    }

    /// Decide a due run of a schedule and act on it.
    fn run_schedule(self: &Arc<Self>, id: &ScheduleId, due: (i64, bool), at: i64) {
        let mut st = self.lock();
        let Some((verdict, task)) = st.judge(id, due.0, at) else {
            return;
        };
        match verdict {
            Verdict::NotYet | Verdict::Wait(_) => {}
            Verdict::Skip(why) => st.close_run(id, due, at, RunOutcome::Skipped, why, &self.log),
            Verdict::Missed(why) => st.close_run(id, due, at, RunOutcome::Missed, why, &self.log),
            Verdict::Start => {
                st.begin_run(id, due, at, &self.log);
                drop(st);
                // A start that fails or waits at a gate ends the run itself.
                if let Err(e) = self.start_task(&task, Start::auto(RunBy::Schedule)) {
                    self.log.line(format!("{id}: {e}"));
                }
            }
        }
    }

    pub(super) fn schedule_list(&self) -> Vec<ScheduleInfo> {
        self.lock()
            .schedules
            .values()
            .map(|s| s.info.clone())
            .collect()
    }

    pub(super) fn schedule_create(
        self: &Arc<Self>,
        draft: ScheduleDraft,
        who: Actor,
    ) -> Result<ScheduleInfo, String> {
        draft.validate().map_err(|e| e.to_string())?;
        let mut refresh = None;
        match &draft.kind {
            ScheduleKind::Repeat { time_zone, .. } => schedule::check_time_zone(time_zone)?,
            ScheduleKind::BeforeReset {
                harness,
                when_unknown_run,
                ..
            } => {
                let loaded = self.harnesses.current();
                let has_usage = agents::manifest(&loaded, harness)?.usage_argv().is_some();
                if !has_usage && !when_unknown_run {
                    return Err(format!(
                        "{harness} has no usage command, so a before-reset run could never start; allow runs with unknown usage to schedule it anyway"
                    ));
                }
                if has_usage {
                    refresh = Some(harness.clone());
                }
            }
            ScheduleKind::Once { .. } => {}
        }
        let mut st = self.lock();
        let task = st
            .tasks
            .get(&draft.task)
            .ok_or_else(|| no_task(&draft.task))?;
        if task.info.workspace.is_none() {
            return Err(format!("{} has no workspace folder", draft.task));
        }
        if task.info.steps.is_empty() {
            return Err(format!("{} has no steps to run", draft.task));
        }
        if let Some(i) = task
            .info
            .steps
            .iter()
            .position(|s| s.spec.mode == StepMode::Interactive)
        {
            return Err(format!(
                "step {} of {} is interactive, but a scheduled run has nobody to answer it; make it headless",
                i + 1,
                draft.task
            ));
        }
        let at = now();
        let usage = st.usage_list();
        let next_run = scheduler::next(&draft.kind, at, 0, &usage);
        if matches!(draft.kind, ScheduleKind::Once { .. }) && next_run.is_none() {
            return Err("that time has passed".into());
        }
        if refresh.as_ref().is_some_and(|h| st.usage.contains_key(h)) {
            refresh = None;
        }
        let id = st.store.next_schedule().map_err(|e| e.to_string())?;
        let row = SchedRow {
            info: ScheduleInfo {
                id: id.clone(),
                task: draft.task.clone(),
                kind: draft.kind,
                grace_minutes: draft.grace_minutes.unwrap_or(DEFAULT_GRACE),
                retry_after_reset: draft.retry_after_reset,
                paused: false,
                next_run,
                last: None,
                created: at,
            },
            not_before: 0,
            retry_at: None,
            active_run: None,
        };
        st.schedules.insert(id.clone(), row.clone());
        st.save_schedule(&row, &self.log);
        st.note(&draft.task, who, format!("scheduled as {id}"), &self.log);
        drop(st);
        if let Some(h) = refresh {
            let me = self.clone();
            thread::spawn(move || {
                if let Err(e) = me.refresh_usage(&h) {
                    me.log.line(format!("usage {h}: {e}"));
                }
            });
        }
        self.wake_scheduler();
        Ok(row.info)
    }

    pub(super) fn schedule_pause(
        &self,
        id: &ScheduleId,
        paused: bool,
    ) -> Result<ScheduleInfo, String> {
        let mut st = self.lock();
        let usage = st.usage_list();
        let s = st
            .schedules
            .get_mut(id)
            .ok_or_else(|| format!("no schedule {id}"))?;
        if s.info.paused == paused {
            return Ok(s.info.clone());
        }
        s.info.paused = paused;
        if !paused {
            // Runs planned while it was paused do not come back as misses.
            s.info.next_run = scheduler::next(&s.info.kind, now(), s.not_before, &usage);
        }
        let row = s.clone();
        st.save_schedule(&row, &self.log);
        let verb = if paused { "paused" } else { "resumed" };
        st.note(
            &row.info.task,
            Actor::You,
            format!("{verb} {id}"),
            &self.log,
        );
        drop(st);
        self.wake_scheduler();
        Ok(row.info)
    }

    pub(super) fn schedule_skip_next(&self, id: &ScheduleId) -> Result<ScheduleInfo, String> {
        let mut st = self.lock();
        let s = st
            .schedules
            .get(id)
            .ok_or_else(|| format!("no schedule {id}"))?;
        let planned = s
            .info
            .next_run
            .ok_or_else(|| format!("{id} has no planned run to skip"))?;
        let task = s.info.task.clone();
        let run = ScheduleRun {
            planned_at: planned,
            started_at: None,
            outcome: RunOutcome::Skipped,
            reason: Some("you skipped this run".into()),
        };
        st.record_run(id, run, &self.log);
        st.advance(id, planned, false, now(), &self.log);
        st.note(
            &task,
            Actor::You,
            format!("skipped the next run of {id}"),
            &self.log,
        );
        st.schedules
            .get(id)
            .map(|s| s.info.clone())
            .ok_or_else(|| format!("no schedule {id}"))
    }

    pub(super) fn schedule_delete(&self, id: &ScheduleId) -> Result<(), String> {
        let mut st = self.lock();
        let s = st
            .schedules
            .remove(id)
            .ok_or_else(|| format!("no schedule {id}"))?;
        st.store.delete_schedule(id).map_err(|e| e.to_string())?;
        st.emit(Event::ScheduleRemoved {
            schedule: id.clone(),
        });
        st.note(&s.info.task, Actor::You, format!("deleted {id}"), &self.log);
        Ok(())
    }

    // ---- usage ----

    pub(super) fn usage_loop(self: Arc<Self>) {
        while !self.stop.load(Ordering::Relaxed) {
            for h in self.usage_due() {
                if let Err(e) = self.refresh_usage(&h) {
                    self.log.line(format!("usage {h}: {e}"));
                }
            }
            thread::sleep(USAGE_CHECK);
        }
    }

    /// Harnesses with a usage command whose read is due: installed ones
    /// whose last read is 15 minutes old or more, or said "not installed";
    /// and ones that are not installed but whose last read does not say so
    /// yet. Reading those runs nothing: it only puts "not installed" in
    /// place of an old error or old numbers.
    fn usage_due(&self) -> Vec<String> {
        let loaded = self.harnesses.reload();
        let Ok(registry) = agents::registry(&loaded) else {
            return Vec::new();
        };
        // The look-ups read the disk, so they happen before the lock.
        let found: Vec<(&str, bool)> = registry
            .iter()
            .filter_map(|h| {
                let program = h.manifest.usage_argv()?.first()?;
                let path = self.usage_path(&h.manifest);
                Some((
                    h.manifest.id.as_str(),
                    agents::find_program(program, &path).is_some(),
                ))
            })
            .collect();
        let at = now();
        let st = self.lock();
        found
            .into_iter()
            .filter(|&(id, installed)| {
                let last = st.usage.get(id);
                let missing = |u: &UsageReport| u.state == Some(UsageState::NotInstalled);
                if installed {
                    last.is_none_or(|u| missing(u) || at - u.read_at >= USAGE_EVERY)
                } else {
                    last.is_some_and(|u| !missing(u))
                }
            })
            .map(|(id, _)| id.to_owned())
            .collect()
    }

    /// `PATH` for a harness's usage command: the one its panes get.
    fn usage_path(&self, m: &Manifest) -> OsString {
        self.search_path(m.env.get("PATH").map(String::as_str))
    }

    pub(super) fn usage_refresh(&self, harness: &str) -> Result<UsageReport, String> {
        ids::check_slug("harness", harness, 32).map_err(|e| e.to_string())?;
        // You may have installed the harness since the login PATH was read.
        let loaded = self.harnesses.current();
        if let Ok(m) = agents::manifest(&loaded, harness) {
            let program = m.usage_argv().and_then(<[String]>::first);
            if program.is_some_and(|p| agents::find_program(p, &self.usage_path(m)).is_none()) {
                let _ = self.login.refresh();
            }
        }
        self.refresh_usage(harness)
    }

    /// Read one harness's usage now, outside the lock; keep it, tell the
    /// windows, and move the "before reset" runs it plans.
    pub(super) fn refresh_usage(&self, harness: &str) -> Result<UsageReport, String> {
        let loaded = self.harnesses.current();
        let h = agents::registry(&loaded)?
            .get(harness)
            .ok_or_else(|| format!("no harness {harness:?} on this host"))?;
        if h.manifest.usage_argv().is_none() {
            return Err(format!("{harness} has no usage command"));
        }
        let path = self.usage_path(&h.manifest);
        let report = usage::read(&h.manifest, &path, USAGE_TIMEOUT);
        let mut st = self.lock();
        if let Err(e) = st.store.put_usage(&report) {
            self.log
                .line(format!("cannot save the usage of {harness}: {e}"));
        }
        st.usage.insert(harness.to_owned(), report.clone());
        st.emit(Event::UsageUpdated(report.clone()));
        st.replan(harness, now(), &self.log);
        drop(st);
        self.wake_scheduler();
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};

    use deck_proto::{
        Gate, PaneId, PermissionLevel, Priority, Step, StepSpec, StepState, StepStatus, TaskStatus,
        TaskWorkspace, UsageWindowInfo, Weekday,
    };

    use super::*;
    use crate::store::Store;
    use crate::tasks::TaskRow;

    struct Fixture {
        _dir: tempfile::TempDir,
        st: State,
        log: Log,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let st = State {
            boot: 1,
            store: Store::open(&dir.path().join("deck.db")).unwrap(),
            panes: BTreeMap::new(),
            pending: BTreeMap::new(),
            seq: 0,
            ring: VecDeque::new(),
            windows: Vec::new(),
            tasks: BTreeMap::new(),
            queue: Vec::new(),
            schedules: BTreeMap::new(),
            usage: BTreeMap::new(),
            busy: BTreeSet::new(),
            stops: BTreeMap::new(),
            projects: BTreeMap::new(),
            workspaces: BTreeMap::new(),
            making: BTreeMap::new(),
            dropping: BTreeSet::new(),
            clearing: BTreeSet::new(),
            installs: BTreeSet::new(),
            recent: crate::manager::Recent::default(),
            observer: crate::notify::observer().0,
            voices: Default::default(),
        };
        let log = Log::open(&dir.path().join("serve.log"));
        Fixture { _dir: dir, st, log }
    }

    fn add_task(st: &mut State, n: u64, repo: &str) -> TaskId {
        let id = TaskId::new(n);
        let step = Step {
            spec: StepSpec {
                name: "run".into(),
                harness: "h".into(),
                model: None,
                effort: None,
                permission: Some(PermissionLevel::Auto),
                mode: StepMode::Headless,
                readonly: false,
                gate: Gate::Auto,
                prompt: "do it".into(),
                max_minutes: None,
            },
            state: StepState::default(),
        };
        let info = TaskInfo {
            id: id.clone(),
            title: format!("task {n}"),
            spec: String::new(),
            status: TaskStatus::Ready,
            priority: Priority::Normal,
            labels: vec![],
            repo: Some(repo.into()),
            workspace: Some(TaskWorkspace {
                folder: format!("/nonexistent/w{n}"),
                laptop_folder: None,
                branch: None,
            }),
            scope: vec![],
            steps: vec![step],
            blocked: None,
            created_by: Actor::You,
            created: 0,
            updated: 0,
            started: None,
            done: None,
            queued: None,
        };
        st.tasks.insert(id.clone(), TaskRow { info, run_by: None });
        id
    }

    fn add_schedule(
        st: &mut State,
        n: u64,
        task: &TaskId,
        kind: ScheduleKind,
        next_run: Option<i64>,
    ) -> ScheduleId {
        let id = ScheduleId::new(n);
        let row = SchedRow {
            info: ScheduleInfo {
                id: id.clone(),
                task: task.clone(),
                kind,
                grace_minutes: 60,
                retry_after_reset: true,
                paused: false,
                next_run,
                last: None,
                created: 0,
            },
            not_before: 0,
            retry_at: None,
            active_run: None,
        };
        st.schedules.insert(id.clone(), row);
        id
    }

    fn set_usage(st: &mut State, left: u8, resets_at: i64, read_at: i64) {
        let report = UsageReport {
            harness: "h".into(),
            read_at,
            windows: vec![UsageWindowInfo {
                name: "Claude 7 Day".into(),
                account: None,
                remaining_percent: Some(left),
                resets_at: Some(resets_at),
            }],
            accounts_without_usage: Vec::new(),
            error: None,
            state: None,
        };
        st.usage.insert("h".into(), report);
    }

    fn last(st: &State, id: &ScheduleId) -> ScheduleRun {
        st.schedules[id].info.last.clone().unwrap()
    }

    fn notices(st: &State) -> String {
        st.ring
            .iter()
            .filter(|(_, l)| l.contains("\"notice\""))
            .map(|(_, l)| l.to_string())
            .collect()
    }

    #[test]
    fn a_run_later_than_the_grace_is_missed_and_the_next_one_planned() {
        let Fixture { _dir, mut st, log } = fixture();
        let t0 = now();
        let task = add_task(&mut st, 1, "/r/a");
        let kind = ScheduleKind::Repeat {
            days: vec![
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri,
                Weekday::Sat,
                Weekday::Sun,
            ],
            time: "07:00".into(),
            time_zone: "UTC".into(),
        };
        let planned = schedule::next_run(&kind, t0, &[]).unwrap();
        let id = add_schedule(&mut st, 1, &task, kind, Some(planned));
        assert!(st.tick_plan(planned - 1).due.is_empty());

        // deckd was down for two hours past the planned start.
        let at = planned + 2 * 3600;
        let plan = st.tick_plan(at);
        assert_eq!(plan.due, vec![(id.clone(), (planned, false))]);
        let (verdict, _) = st.judge(&id, planned, at).unwrap();
        let Verdict::Missed(why) = verdict else {
            panic!("want missed, got {verdict:?}");
        };
        st.close_run(&id, (planned, false), at, RunOutcome::Missed, why, &log);
        let run = last(&st, &id);
        assert_eq!((run.outcome, run.planned_at), (RunOutcome::Missed, planned));
        assert_eq!(st.schedules[&id].info.next_run, Some(planned + 86_400));
        assert!(notices(&st).contains("was missed"), "you are told");
        assert_eq!(st.store.runs(&id, 10).unwrap(), vec![run], "it is stored");

        // Inside the grace, a start goes ahead.
        let next = planned + 86_400;
        assert_eq!(
            st.judge(&id, next, next + 59 * 60).unwrap().0,
            Verdict::Start
        );
    }

    #[test]
    fn a_busy_lane_waits_inside_the_grace_then_misses() {
        let Fixture { _dir, mut st, log } = fixture();
        let t0 = now() + 600;
        let task = add_task(&mut st, 1, "/r/a");
        let other = add_task(&mut st, 2, "/r/a/");
        if let Some(row) = st.tasks.get_mut(&other) {
            row.info.steps[0].state.status = StepStatus::Running;
            row.info.steps[0].state.pane = Some(PaneId::new(9));
        }
        let id = add_schedule(&mut st, 1, &task, ScheduleKind::Once { at: t0 }, Some(t0));
        let Verdict::Wait(why) = st.judge(&id, t0, t0 + 60).unwrap().0 else {
            panic!("want wait");
        };
        assert!(why.contains("T-2"), "{why}");
        let Verdict::Missed(why) = st.judge(&id, t0, t0 + 3601).unwrap().0 else {
            panic!("want missed");
        };
        assert!(why.contains("T-2"), "{why}");
        st.close_run(&id, (t0, false), t0 + 3601, RunOutcome::Missed, why, &log);
        assert_eq!(st.schedules[&id].info.next_run, None, "a one-off is over");
    }

    #[test]
    fn before_reset_skips_below_the_least_percent_and_waits_for_the_next_reset() {
        let Fixture { _dir, mut st, log } = fixture();
        let t0 = now();
        let reset = t0 + 4 * 3600;
        set_usage(&mut st, 6, reset, t0);
        let task = add_task(&mut st, 1, "/r/a");
        let kind = ScheduleKind::BeforeReset {
            harness: "h".into(),
            window: "7 day".into(),
            hours_before: 8,
            min_percent: 20,
            reserve_percent: 5,
            when_unknown_run: false,
        };
        let planned = scheduler::next(&kind, t0, 0, &st.usage_list()).unwrap();
        assert_eq!(planned, t0 + 1, "the window is already open");
        let id = add_schedule(&mut st, 1, &task, kind, Some(planned));
        let plan = st.tick_plan(planned);
        assert_eq!(plan.due, vec![(id.clone(), (planned, false))]);
        assert!(plan.refresh.is_empty(), "the usage read is fresh");
        let Verdict::Skip(why) = st.judge(&id, planned, planned).unwrap().0 else {
            panic!("want skip");
        };
        assert!(why.contains("6 %") && why.contains("20 %"), "{why}");
        st.close_run(
            &id,
            (planned, false),
            planned,
            RunOutcome::Skipped,
            why,
            &log,
        );
        assert_eq!(last(&st, &id).outcome, RunOutcome::Skipped);
        assert_eq!(
            st.schedules[&id].info.next_run, None,
            "this window does not run again"
        );
        assert!(notices(&st).contains("was skipped"));

        // A read after the reset shows the next window: the run is planned in it.
        let next_reset = reset + 7 * 86_400;
        set_usage(&mut st, 100, next_reset, reset + 60);
        st.replan("h", reset + 60, &log);
        assert_eq!(st.schedules[&id].info.next_run, Some(next_reset - 8 * 3600));
        // 30 minutes before that run, the usage is read again.
        assert!(
            st.tick_plan(next_reset - 8 * 3600 - 29 * 60)
                .refresh
                .contains("h")
        );
    }

    #[test]
    fn a_limit_gets_one_retry_five_minutes_after_the_reset() {
        let Fixture { _dir, mut st, log } = fixture();
        let t0 = now();
        let reset = t0 + 3600;
        set_usage(&mut st, 0, reset, t0);
        let task = add_task(&mut st, 1, "/r/a");
        let id = add_schedule(&mut st, 1, &task, ScheduleKind::Once { at: t0 }, Some(t0));
        assert_eq!(st.judge(&id, t0, t0).unwrap().0, Verdict::Start);
        st.begin_run(&id, (t0, false), t0, &log);
        assert_eq!(last(&st, &id).outcome, RunOutcome::Started);
        assert_eq!(st.schedules[&id].info.next_run, None);

        st.run_over(
            &task,
            RunOutcome::Failed,
            Some("step 1 hit a usage limit".into()),
            Some("h"),
            &log,
        );
        let s = &st.schedules[&id];
        assert_eq!(s.active_run, None);
        assert_eq!(s.retry_at, Some(reset + 300));
        assert_eq!(last(&st, &id).outcome, RunOutcome::Failed);

        assert!(st.tick_plan(reset + 299).due.is_empty());
        let plan = st.tick_plan(reset + 300);
        assert_eq!(plan.due, vec![(id.clone(), (reset + 300, true))]);
        assert_eq!(
            st.judge(&id, reset + 300, reset + 300).unwrap().0,
            Verdict::Start
        );
        st.begin_run(&id, (reset + 300, true), reset + 300, &log);
        assert_eq!(st.schedules[&id].retry_at, None);
        assert_eq!(last(&st, &id).reason.as_deref(), Some(RETRY_REASON));

        // The retry hits the limit too: no second retry.
        st.run_over(&task, RunOutcome::Failed, None, Some("h"), &log);
        assert_eq!(st.schedules[&id].retry_at, None);
    }
}
