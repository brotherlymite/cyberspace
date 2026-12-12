//! Notifications (SPEC 17.4, 18): deckd's events become Telegram messages
//! while you are away from the window.
//!
//! `State::emit` hands each event to an [`Observer`], which keeps the kinds
//! that can lead to a notice and passes them on without blocking. The
//! notifier thread ([`run`], started by `crate::telegram`) turns them into
//! notices with [`Watch`], and [`Policy`] decides what goes out: nothing
//! while you use the window, nothing but errors while muted, only errors
//! and host trouble in quiet hours (the rest in one digest when they end),
//! at most one message for each pane each minute, and one digest for a
//! burst.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::Duration;

use deck_proto::text::clean_line;
use deck_proto::{
    Event, Lamp, ManagerSettings, PaneId, PaneInfo, PaneKind, Request, Snapshot, StepStatus,
    SyncBadge, TaskId, TaskInfo, TaskStatus, WorkspaceId, WorkspaceInfo,
};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde::de::DeserializeOwned;

use crate::paths::now;
use crate::telegram::{Deck, Telegram};

/// Notices wait this long for others to join them, in seconds.
pub const GATHER: i64 = 10;
/// At most one message for each pane (or task, or workspace) this often.
const PER_KEY: i64 = 60;
/// More notices than this in one gather window go out as one digest.
const BURST: usize = 3;
/// Notices kept for the digest at the end of quiet hours.
const MAX_QUIET: usize = 50;
/// Lines of a digest; the rest are counted.
const DIGEST_LINES: usize = 20;
/// The window counts as in use for this long after your last input.
pub const PRESENT_FOR: i64 = 5 * 60;
/// The disk is checked this often, and is trouble from this percent.
const DISK_EVERY: i64 = 10 * 60;
const DISK_FULL: u64 = 90;
/// Quiet hours and whether a bot token is stored are read this often.
const READ_EVERY: i64 = 30;
/// The longest the notifier waits before it looks at its timers.
const TICK: Duration = Duration::from_secs(1);
/// Events waiting for the notifier. When it falls this far behind, new
/// events are dropped instead of slowing deckd.
const BUFFER: usize = 1024;

/// The receiving end of the [`Observer`], for the notifier thread.
pub type Notices = Receiver<Event>;

/// The sending end, kept by deckd's `State`.
#[derive(Clone)]
pub struct Observer {
    tx: SyncSender<Event>,
}

pub fn observer() -> (Observer, Notices) {
    let (tx, rx) = mpsc::sync_channel(BUFFER);
    (Observer { tx }, rx)
}

impl Observer {
    /// Pass on an event that can lead to a notice. Never blocks.
    pub fn observe(&self, event: &Event) {
        let wanted = matches!(
            event,
            Event::PaneOpened(_)
                | Event::PaneUpdated(_)
                | Event::PaneRemoved { .. }
                | Event::TaskUpdated(_)
                | Event::TaskRemoved { .. }
                | Event::QueueChanged { .. }
                | Event::WorkspaceUpdated(_)
                | Event::WorkspaceRemoved { .. }
        );
        if wanted {
            let _ = self.tx.try_send(event.clone());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    NeedsYou,
    YourTurn,
    /// A pane's lamp turned Error.
    Error,
    Limit,
    StepDone,
    StepFailed,
    /// A task became Done.
    TaskDone,
    QueueEmpty,
    Conflict,
    /// The disk is nearly full, or deckd started again.
    Host,
}

impl Kind {
    /// Goes out in quiet hours.
    fn urgent(self) -> bool {
        matches!(self, Kind::Error | Kind::Host)
    }
}

/// Something worth a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub kind: Kind,
    /// What it is about (`pane:p3`, `task:T-4`, `queue`, `ws:ws-2`,
    /// `host:disk`): one message for each key each minute.
    pub key: String,
    /// The first line is its line in a digest.
    pub text: String,
}

/// A message to send, and the keys it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Out {
    pub text: String,
    pub keys: Vec<String>,
}

/// What the policy needs to know about now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ctx {
    pub now: i64,
    /// Someone is paired: there is a chat to send to.
    pub paired: bool,
    /// The window has focus and you used it in the last 5 minutes.
    pub present: bool,
    pub muted: bool,
    pub quiet: bool,
}

/// Turns events into notices. It remembers what it saw last (lamps, task
/// and step statuses, the queue, conflicts), so only a change is news.
#[derive(Debug, Default)]
pub struct Watch {
    lamps: HashMap<PaneId, Lamp>,
    tasks: HashMap<TaskId, (TaskStatus, Vec<StepStatus>)>,
    /// The queue had tasks.
    queued: bool,
    conflicts: HashMap<WorkspaceId, bool>,
}

impl Watch {
    pub fn new(
        panes: &[PaneInfo],
        tasks: &[TaskInfo],
        queued: bool,
        workspaces: &[WorkspaceInfo],
    ) -> Self {
        Self {
            lamps: panes.iter().map(|p| (p.id.clone(), p.lamp)).collect(),
            tasks: tasks
                .iter()
                .map(|t| (t.id.clone(), task_state(t)))
                .collect(),
            queued,
            conflicts: workspaces
                .iter()
                .map(|w| (w.id.clone(), has_conflicts(w)))
                .collect(),
        }
    }

    /// What deckd has now, read through its commands.
    fn load(deck: &dyn Deck) -> Self {
        let panes = fetch::<Snapshot>(deck, Request::Snapshot).map_or_else(Vec::new, |s| s.panes);
        let tasks = fetch::<Vec<TaskInfo>>(deck, Request::TaskList).unwrap_or_default();
        let queue = fetch::<Vec<TaskId>>(deck, Request::QueueList).unwrap_or_default();
        let workspaces =
            fetch::<Vec<WorkspaceInfo>>(deck, Request::WorkspaceList).unwrap_or_default();
        Self::new(&panes, &tasks, !queue.is_empty(), &workspaces)
    }

    pub fn event(&mut self, event: &Event) -> Option<Notice> {
        match event {
            Event::PaneOpened(p) | Event::PaneUpdated(p) => self.pane(p),
            Event::PaneRemoved { pane } => {
                self.lamps.remove(pane);
                None
            }
            Event::TaskUpdated(t) => self.task(t),
            Event::TaskRemoved { task } => {
                self.tasks.remove(task);
                None
            }
            Event::QueueChanged { order } => {
                let was = std::mem::replace(&mut self.queued, !order.is_empty());
                (was && order.is_empty()).then(|| Notice {
                    kind: Kind::QueueEmpty,
                    key: "queue".to_owned(),
                    text: "The queue is empty.".to_owned(),
                })
            }
            Event::WorkspaceUpdated(w) => {
                let now = has_conflicts(w);
                let was = self.conflicts.insert(w.id.clone(), now).unwrap_or(false);
                let files = w.sync.as_ref().map_or(0, |s| s.conflicts.len());
                (now && !was).then(|| Notice {
                    kind: Kind::Conflict,
                    key: format!("ws:{}", w.id),
                    text: format!(
                        "Sync conflicts in {}: {files} file(s).",
                        clean_line(&w.laptop_folder, 120)
                    ),
                })
            }
            Event::WorkspaceRemoved { workspace } => {
                self.conflicts.remove(workspace);
                None
            }
            _ => None,
        }
    }

    fn pane(&mut self, p: &PaneInfo) -> Option<Notice> {
        let before = self.lamps.insert(p.id.clone(), p.lamp);
        if before == Some(p.lamp) || p.kind != PaneKind::Agent {
            return None;
        }
        let (kind, what) = match p.lamp {
            Lamp::NeedsYou => (Kind::NeedsYou, "needs you"),
            Lamp::YourTurn => (Kind::YourTurn, "your turn"),
            Lamp::Error => (Kind::Error, "error"),
            Lamp::Limit => (Kind::Limit, "hit a usage limit"),
            _ => return None,
        };
        let mut text = format!("{} ({}): {what}", clean_line(&p.title, 80), p.id);
        if let Some(s) = p.summary.as_deref().filter(|s| !s.trim().is_empty()) {
            text.push('\n');
            text.push_str(&clean_line(s, 300));
        }
        Some(Notice {
            kind,
            key: format!("pane:{}", p.id),
            text,
        })
    }

    fn task(&mut self, t: &TaskInfo) -> Option<Notice> {
        let (status, steps) = task_state(t);
        let (was_status, was_steps) = self.tasks.insert(t.id.clone(), (status, steps.clone()))?;
        // The last step that turned `want` in this change.
        let turned = |want: StepStatus| {
            steps
                .iter()
                .enumerate()
                .rev()
                .find(|(i, s)| **s == want && was_steps.get(*i) != Some(&want))
                .map(|(i, _)| i)
        };
        let name = |i: usize| {
            t.steps
                .get(i)
                .map_or_else(String::new, |s| clean_line(&s.spec.name, 60))
        };
        let title = format!("{} {}", t.id, clean_line(&t.title, 80));
        let (kind, text) = if let Some(i) = turned(StepStatus::Failed) {
            (
                Kind::StepFailed,
                format!("{title}: step {} \"{}\" failed", i + 1, name(i)),
            )
        } else if status == TaskStatus::Done && was_status != TaskStatus::Done {
            (Kind::TaskDone, format!("{title} is done"))
        } else if let Some(i) = turned(StepStatus::Done) {
            (
                Kind::StepDone,
                format!("{title}: step {} \"{}\" is done", i + 1, name(i)),
            )
        } else {
            return None;
        };
        Some(Notice {
            kind,
            key: format!("task:{}", t.id),
            text,
        })
    }
}

fn task_state(t: &TaskInfo) -> (TaskStatus, Vec<StepStatus>) {
    (t.status, t.steps.iter().map(|s| s.state.status).collect())
}

fn has_conflicts(w: &WorkspaceInfo) -> bool {
    w.sync
        .as_ref()
        .is_some_and(|s| s.badge == SyncBadge::Conflicts)
}

fn fetch<T: DeserializeOwned>(deck: &dyn Deck, req: Request) -> Option<T> {
    serde_json::from_value(deck.call(req).ok()?).ok()
}

/// Decides what goes out and when (SPEC 18). Times are Unix seconds.
#[derive(Debug)]
pub struct Policy {
    gather: i64,
    /// When each key last sent a message.
    sent: HashMap<String, i64>,
    /// Notices in the open gather window, one for each key.
    pending: Vec<Notice>,
    flush_at: Option<i64>,
    /// Notices whose key sent a message less than a minute ago, by key,
    /// with the time they may go.
    later: HashMap<String, (i64, Notice)>,
    /// Kept in quiet hours for the digest at their end.
    quiet: Vec<Notice>,
    was_quiet: bool,
}

impl Policy {
    pub fn new(gather: i64, sent: impl IntoIterator<Item = (String, i64)>) -> Self {
        Self {
            gather,
            sent: sent.into_iter().collect(),
            pending: Vec::new(),
            flush_at: None,
            later: HashMap::new(),
            quiet: Vec::new(),
            was_quiet: false,
        }
    }

    pub fn offer(&mut self, n: Notice, ctx: &Ctx) {
        if !ctx.paired || ctx.present || (ctx.muted && n.kind != Kind::Error) {
            return;
        }
        if ctx.quiet && !n.kind.urgent() {
            if self.quiet.len() < MAX_QUIET || self.quiet.iter().any(|q| q.key == n.key) {
                put(&mut self.quiet, n);
            }
            return;
        }
        if let Some(&at) = self.sent.get(&n.key) {
            if ctx.now - at < PER_KEY {
                self.later.insert(n.key.clone(), (at + PER_KEY, n));
                return;
            }
        }
        if self.pending.is_empty() {
            self.flush_at = Some(ctx.now + self.gather);
        }
        put(&mut self.pending, n);
    }

    /// The messages to send now.
    pub fn due(&mut self, ctx: &Ctx) -> Vec<Out> {
        let mut out = Vec::new();
        let ready: Vec<String> = self
            .later
            .iter()
            .filter(|(_, (at, _))| *at <= ctx.now)
            .map(|(k, _)| k.clone())
            .collect();
        for key in ready {
            if let Some((_, n)) = self.later.remove(&key) {
                self.offer(n, ctx);
            }
        }

        if self.was_quiet && !ctx.quiet && !self.quiet.is_empty() {
            let held = std::mem::take(&mut self.quiet);
            if ctx.paired && !ctx.present && !ctx.muted {
                out.push(self.digest("While it was quiet", &held, ctx.now));
            }
        }
        self.was_quiet = ctx.quiet;

        if self.flush_at.is_some_and(|at| at <= ctx.now) {
            self.flush_at = None;
            let mut batch = Vec::new();
            for n in std::mem::take(&mut self.pending) {
                if !ctx.paired || ctx.present || (ctx.muted && n.kind != Kind::Error) {
                    continue;
                }
                if ctx.quiet && !n.kind.urgent() {
                    put(&mut self.quiet, n);
                } else {
                    batch.push(n);
                }
            }
            if batch.len() > BURST {
                out.push(self.digest(&format!("{} updates", batch.len()), &batch, ctx.now));
            } else {
                for n in batch {
                    self.sent.insert(n.key.clone(), ctx.now);
                    out.push(Out {
                        text: n.text,
                        keys: vec![n.key],
                    });
                }
            }
        }
        out
    }

    fn digest(&mut self, title: &str, items: &[Notice], now: i64) -> Out {
        let mut text = format!("{title}:");
        for n in items.iter().take(DIGEST_LINES) {
            text.push_str("\n• ");
            text.push_str(n.text.lines().next().unwrap_or_default());
        }
        if items.len() > DIGEST_LINES {
            text.push_str(&format!("\n… and {} more", items.len() - DIGEST_LINES));
        }
        let keys: Vec<String> = items.iter().map(|n| n.key.clone()).collect();
        for k in &keys {
            self.sent.insert(k.clone(), now);
        }
        Out { text, keys }
    }
}

/// Keep one notice for each key: the newest.
fn put(list: &mut Vec<Notice>, n: Notice) {
    match list.iter_mut().find(|q| q.key == n.key) {
        Some(q) => *q = n,
        None => list.push(n),
    }
}

/// Whether `now` falls in the quiet hours of `settings` (`HH:MM` to
/// `HH:MM` in their time zone, or the host's), across midnight too.
pub fn in_quiet(settings: &ManagerSettings, now: i64) -> bool {
    let (Some(from), Some(to)) = (&settings.quiet_from, &settings.quiet_to) else {
        return false;
    };
    let minutes = |s: &str| {
        deck_proto::tasks::parse_hhmm(s)
            .ok()
            .map(|(h, m)| i32::from(h) * 60 + i32::from(m))
    };
    let (Some(from), Some(to)) = (minutes(from), minutes(to)) else {
        return false;
    };
    let tz = match settings.time_zone.as_deref() {
        Some(name) => TimeZone::get(name).unwrap_or_else(|_| TimeZone::system()),
        None => TimeZone::system(),
    };
    let Ok(ts) = Timestamp::from_second(now) else {
        return false;
    };
    let local = ts.to_zoned(tz);
    let at = i32::from(local.hour()) * 60 + i32::from(local.minute());
    if from <= to {
        (from..to).contains(&at)
    } else {
        at >= from || at < to
    }
}

/// The settings and whether a bot token is stored, read at most every 30
/// seconds: both are files.
#[derive(Default)]
struct Reads {
    read_at: Option<i64>,
    settings: Option<ManagerSettings>,
    token: bool,
}

impl Reads {
    fn ctx(&mut self, tg: &Telegram, now: i64) -> Ctx {
        let deck = tg.deck();
        if self.read_at.is_none_or(|t| now - t >= READ_EVERY) {
            self.settings = Some(deck.settings());
            self.token = deck.token_set();
            self.read_at = Some(now);
        }
        let quiet = self.settings.as_ref().is_some_and(|s| in_quiet(s, now));
        tg.context(now, quiet, self.token)
    }
}

/// The notifier thread: events in, messages out.
pub(crate) fn run(tg: &Telegram, notices: &Notices, gather: i64) {
    let deck = tg.deck();
    let start = now();
    let mut watch = Watch::load(deck);
    let sent = deck.sent_log(start - PER_KEY).unwrap_or_else(|e| {
        deck.log(&format!("notify: {e}"));
        Vec::new()
    });
    let mut policy = Policy::new(gather, sent);
    let mut reads = Reads::default();
    let mut disk_next = start;
    let mut disk_full = false;
    policy.offer(
        Notice {
            kind: Kind::Host,
            key: "host:start".to_owned(),
            text: "deckd started again on the host.".to_owned(),
        },
        &reads.ctx(tg, start),
    );
    while !tg.stopped() {
        let event = match notices.recv_timeout(TICK) {
            Ok(event) => Some(event),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let at = now();
        let ctx = reads.ctx(tg, at);
        if let Some(n) = event.and_then(|e| watch.event(&e)) {
            policy.offer(n, &ctx);
        }
        if at >= disk_next {
            disk_next = at + DISK_EVERY;
            match deck.disk_percent() {
                Ok(percent) => {
                    let full = percent >= DISK_FULL;
                    if full && !disk_full {
                        policy.offer(
                            Notice {
                                kind: Kind::Host,
                                key: "host:disk".to_owned(),
                                text: format!("The host's disk is {percent} % full."),
                            },
                            &ctx,
                        );
                    }
                    disk_full = full;
                }
                Err(e) => deck.log(&format!("notify: cannot read the disk use: {e}")),
            }
        }
        for out in policy.due(&ctx) {
            match tg.notify(&out.text) {
                Ok(()) => {
                    for key in &out.keys {
                        if let Err(e) = deck.put_sent(key, at) {
                            deck.log(&format!("notify: {e}"));
                        }
                    }
                }
                Err(e) => deck.log(&format!("notify: cannot send a message: {e}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use deck_proto::{Priority, Step, StepSpec, StepState, SyncReport};

    use super::*;

    fn ctx(now: i64) -> Ctx {
        Ctx {
            now,
            paired: true,
            present: false,
            muted: false,
            quiet: false,
        }
    }

    fn notice(kind: Kind, key: &str) -> Notice {
        Notice {
            kind,
            key: key.to_owned(),
            text: format!("{key} {kind:?}"),
        }
    }

    fn pane(id: u64, lamp: Lamp) -> PaneInfo {
        PaneInfo {
            id: PaneId::new(id),
            kind: PaneKind::Agent,
            title: "api agent".to_owned(),
            cwd: "/w".to_owned(),
            harness: None,
            model: None,
            workspace: None,
            lamp,
            unseen: false,
            summary: Some("asks to run\u{1b}[2J rm".to_owned()),
            session: None,
            exit: None,
            task: None,
            created: 0,
            voice: false,
        }
    }

    fn task(status: TaskStatus, steps: &[StepStatus]) -> TaskInfo {
        TaskInfo {
            id: TaskId::new(4),
            title: "Fix login".to_owned(),
            spec: String::new(),
            status,
            priority: Priority::Normal,
            labels: Vec::new(),
            repo: None,
            workspace: None,
            scope: Vec::new(),
            steps: steps
                .iter()
                .enumerate()
                .map(|(i, s)| Step {
                    spec: StepSpec {
                        name: format!("step{i}"),
                        harness: "omp".to_owned(),
                        model: None,
                        effort: None,
                        permission: None,
                        mode: Default::default(),
                        readonly: false,
                        gate: Default::default(),
                        prompt: "go".to_owned(),
                        max_minutes: None,
                    },
                    state: StepState {
                        status: *s,
                        ..Default::default()
                    },
                })
                .collect(),
            blocked: None,
            created_by: deck_proto::Actor::You,
            created: 0,
            updated: 0,
            started: None,
            done: None,
            queued: None,
        }
    }

    /// Sends everything due at `now` and answers the texts.
    fn texts(p: &mut Policy, c: &Ctx) -> Vec<String> {
        p.due(c).into_iter().map(|o| o.text).collect()
    }

    #[test]
    fn a_focused_window_in_use_gets_nothing() {
        let mut p = Policy::new(GATHER, []);
        let here = Ctx {
            present: true,
            ..ctx(100)
        };
        p.offer(notice(Kind::Error, "pane:p1"), &here);
        assert!(texts(&mut p, &ctx(200)).is_empty());
        // Gone while a notice waited: it still does not go out.
        p.offer(notice(Kind::NeedsYou, "pane:p2"), &ctx(300));
        assert!(texts(&mut p, &here).is_empty());
        assert!(texts(&mut p, &Ctx { now: 400, ..here }).is_empty());
    }

    #[test]
    fn an_idle_window_gets_the_notice_after_the_gather_window() {
        let mut p = Policy::new(GATHER, []);
        p.offer(notice(Kind::NeedsYou, "pane:p1"), &ctx(100));
        assert!(texts(&mut p, &ctx(105)).is_empty());
        assert_eq!(texts(&mut p, &ctx(110)), ["pane:p1 NeedsYou"]);
        assert!(texts(&mut p, &ctx(111)).is_empty());
        // Nobody paired: nothing to send to.
        p.offer(
            notice(Kind::Error, "pane:p2"),
            &Ctx {
                paired: false,
                ..ctx(200)
            },
        );
        assert!(texts(&mut p, &ctx(300)).is_empty());
    }

    #[test]
    fn quiet_hours_let_only_errors_and_host_trouble_through_then_send_one_digest() {
        let mut p = Policy::new(GATHER, []);
        let q = |now| Ctx {
            quiet: true,
            ..ctx(now)
        };
        assert!(texts(&mut p, &q(90)).is_empty());
        p.offer(notice(Kind::NeedsYou, "pane:p1"), &q(100));
        p.offer(notice(Kind::TaskDone, "task:T-1"), &q(101));
        p.offer(notice(Kind::Error, "pane:p2"), &q(102));
        p.offer(notice(Kind::Host, "host:disk"), &q(103));
        let night = texts(&mut p, &q(200));
        assert_eq!(night, ["pane:p2 Error", "host:disk Host"]);
        assert!(texts(&mut p, &q(3000)).is_empty());
        let morning = texts(&mut p, &ctx(4000));
        assert_eq!(
            morning,
            ["While it was quiet:\n• pane:p1 NeedsYou\n• task:T-1 TaskDone"]
        );
        assert!(texts(&mut p, &ctx(4001)).is_empty());
    }

    #[test]
    fn one_message_for_each_pane_each_minute() {
        let mut p = Policy::new(GATHER, []);
        p.offer(notice(Kind::NeedsYou, "pane:p1"), &ctx(100));
        assert_eq!(texts(&mut p, &ctx(110)).len(), 1);
        p.offer(notice(Kind::YourTurn, "pane:p1"), &ctx(120));
        p.offer(notice(Kind::Error, "pane:p1"), &ctx(130));
        // Another pane is not held back.
        p.offer(notice(Kind::NeedsYou, "pane:p2"), &ctx(130));
        assert_eq!(texts(&mut p, &ctx(140)), ["pane:p2 NeedsYou"]);
        assert!(texts(&mut p, &ctx(169)).is_empty());
        // A minute after its last message, the newest notice of p1 goes.
        p.due(&ctx(170));
        assert_eq!(texts(&mut p, &ctx(180)), ["pane:p1 Error"]);
        // The last send is remembered across a restart.
        let mut again = Policy::new(GATHER, [("pane:p1".to_owned(), 180)]);
        again.offer(notice(Kind::NeedsYou, "pane:p1"), &ctx(200));
        assert!(texts(&mut again, &ctx(230)).is_empty());
        again.due(&ctx(240));
        assert_eq!(texts(&mut again, &ctx(250)), ["pane:p1 NeedsYou"]);
    }

    #[test]
    fn a_burst_becomes_one_digest() {
        let mut p = Policy::new(GATHER, []);
        for i in 0..5 {
            p.offer(
                notice(Kind::StepDone, &format!("task:T-{i}")),
                &ctx(100 + i),
            );
        }
        assert!(p.due(&ctx(109)).is_empty());
        let out = p.due(&ctx(110));
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].text.starts_with("5 updates:\n• task:T-0 StepDone"));
        assert_eq!(out[0].keys.len(), 5);
        // Three or fewer go out one by one.
        let mut p = Policy::new(GATHER, []);
        for i in 1..=3 {
            p.offer(notice(Kind::StepDone, &format!("task:T-{i}")), &ctx(100));
        }
        assert_eq!(texts(&mut p, &ctx(110)).len(), 3);
    }

    #[test]
    fn muted_lets_only_errors_through() {
        let mut p = Policy::new(GATHER, []);
        let m = |now| Ctx {
            muted: true,
            ..ctx(now)
        };
        p.offer(notice(Kind::NeedsYou, "pane:p1"), &m(100));
        p.offer(notice(Kind::Host, "host:disk"), &m(100));
        p.offer(notice(Kind::Error, "pane:p2"), &m(100));
        assert_eq!(texts(&mut p, &m(110)), ["pane:p2 Error"]);
        // Snoozed while a notice waited: it is dropped.
        p.offer(notice(Kind::TaskDone, "task:T-1"), &ctx(200));
        assert!(texts(&mut p, &m(210)).is_empty());
    }

    #[test]
    fn quiet_hours_cross_midnight_in_their_time_zone() {
        let s = ManagerSettings {
            model: None,
            voice: None,
            daily_tokens: 0,
            daily_voice_minutes: 0,
            quiet_from: Some("22:00".to_owned()),
            quiet_to: Some("07:30".to_owned()),
            time_zone: Some("Asia/Kolkata".to_owned()),
        };
        // 2026-01-01 00:00 UTC is 05:30 in Kolkata.
        let midnight_utc = 1_767_225_600;
        assert!(in_quiet(&s, midnight_utc));
        assert!(!in_quiet(&s, midnight_utc + 2 * 3600));
        assert!(in_quiet(&s, midnight_utc + 17 * 3600));
        let no_hours = ManagerSettings {
            quiet_from: None,
            quiet_to: None,
            ..s
        };
        assert!(!in_quiet(&no_hours, midnight_utc));
    }

    #[test]
    fn only_changes_are_news() {
        let mut w = Watch::new(&[pane(1, Lamp::NeedsYou)], &[], true, &[]);
        // The lamp it had at start is not news, nor the same lamp again.
        assert_eq!(w.event(&Event::PaneUpdated(pane(1, Lamp::NeedsYou))), None);
        assert_eq!(w.event(&Event::PaneUpdated(pane(1, Lamp::Working))), None);
        let n = w
            .event(&Event::PaneUpdated(pane(1, Lamp::NeedsYou)))
            .unwrap();
        assert_eq!(n.kind, Kind::NeedsYou);
        assert_eq!(n.key, "pane:p1");
        assert_eq!(n.text, "api agent (p1): needs you\nasks to run[2J rm");
        assert_eq!(
            w.event(&Event::PaneOpened(pane(2, Lamp::Error)))
                .map(|n| n.kind),
            Some(Kind::Error)
        );
        let mut shell = pane(3, Lamp::Error);
        shell.kind = PaneKind::Shell;
        assert_eq!(w.event(&Event::PaneOpened(shell)), None);

        let t = Event::TaskUpdated(Box::new(task(
            TaskStatus::Running,
            &[StepStatus::Running, StepStatus::Pending],
        )));
        assert_eq!(w.event(&t), None);
        let done = Event::TaskUpdated(Box::new(task(
            TaskStatus::Running,
            &[StepStatus::Done, StepStatus::Running],
        )));
        assert_eq!(
            w.event(&done).map(|n| n.text),
            Some("T-4 Fix login: step 1 \"step0\" is done".to_owned())
        );
        assert_eq!(w.event(&done), None);
        let review = Event::TaskUpdated(Box::new(task(
            TaskStatus::Done,
            &[StepStatus::Done, StepStatus::Done],
        )));
        assert_eq!(w.event(&review).map(|n| n.kind), Some(Kind::TaskDone));

        assert_eq!(
            w.event(&Event::QueueChanged {
                order: vec![TaskId::new(5)]
            }),
            None
        );
        let empty = w.event(&Event::QueueChanged { order: Vec::new() });
        assert_eq!(empty.map(|n| n.kind), Some(Kind::QueueEmpty));
        assert_eq!(w.event(&Event::QueueChanged { order: Vec::new() }), None);

        let ws = |badge| WorkspaceInfo {
            id: WorkspaceId::new(2),
            project: deck_proto::ProjectId::new(1),
            laptop_folder: "/Users/me/api".to_owned(),
            host_folder: "/w/api".to_owned(),
            branch: None,
            task: None,
            sync: Some(SyncReport {
                badge,
                pending: 0,
                conflicts: vec!["a.rs".to_owned()],
                message: None,
                at: 0,
            }),
            created: 0,
        };
        let c = w.event(&Event::WorkspaceUpdated(Box::new(ws(SyncBadge::Conflicts))));
        assert_eq!(
            c.map(|n| n.text),
            Some("Sync conflicts in /Users/me/api: 1 file(s).".to_owned())
        );
        assert_eq!(
            w.event(&Event::WorkspaceUpdated(Box::new(ws(SyncBadge::Conflicts)))),
            None
        );
    }

    #[test]
    fn the_observer_passes_on_only_what_can_be_news() {
        let (o, rx) = observer();
        o.observe(&Event::QueueChanged { order: Vec::new() });
        o.observe(&Event::Notice {
            level: deck_proto::NoticeLevel::Info,
            text: "x".to_owned(),
        });
        assert!(matches!(rx.try_recv(), Ok(Event::QueueChanged { .. })));
        assert!(rx.try_recv().is_err());
    }
}
