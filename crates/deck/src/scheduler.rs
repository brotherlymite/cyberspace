//! The scheduler's decisions (SPEC 15.6, 15.7). Pure: the clock and the
//! usage reads come in as values, so tests can use a fake clock.

use deck_proto::{ScheduleKind, UsageReport, UsageWindowInfo};

use crate::schedule::{self, Decision};
use crate::store::SchedRow;

/// A "before reset" schedule reads its harness's usage this long before
/// the planned time.
pub const REFRESH_BEFORE: i64 = 30 * 60;
/// While a "before reset" run goes, the usage is read this often.
pub const RESERVE_EVERY: i64 = 10 * 60;
/// A run that hit a limit retries this long after the window resets.
pub const RETRY_AFTER_RESET: i64 = 5 * 60;

/// What to do with a planned run now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Its time has not come.
    NotYet,
    Start,
    /// The repo lane is busy; try again at the next tick.
    Wait(String),
    Skip(String),
    Missed(String),
}

/// The run of a schedule that is due at `now`: the planned time and
/// whether it is the one-off retry after a limit. The earlier one first.
pub fn due(row: &SchedRow, now: i64) -> Option<(i64, bool)> {
    if row.info.paused {
        return None;
    }
    let retry = row.retry_at.filter(|t| *t <= now).map(|t| (t, true));
    let planned = row.info.next_run.filter(|t| *t <= now).map(|t| (t, false));
    match (retry, planned) {
        (Some(r), Some(p)) => Some(if r.0 <= p.0 { r } else { p }),
        (r, p) => r.or(p),
    }
}

/// Decide a run planned at `planned`. `lane` says why the task cannot
/// start now, when it cannot. A run later than the grace is Missed; a
/// "before reset" run that the usage rules out is Skipped; a busy lane
/// waits inside the grace.
pub fn verdict(
    kind: &ScheduleKind,
    planned: i64,
    grace_minutes: u32,
    now: i64,
    usage: &[UsageReport],
    lane: Option<&str>,
) -> Verdict {
    if planned > now {
        return Verdict::NotYet;
    }
    let late = now - planned;
    if late > i64::from(grace_minutes) * 60 {
        return Verdict::Missed(match lane {
            Some(why) => {
                format!("the repo lane stayed busy past the {grace_minutes} minute grace: {why}")
            }
            None => format!(
                "it was {} minutes late, past the {grace_minutes} minute grace (deckd was not running)",
                late / 60
            ),
        });
    }
    if let Decision::Skip(why) = schedule::decide(kind, usage, now) {
        return Verdict::Skip(why);
    }
    match lane {
        Some(why) => Verdict::Wait(why.to_owned()),
        None => Verdict::Start,
    }
}

/// The time after which the next run is planned, once a run planned at
/// `planned` was handled. A "before reset" schedule runs once for each
/// reset of its window.
pub fn floor_after(kind: &ScheduleKind, planned: i64, usage: &[UsageReport]) -> i64 {
    match kind {
        ScheduleKind::BeforeReset {
            harness, window, ..
        } => schedule::find_window(usage, harness, window, planned)
            .and_then(|w| w.resets_at)
            .unwrap_or(planned),
        ScheduleKind::Once { .. } | ScheduleKind::Repeat { .. } => planned,
    }
}

/// The next planned run: after `now` and after `not_before`.
pub fn next(kind: &ScheduleKind, now: i64, not_before: i64, usage: &[UsageReport]) -> Option<i64> {
    schedule::next_run(kind, now.max(not_before), usage)
}

/// A "before reset" schedule whose run comes within 30 minutes wants a
/// fresh usage read, unless one was made since that window opened.
pub fn refresh_due(
    kind: &ScheduleKind,
    next_run: Option<i64>,
    now: i64,
    read_at: Option<i64>,
) -> bool {
    let ScheduleKind::BeforeReset { .. } = kind else {
        return false;
    };
    let Some(at) = next_run else {
        return false;
    };
    let opens = at - REFRESH_BEFORE;
    now >= opens && now < at && read_at.is_none_or(|r| r < opens)
}

/// While a "before reset" run goes, its usage is read every 10 minutes.
pub fn reserve_read_due(read_at: Option<i64>, now: i64) -> bool {
    read_at.is_none_or(|r| now - r >= RESERVE_EVERY)
}

/// When a run that hit a limit tries again: 5 minutes after its window
/// resets. The window is the schedule's own for "before reset"; for other
/// kinds it is the most used window of the harness that hit the limit.
pub fn retry_time(
    kind: &ScheduleKind,
    limited_harness: Option<&str>,
    usage: &[UsageReport],
    now: i64,
) -> Option<i64> {
    let window: Option<&UsageWindowInfo> = match kind {
        ScheduleKind::BeforeReset {
            harness, window, ..
        } => schedule::find_window(usage, harness, window, now),
        ScheduleKind::Once { .. } | ScheduleKind::Repeat { .. } => {
            let harness = limited_harness?;
            usage
                .iter()
                .filter(|r| r.harness == harness)
                .flat_map(|r| &r.windows)
                .filter(|w| w.resets_at.is_some_and(|t| t > now))
                .min_by_key(|w| (w.remaining_percent.unwrap_or(0), w.resets_at))
        }
    };
    window?
        .resets_at
        .filter(|t| *t > now)
        .map(|t| t + RETRY_AFTER_RESET)
}

#[cfg(test)]
mod tests {
    use deck_proto::{ScheduleId, ScheduleInfo, TaskId};

    use super::*;

    const NOW: i64 = 1_797_000_000;

    fn before_reset(min: u8) -> ScheduleKind {
        ScheduleKind::BeforeReset {
            harness: "h".into(),
            window: "7 day".into(),
            hours_before: 8,
            min_percent: min,
            reserve_percent: 5,
            when_unknown_run: false,
        }
    }

    fn usage(left: u8, resets_at: i64) -> Vec<UsageReport> {
        vec![UsageReport {
            harness: "h".into(),
            read_at: NOW,
            windows: vec![UsageWindowInfo {
                name: "Claude 7 Day".into(),
                account: None,
                remaining_percent: Some(left),
                resets_at: Some(resets_at),
            }],
            accounts_without_usage: Vec::new(),
            error: None,
            state: None,
        }]
    }

    fn row(next_run: Option<i64>, retry_at: Option<i64>) -> SchedRow {
        SchedRow {
            info: ScheduleInfo {
                id: ScheduleId::new(1),
                task: TaskId::new(1),
                kind: ScheduleKind::Once { at: NOW },
                grace_minutes: 60,
                retry_after_reset: true,
                paused: false,
                next_run,
                last: None,
                created: 0,
            },
            not_before: 0,
            retry_at,
            active_run: None,
        }
    }

    #[test]
    fn a_run_later_than_the_grace_is_missed() {
        let once = ScheduleKind::Once { at: NOW };
        assert_eq!(verdict(&once, NOW, 60, NOW - 1, &[], None), Verdict::NotYet);
        assert_eq!(
            verdict(&once, NOW, 60, NOW + 3599, &[], None),
            Verdict::Start
        );
        let Verdict::Missed(why) = verdict(&once, NOW, 60, NOW + 3601, &[], None) else {
            panic!("want missed");
        };
        assert!(why.contains("60 minutes late"), "{why}");
    }

    #[test]
    fn a_busy_lane_waits_inside_the_grace_then_misses() {
        let once = ScheduleKind::Once { at: NOW };
        let busy = Some("T-2 runs on the same repo");
        assert_eq!(
            verdict(&once, NOW, 10, NOW + 60, &[], busy),
            Verdict::Wait("T-2 runs on the same repo".into())
        );
        let Verdict::Missed(why) = verdict(&once, NOW, 10, NOW + 601, &[], busy) else {
            panic!("want missed");
        };
        assert!(why.contains("T-2"), "{why}");
    }

    #[test]
    fn before_reset_skips_below_the_least_percent() {
        let reset = NOW + 4 * 3600;
        let kind = before_reset(20);
        let Verdict::Skip(why) = verdict(&kind, NOW, 60, NOW, &usage(6, reset), None) else {
            panic!("want skip");
        };
        assert!(why.contains('6'), "the numbers are in the reason: {why}");
        assert_eq!(
            verdict(&kind, NOW, 60, NOW, &usage(40, reset), None),
            Verdict::Start
        );
        let Verdict::Skip(_) = verdict(&kind, NOW, 60, NOW, &[], None) else {
            panic!("unknown usage does not run");
        };
        // One run for each reset: the next is planned after the reset.
        assert_eq!(floor_after(&kind, NOW, &usage(40, reset)), reset);
        assert_eq!(floor_after(&ScheduleKind::Once { at: NOW }, NOW, &[]), NOW);
    }

    #[test]
    fn a_limit_retries_five_minutes_after_the_reset() {
        let reset = NOW + 3600;
        let retry = retry_time(&before_reset(20), None, &usage(0, reset), NOW).unwrap();
        assert_eq!(retry, reset + RETRY_AFTER_RESET);
        let once = ScheduleKind::Once { at: NOW - 100 };
        assert_eq!(
            retry_time(&once, Some("h"), &usage(0, reset), NOW),
            Some(reset + RETRY_AFTER_RESET)
        );
        assert_eq!(
            retry_time(&once, Some("other"), &usage(0, reset), NOW),
            None
        );
        assert_eq!(retry_time(&once, Some("h"), &usage(0, NOW - 5), NOW), None);

        let r = row(None, Some(retry));
        assert_eq!(due(&r, retry - 1), None);
        assert_eq!(due(&r, retry), Some((retry, true)));
        assert_eq!(verdict(&once, retry, 60, retry, &[], None), Verdict::Start);
        let mut paused = r.clone();
        paused.info.paused = true;
        assert_eq!(due(&paused, retry + 10), None);
        assert_eq!(
            due(&row(Some(NOW), Some(NOW + 5)), NOW + 10),
            Some((NOW, false)),
            "the earlier run first"
        );
    }

    #[test]
    fn usage_is_read_30_minutes_before_a_run_and_every_10_minutes_during_it() {
        let kind = before_reset(20);
        let at = NOW + 3600;
        assert!(!refresh_due(&kind, Some(at), at - 31 * 60, None));
        assert!(refresh_due(
            &kind,
            Some(at),
            at - 29 * 60,
            Some(at - 40 * 60)
        ));
        assert!(!refresh_due(
            &kind,
            Some(at),
            at - 29 * 60,
            Some(at - 29 * 60)
        ));
        assert!(!refresh_due(
            &ScheduleKind::Once { at },
            Some(at),
            at - 60,
            None
        ));
        assert!(reserve_read_due(Some(NOW - 600), NOW));
        assert!(!reserve_read_due(Some(NOW - 599), NOW));
    }
}
