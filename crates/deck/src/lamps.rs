//! The state engine's rules (SPEC 11.4), kept pure so they are easy to test.

use deck_proto::{Lamp, PaneKind, StateReport};

use crate::store::PaneRow;

/// What the process of a pane is doing, as tmux sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Process {
    Running,
    /// The process ended. `exit` is its code; `None` when a signal ended it.
    Exited {
        exit: Option<i32>,
    },
    /// The tmux session is gone (a reboot, or someone killed it).
    Gone,
}

/// The lamp a pane gets when it opens.
pub fn first_lamp(kind: PaneKind) -> Lamp {
    match kind {
        PaneKind::Agent => Lamp::Idle,
        PaneKind::Shell => Lamp::Running,
    }
}

/// Set the lamp. A lamp that turns on and asks for you marks the pane
/// unseen. True when the lamp changed.
fn set_lamp(row: &mut PaneRow, lamp: Lamp) -> bool {
    if row.info.lamp == lamp {
        return false;
    }
    row.info.lamp = lamp;
    if lamp.wants_you() {
        row.info.unseen = true;
    }
    true
}

/// Apply the process state. True when something changed: a pane whose
/// process ends is always marked ended.
pub fn apply_process(row: &mut PaneRow, process: &Process) -> bool {
    if row.ended || *process == Process::Running {
        return false;
    }
    row.ended = true;
    match process {
        Process::Exited { exit } => {
            row.info.exit = *exit;
            set_lamp(
                row,
                if *exit == Some(0) {
                    Lamp::Ended
                } else {
                    Lamp::Error
                },
            );
        }
        Process::Gone | Process::Running => {
            set_lamp(row, Lamp::Ended);
        }
    }
    true
}

/// Apply a hook's report, already sanitized. True when something changed.
/// A report never brings back a pane whose process ended.
pub fn apply_report(row: &mut PaneRow, report: &StateReport) -> bool {
    let before = row.clone();
    if let Some(s) = &report.session {
        row.info.session = Some(s.clone());
    }
    if let Some(s) = &report.summary {
        row.info.summary = Some(s.clone());
    }
    if let Some(lamp) = report.event.lamp() {
        row.hook_lamp = Some(lamp);
        if !row.ended {
            set_lamp(row, lamp);
        }
    }
    row.state_time = row.state_time.max(report.time);
    *row != before
}

/// Apply what the screen rules found on an agent's screen. True when the
/// lamp changed.
///
/// - With hooks, screen rules only add `NeedsYou`, which hooks cannot see
///   (a trust dialog, say). When no rule says so, the lamp goes back to the
///   last hook report.
/// - Without hooks, the rules decide. `Idle` right after `Working` means the
///   agent finished its turn, so it becomes `YourTurn`, which stays until
///   the agent works again.
pub fn apply_screen(row: &mut PaneRow, has_hooks: bool, found: Option<Lamp>) -> bool {
    if row.ended || row.info.kind != PaneKind::Agent {
        return false;
    }
    let current = row.info.lamp;
    let next = if has_hooks {
        if found == Some(Lamp::NeedsYou) {
            Lamp::NeedsYou
        } else {
            row.hook_lamp.unwrap_or(Lamp::Idle)
        }
    } else {
        match (current, found) {
            (_, None) => current,
            (Lamp::Working, Some(Lamp::Idle)) | (Lamp::YourTurn, Some(Lamp::Idle)) => {
                Lamp::YourTurn
            }
            (_, Some(lamp)) => lamp,
        }
    };
    set_lamp(row, next)
}

#[cfg(test)]
mod tests {
    use deck_proto::{PaneId, PaneInfo, StateEvent};

    use super::*;

    fn agent() -> PaneRow {
        PaneRow {
            tmux_boot: None,
            info: PaneInfo {
                id: PaneId::new(1),
                kind: PaneKind::Agent,
                title: "t".into(),
                cwd: "/tmp".into(),
                harness: None,
                model: None,
                workspace: None,
                lamp: Lamp::Idle,
                unseen: false,
                summary: None,
                session: None,
                exit: None,
                task: None,
                created: 0,
                voice: false,
            },
            hook_lamp: None,
            state_time: 0,
            ended: false,
        }
    }

    fn report(event: StateEvent, time: i64) -> StateReport {
        StateReport {
            pane: PaneId::new(1),
            event,
            session: None,
            summary: None,
            time,
        }
    }

    #[test]
    fn exits_set_ended_or_error_once() {
        let mut r = agent();
        assert!(!apply_process(&mut r, &Process::Running));
        assert!(apply_process(&mut r, &Process::Exited { exit: Some(0) }));
        assert_eq!(
            (r.info.lamp, r.info.exit, r.info.unseen),
            (Lamp::Ended, Some(0), false)
        );
        assert!(
            !apply_process(&mut r, &Process::Gone),
            "only the first end counts"
        );

        let mut r = agent();
        assert!(apply_process(&mut r, &Process::Exited { exit: Some(2) }));
        assert_eq!(
            (r.info.lamp, r.info.exit, r.info.unseen),
            (Lamp::Error, Some(2), true)
        );

        let mut r = agent();
        assert!(apply_process(&mut r, &Process::Exited { exit: None }));
        assert_eq!(r.info.lamp, Lamp::Error);

        let mut r = agent();
        assert!(apply_process(&mut r, &Process::Gone));
        assert_eq!((r.info.lamp, r.info.exit), (Lamp::Ended, None));
    }

    #[test]
    fn reports_set_the_lamp_but_not_after_the_end() {
        let mut r = agent();
        let mut turn = report(StateEvent::Turn, 10);
        turn.session = Some("abc".into());
        turn.summary = Some("Done.".into());
        assert!(apply_report(&mut r, &turn));
        assert_eq!(r.info.lamp, Lamp::YourTurn);
        assert!(r.info.unseen);
        assert_eq!(
            (r.info.session.as_deref(), r.info.summary.as_deref()),
            (Some("abc"), Some("Done."))
        );
        assert_eq!(r.state_time, 10);

        r.info.unseen = false;
        assert!(
            !apply_report(&mut r, &report(StateEvent::Session, 10)),
            "no lamp, nothing new"
        );
        assert!(apply_report(&mut r, &report(StateEvent::Working, 11)));
        assert!(!r.info.unseen, "working does not ask for you");

        apply_process(&mut r, &Process::Exited { exit: Some(0) });
        apply_report(&mut r, &report(StateEvent::Needs, 12));
        assert_eq!(r.info.lamp, Lamp::Ended);
        assert_eq!(r.hook_lamp, Some(Lamp::NeedsYou));
    }

    #[test]
    fn screen_rules_with_hooks_only_add_needs_you() {
        let mut r = agent();
        apply_report(&mut r, &report(StateEvent::Working, 1));
        assert!(!apply_screen(&mut r, true, Some(Lamp::Idle)));
        assert_eq!(r.info.lamp, Lamp::Working);
        assert!(apply_screen(&mut r, true, Some(Lamp::NeedsYou)));
        assert_eq!(r.info.lamp, Lamp::NeedsYou);
        assert!(r.info.unseen);
        assert!(apply_screen(&mut r, true, None));
        assert_eq!(r.info.lamp, Lamp::Working, "back to the last hook lamp");
    }

    #[test]
    fn screen_rules_without_hooks_decide() {
        let mut r = agent();
        assert!(!apply_screen(&mut r, false, Some(Lamp::Idle)));
        assert!(apply_screen(&mut r, false, Some(Lamp::Working)));
        assert!(!r.info.unseen);
        assert!(apply_screen(&mut r, false, Some(Lamp::Idle)));
        assert_eq!(r.info.lamp, Lamp::YourTurn);
        assert!(r.info.unseen);
        r.info.unseen = false;
        assert!(
            !apply_screen(&mut r, false, Some(Lamp::Idle)),
            "your turn stays"
        );
        assert!(!apply_screen(&mut r, false, None));
        assert!(apply_screen(&mut r, false, Some(Lamp::NeedsYou)));
        assert!(apply_screen(&mut r, false, Some(Lamp::Idle)));
        assert_eq!(
            r.info.lamp,
            Lamp::Idle,
            "idle after a prompt is not a finished turn"
        );
    }

    #[test]
    fn screens_never_touch_shells_or_ended_panes() {
        let mut r = agent();
        r.info.kind = PaneKind::Shell;
        r.info.lamp = Lamp::Running;
        assert!(!apply_screen(&mut r, false, Some(Lamp::NeedsYou)));
        let mut r = agent();
        apply_process(&mut r, &Process::Gone);
        assert!(!apply_screen(&mut r, false, Some(Lamp::NeedsYou)));
        assert_eq!(r.info.lamp, Lamp::Ended);
    }
}
