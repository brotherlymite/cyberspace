//! What happened lately, for the `recent_events` tool: deckd's events as
//! short lines with their time. Only changes count: a lamp that turned, a
//! task that moved, a sync badge that changed.

use std::collections::{BTreeMap, VecDeque};

use deck_proto::text::clean_line;
use deck_proto::{Event, Lamp, PaneId, SyncBadge, TaskId, TaskStatus, WorkspaceId};

use crate::paths::now;

/// Lines kept.
const KEEP: usize = 400;

#[derive(Default)]
pub struct Recent {
    lines: VecDeque<(i64, String)>,
    lamps: BTreeMap<PaneId, Lamp>,
    statuses: BTreeMap<TaskId, TaskStatus>,
    badges: BTreeMap<WorkspaceId, SyncBadge>,
}

impl Recent {
    pub fn observe(&mut self, event: &Event) {
        if let Some(line) = self.line(event) {
            if self.lines.len() == KEEP {
                self.lines.pop_front();
            }
            self.lines.push_back((now(), line));
        }
    }

    /// Lines at or after `at`, oldest first.
    pub fn since(&self, at: i64) -> Vec<(i64, String)> {
        self.lines
            .iter()
            .filter(|(t, _)| *t >= at)
            .cloned()
            .collect()
    }

    fn line(&mut self, event: &Event) -> Option<String> {
        let title = |t: &str| clean_line(t, 60);
        match event {
            Event::PaneOpened(p) => {
                self.lamps.insert(p.id.clone(), p.lamp);
                Some(format!("pane {} opened: {}", p.id, title(&p.title)))
            }
            Event::PaneUpdated(p) => {
                let before = self.lamps.insert(p.id.clone(), p.lamp);
                if before == Some(p.lamp) {
                    return None;
                }
                let mut line =
                    format!("pane {} ({}): {}", p.id, title(&p.title), lamp_name(p.lamp));
                if p.lamp.wants_you() {
                    if let Some(s) = &p.summary {
                        line.push_str(&format!(": {}", clean_line(s, 120)));
                    }
                }
                Some(line)
            }
            Event::PaneRemoved { pane } => {
                self.lamps.remove(pane);
                Some(format!("pane {pane} closed"))
            }
            Event::TaskUpdated(t) => {
                let before = self.statuses.insert(t.id.clone(), t.status);
                if before == Some(t.status) {
                    return None;
                }
                let to = crate::tasks::status_name(t.status);
                let mut line = match before {
                    Some(from) => format!(
                        "{} ({}) moved from {} to {to}",
                        t.id,
                        title(&t.title),
                        crate::tasks::status_name(from)
                    ),
                    None => format!("{} ({}) is {to}", t.id, title(&t.title)),
                };
                if let Some(why) = &t.blocked {
                    line.push_str(&format!(": {}", clean_line(why, 120)));
                }
                Some(line)
            }
            Event::TaskRemoved { task } => {
                self.statuses.remove(task);
                Some(format!("{task} went to the archive"))
            }
            Event::QueueChanged { order } => Some(if order.is_empty() {
                "the queue is empty".to_owned()
            } else {
                let ids: Vec<&str> = order.iter().map(TaskId::as_str).collect();
                format!("the queue is {}", ids.join(", "))
            }),
            Event::ScheduleUpdated(s) => {
                let run = s.last.as_ref()?;
                Some(format!(
                    "schedule {} of {}: last run {}{}",
                    s.id,
                    s.task,
                    wire(&run.outcome),
                    run.reason
                        .as_deref()
                        .map(|r| format!(" ({})", clean_line(r, 100)))
                        .unwrap_or_default()
                ))
            }
            Event::ScheduleRemoved { schedule } => Some(format!("schedule {schedule} deleted")),
            Event::WorkspaceUpdated(w) => {
                let badge = w.sync.as_ref()?.badge;
                let before = self.badges.insert(w.id.clone(), badge);
                (before != Some(badge))
                    .then(|| format!("workspace {} sync: {}", w.id, badge_name(badge)))
            }
            Event::WorkspaceRemoved { workspace } => {
                self.badges.remove(workspace);
                Some(format!("workspace {workspace} removed"))
            }
            Event::Notice { text, .. } => Some(format!("notice: {}", clean_line(text, 160))),
            Event::PendingUpdated(p) => Some(format!(
                "approval {}: {}",
                wire(&p.state),
                clean_line(&p.summary, 100)
            )),
            Event::ProjectUpdated(p) => Some(format!("project {} is {}", p.id, wire(&p.stage))),
            Event::ProjectRemoved { project } => Some(format!("project {project} removed")),
            Event::UsageUpdated(_)
            | Event::ManagerMessage(_)
            | Event::ManagerStatus(_)
            | Event::VoiceCaption(_)
            | Event::TelegramStatus(_)
            | Event::ManagerLogin(_)
            | Event::PaneVoice(_)
            | Event::PaneVoiceRequest { .. }
            | Event::PaneSignIn { .. }
            | Event::PaneVoiceOffer { .. }
            | Event::PaneVoiceHangup { .. }
            | Event::PaneVoiceDeclined { .. } => None,
        }
    }
}

/// An enum's name on the wire: `finished`, `waiting`, `ready`.
fn wire<T: serde::Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => s,
        _ => String::new(),
    }
}

pub fn lamp_name(l: Lamp) -> &'static str {
    match l {
        Lamp::Working => "working",
        Lamp::NeedsYou => "needs you",
        Lamp::YourTurn => "your turn",
        Lamp::Idle => "idle",
        Lamp::Limit => "at a limit",
        Lamp::Error => "in error",
        Lamp::Ended => "ended",
        Lamp::Running => "running",
    }
}

pub fn badge_name(b: SyncBadge) -> &'static str {
    match b {
        SyncBadge::Synced => "synced",
        SyncBadge::Syncing => "syncing",
        SyncBadge::Offline => "offline",
        SyncBadge::Conflicts => "conflicts",
        SyncBadge::Paused => "paused",
        SyncBadge::Halted => "halted",
        SyncBadge::OtherHost => "other host",
        SyncBadge::Error => "error",
    }
}

#[cfg(test)]
mod tests {
    use deck_proto::{PaneInfo, PaneKind, Priority, TaskInfo};

    use super::*;

    fn pane(lamp: Lamp) -> Event {
        Event::PaneUpdated(PaneInfo {
            id: PaneId::new(3),
            kind: PaneKind::Agent,
            title: "T-1 login\x1b[2J".into(),
            cwd: "/w".into(),
            harness: Some("omp".into()),
            model: None,
            workspace: None,
            lamp,
            unseen: true,
            summary: Some("Which port?".into()),
            session: None,
            exit: None,
            task: None,
            created: 0,
            voice: false,
        })
    }

    fn task(status: TaskStatus) -> Event {
        Event::TaskUpdated(Box::new(TaskInfo {
            id: TaskId::new(7),
            title: "Rate limits".into(),
            spec: String::new(),
            status,
            priority: Priority::Normal,
            labels: vec![],
            repo: None,
            workspace: None,
            scope: vec![],
            steps: vec![],
            blocked: None,
            created_by: deck_proto::Actor::You,
            created: 0,
            updated: 0,
            started: None,
            done: None,
            queued: None,
        }))
    }

    #[test]
    fn only_changes_are_kept_with_ids_as_they_are() {
        let mut r = Recent::default();
        r.observe(&pane(Lamp::Working));
        r.observe(&pane(Lamp::Working));
        r.observe(&pane(Lamp::NeedsYou));
        r.observe(&task(TaskStatus::Ready));
        r.observe(&task(TaskStatus::Ready));
        r.observe(&task(TaskStatus::Review));
        let lines: Vec<String> = r.since(0).into_iter().map(|(_, l)| l).collect();
        assert_eq!(
            lines,
            [
                "pane p3 (T-1 login[2J): working",
                "pane p3 (T-1 login[2J): needs you: Which port?",
                "T-7 (Rate limits) is ready",
                "T-7 (Rate limits) moved from ready to review",
            ]
        );
        assert!(r.since(now() + 60).is_empty());
    }
}
