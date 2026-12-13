//! When schedules run (SPEC 15.6, 15.7). Pure functions: the only I/O is
//! the time zone database, read through jiff.

use deck_proto::tasks::{ScheduleKind, UsageReport, UsageWindowInfo, Weekday, parse_hhmm};
use deck_proto::text;
use jiff::civil::{self, Date};
use jiff::tz::TimeZone;
use jiff::{Timestamp, Zoned};

/// Whether a run may start now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Run,
    /// Mark the run Skipped with this reason.
    Skip(String),
}

/// Checks that an IANA time zone such as `Europe/Berlin` exists in the
/// time zone database.
pub fn check_time_zone(name: &str) -> Result<(), String> {
    TimeZone::get(name)
        .map(|_| ())
        .map_err(|_| format!("unknown time zone {:?}", text::clean_line(name, 64)))
}

/// The next planned start strictly after `after`, in Unix seconds.
///
/// - `Once`: its time, while that is still ahead.
/// - `Repeat`: the next listed day at `time` in the schedule's zone. A time
///   that a clock change skips runs that much later (02:30 becomes 03:30 on
///   the spring-forward night); a time that happens twice runs the first
///   time only.
/// - `BeforeReset`: `hours_before` before the matching usage window
///   ([`find_window`]) resets, or `after + 1` (now) when that start is past
///   but the reset is still ahead. None when no window matches or its reset
///   time is unknown.
pub fn next_run(kind: &ScheduleKind, after: i64, usage: &[UsageReport]) -> Option<i64> {
    match kind {
        ScheduleKind::Once { at } => (*at > after).then_some(*at),
        ScheduleKind::Repeat {
            days,
            time,
            time_zone,
        } => next_repeat(days, time, time_zone, after),
        ScheduleKind::BeforeReset {
            harness,
            window,
            hours_before,
            ..
        } => {
            let resets_at = find_window(usage, harness, window, after)?.resets_at?;
            let start = resets_at - i64::from(*hours_before) * 3600;
            Some(start.max(after + 1))
        }
    }
}

fn next_repeat(days: &[Weekday], time: &str, zone: &str, after: i64) -> Option<i64> {
    let (hour, minute) = parse_hhmm(time).ok()?;
    let (hour, minute) = (i8::try_from(hour).ok()?, i8::try_from(minute).ok()?);
    let tz = TimeZone::get(zone).ok()?;
    let after_ts = Timestamp::from_second(after).ok()?;
    let mut date: Date = Zoned::new(after_ts, tz.clone()).date();
    // Today, then each day up to the same weekday a week on.
    for _ in 0..8 {
        if days.iter().any(|d| same_day(*d, date.weekday())) {
            let start = date.at(hour, minute, 0, 0).to_zoned(tz.clone()).ok()?;
            let start = start.timestamp().as_second();
            if start > after {
                return Some(start);
            }
        }
        date = date.tomorrow().ok()?;
    }
    None
}

fn same_day(day: Weekday, civil_day: civil::Weekday) -> bool {
    let want = match day {
        Weekday::Mon => civil::Weekday::Monday,
        Weekday::Tue => civil::Weekday::Tuesday,
        Weekday::Wed => civil::Weekday::Wednesday,
        Weekday::Thu => civil::Weekday::Thursday,
        Weekday::Fri => civil::Weekday::Friday,
        Weekday::Sat => civil::Weekday::Saturday,
        Weekday::Sun => civil::Weekday::Sunday,
    };
    want == civil_day
}

/// The usage window of `harness` that `window` names: its name, or its
/// account and name (`anthropic · you@example.com · Claude 7 Day`), holds
/// `window`, ignoring case. A harness signed in to several accounts has a
/// window of each name for each account. Of the windows that match, the
/// one that resets first wins, because its quota is the first to be lost;
/// the harness, not the deck, picks the account a run uses. A window
/// whose reset is at or before `after` is out of date and left out; one
/// with no reset time comes last.
pub fn find_window<'a>(
    usage: &'a [UsageReport],
    harness: &str,
    window: &str,
    after: i64,
) -> Option<&'a UsageWindowInfo> {
    let needle = window.trim().to_lowercase();
    usage
        .iter()
        .filter(|r| r.harness == harness)
        .flat_map(|r| &r.windows)
        .filter(|w| w.resets_at.is_none_or(|t| t > after))
        .filter(|w| match &w.account {
            Some(a) => format!("{a} · {}", w.name).to_lowercase().contains(&needle),
            None => w.name.to_lowercase().contains(&needle),
        })
        .min_by_key(|w| (w.resets_at.is_none(), w.resets_at))
}

/// Whether a run may start at `now`, given a fresh usage read. Only
/// `BeforeReset` looks at usage: it skips when less than `min_percent` is
/// left, or when the share left is unknown and `when_unknown_run` is off.
/// The reason names the window but not its account, which may be an email.
pub fn decide(kind: &ScheduleKind, usage: &[UsageReport], now: i64) -> Decision {
    let ScheduleKind::BeforeReset {
        harness,
        window,
        min_percent,
        when_unknown_run,
        ..
    } = kind
    else {
        return Decision::Run;
    };
    let found = find_window(usage, harness, window, now)
        .and_then(|w| w.remaining_percent.map(|left| (w, left)));
    match found {
        Some((_, left)) if left >= *min_percent => Decision::Run,
        Some((w, left)) => Decision::Skip(format!(
            "{harness} had {left} % of {} left, below your {min_percent} %",
            w.name
        )),
        None if *when_unknown_run => Decision::Run,
        None => Decision::Skip(unknown_reason(usage, harness, window)),
    }
}

/// During a `BeforeReset` run, at `now`: the reason to stop when the share
/// left has fallen to `reserve_percent`. None while it is above, or
/// unknown.
pub fn reserve_hit(kind: &ScheduleKind, usage: &[UsageReport], now: i64) -> Option<String> {
    let ScheduleKind::BeforeReset {
        harness,
        window,
        reserve_percent,
        ..
    } = kind
    else {
        return None;
    };
    let w = find_window(usage, harness, window, now)?;
    let left = w.remaining_percent?;
    (left <= *reserve_percent).then(|| {
        format!(
            "stopped to keep your reserve: {harness} has {left} % of {} left, your reserve is {reserve_percent} %",
            w.name
        )
    })
}

fn unknown_reason(usage: &[UsageReport], harness: &str, window: &str) -> String {
    let error = usage
        .iter()
        .filter(|r| r.harness == harness)
        .find_map(|r| r.error.as_deref());
    match error {
        Some(e) => format!(
            "the usage of {harness} cannot be read ({}), and you did not allow runs when it is unknown",
            text::clean_line(e, 200)
        ),
        None => format!(
            "the share left of {harness}'s {:?} window is unknown, and you did not allow runs when it is unknown",
            text::clean_line(window, 64)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Unix seconds for an RFC 3339 time.
    fn at(s: &str) -> i64 {
        s.parse::<Timestamp>().unwrap().as_second()
    }

    fn repeat(days: &[Weekday], time: &str, zone: &str) -> ScheduleKind {
        ScheduleKind::Repeat {
            days: days.to_vec(),
            time: time.into(),
            time_zone: zone.into(),
        }
    }

    fn before_reset(window: &str, min: u8, reserve: u8, when_unknown_run: bool) -> ScheduleKind {
        ScheduleKind::BeforeReset {
            harness: "agy".into(),
            window: window.into(),
            hours_before: 8,
            min_percent: min,
            reserve_percent: reserve,
            when_unknown_run,
        }
    }

    fn window(name: &str, left: Option<u8>, resets_at: Option<i64>) -> UsageWindowInfo {
        UsageWindowInfo {
            name: name.into(),
            account: None,
            remaining_percent: left,
            resets_at,
        }
    }

    fn report(harness: &str, windows: Vec<UsageWindowInfo>) -> UsageReport {
        UsageReport {
            harness: harness.into(),
            read_at: 0,
            windows,
            accounts_without_usage: Vec::new(),
            error: None,
            state: None,
        }
    }

    #[test]
    fn once_runs_only_while_its_time_is_ahead() {
        let kind = ScheduleKind::Once { at: 1_000 };
        assert_eq!(next_run(&kind, 999, &[]), Some(1_000));
        assert_eq!(next_run(&kind, 1_000, &[]), None);
        assert_eq!(next_run(&kind, 5_000, &[]), None);
    }

    #[test]
    fn repeat_picks_the_next_listed_day() {
        let kind = repeat(&[Weekday::Mon, Weekday::Thu], "09:00", "UTC");
        // 2026-12-06 is a Sunday.
        assert_eq!(
            next_run(&kind, at("2026-12-06T12:00:00Z"), &[]),
            Some(at("2026-12-07T09:00:00Z"))
        );
        // Earlier the same day: today.
        assert_eq!(
            next_run(&kind, at("2026-12-07T08:59:00Z"), &[]),
            Some(at("2026-12-07T09:00:00Z"))
        );
        // Exactly at the start: strictly after, so Thursday.
        assert_eq!(
            next_run(&kind, at("2026-12-07T09:00:00Z"), &[]),
            Some(at("2026-12-10T09:00:00Z"))
        );
        // After Thursday's run: Monday, across the week end.
        assert_eq!(
            next_run(&kind, at("2026-12-10T09:00:00Z"), &[]),
            Some(at("2026-12-14T09:00:00Z"))
        );
    }

    #[test]
    fn a_single_day_whose_time_has_passed_runs_a_week_later() {
        let kind = repeat(&[Weekday::Wed], "07:30", "UTC");
        // 2026-12-09 is a Wednesday.
        assert_eq!(
            next_run(&kind, at("2026-12-09T10:00:00Z"), &[]),
            Some(at("2026-12-16T07:30:00Z"))
        );
    }

    #[test]
    fn repeat_uses_the_local_day_of_its_zone() {
        // 23:30 UTC on Sunday is already Monday in Tokyo.
        let kind = repeat(&[Weekday::Mon], "09:00", "Asia/Tokyo");
        assert_eq!(
            next_run(&kind, at("2026-12-06T23:30:00Z"), &[]),
            Some(at("2026-12-07T09:00:00+09:00"))
        );
    }

    #[test]
    fn weekdays_keep_their_local_time_across_a_clock_change() {
        let kind = repeat(
            &[
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri,
            ],
            "07:00",
            "Europe/Berlin",
        );
        // Friday 2026-03-27 07:00 CET, then Monday 2026-03-30 07:00 CEST:
        // across the week end and the spring-forward night.
        let friday = at("2026-03-27T07:00:00+01:00");
        assert_eq!(next_run(&kind, friday - 60, &[]), Some(friday));
        assert_eq!(
            next_run(&kind, friday, &[]),
            Some(at("2026-03-30T07:00:00+02:00"))
        );
    }

    #[test]
    fn a_time_skipped_by_spring_forward_runs_that_much_later() {
        // On 2026-03-29 Berlin's clocks jump from 02:00 to 03:00.
        let kind = repeat(&[Weekday::Sun], "02:30", "Europe/Berlin");
        let got = next_run(&kind, at("2026-03-28T12:00:00Z"), &[]).unwrap();
        assert_eq!(got, at("2026-03-29T03:30:00+02:00"));
        assert_eq!(got, at("2026-03-29T01:30:00Z"));
        // The week after, 02:30 exists again.
        assert_eq!(
            next_run(&kind, got, &[]),
            Some(at("2026-04-05T02:30:00+02:00"))
        );
    }

    #[test]
    fn a_time_repeated_by_fall_back_runs_once() {
        // On 2026-10-25 Berlin's clocks go from 03:00 back to 02:00, so
        // 02:30 happens twice: at 00:30 UTC and at 01:30 UTC.
        let kind = repeat(&[Weekday::Sun], "02:30", "Europe/Berlin");
        let first = next_run(&kind, at("2026-10-24T12:00:00Z"), &[]).unwrap();
        assert_eq!(first, at("2026-10-25T02:30:00+02:00"));
        // Not again at the second 02:30 (01:30 UTC): next Sunday.
        assert_eq!(
            next_run(&kind, first, &[]),
            Some(at("2026-11-01T02:30:00+01:00"))
        );
    }

    #[test]
    fn bad_time_zones_are_refused() {
        assert!(check_time_zone("Europe/Berlin").is_ok());
        assert!(check_time_zone("UTC").is_ok());
        for bad in ["Mars/Olympus", "", "Europe/Berlin/x", "../../etc/passwd"] {
            let err = check_time_zone(bad).unwrap_err();
            assert!(err.contains("unknown time zone"), "{bad}: {err}");
        }
        let kind = repeat(&[Weekday::Mon], "09:00", "Mars/Olympus");
        assert_eq!(next_run(&kind, 0, &[]), None);
    }

    #[test]
    fn before_reset_starts_hours_before_the_reset() {
        let reset = at("2026-12-14T09:00:00Z");
        let usage = [report(
            "agy",
            vec![window("Gemini Pro, weekly", Some(40), Some(reset))],
        )];
        let kind = before_reset("weekly", 20, 5, false);
        let start = reset - 8 * 3600;
        assert_eq!(next_run(&kind, start - 100, &usage), Some(start));
        // Inside the last 8 hours: now.
        assert_eq!(next_run(&kind, start + 50, &usage), Some(start + 51));
        assert_eq!(next_run(&kind, reset - 1, &usage), Some(reset));
        // At or past the reset, the window is over until usage is read again.
        assert_eq!(next_run(&kind, reset, &usage), None);
        // No such window, another harness, or no reset time.
        assert_eq!(
            next_run(&before_reset("daily", 20, 5, false), 0, &usage),
            None
        );
        let other = [report("omp", vec![window("weekly", Some(40), Some(reset))])];
        assert_eq!(next_run(&kind, 0, &other), None);
        let unknown = [report("agy", vec![window("weekly", Some(40), None)])];
        assert_eq!(next_run(&kind, 0, &unknown), None);
    }

    #[test]
    fn find_window_ignores_case_and_prefers_the_soonest_reset() {
        let usage = [
            report("omp", vec![window("Claude 7 Day", Some(90), Some(500))]),
            report(
                "agy",
                vec![
                    window("Gemini Pro, WEEKLY", Some(70), None),
                    window("Claude and GPT, weekly", Some(10), Some(900)),
                    window("Flash, weekly", Some(50), Some(300)),
                    window("Gemini Pro, five-hour", Some(5), Some(100)),
                ],
            ),
        ];
        let got = find_window(&usage, "agy", "Weekly", 0).unwrap();
        assert_eq!(got.name, "Flash, weekly");
        assert_eq!(
            find_window(&usage, "agy", " gemini pro ", 0).unwrap().name,
            "Gemini Pro, five-hour"
        );
        // A reset at or before `after` is out of date.
        assert_eq!(
            find_window(&usage, "agy", "weekly", 300).unwrap().name,
            "Claude and GPT, weekly"
        );
        // Only windows with no reset time: the first one.
        let none = [report(
            "agy",
            vec![
                window("a weekly", None, None),
                window("b weekly", None, None),
            ],
        )];
        assert_eq!(
            find_window(&none, "agy", "weekly", 0).unwrap().name,
            "a weekly"
        );
        assert!(find_window(&usage, "agy", "7 day", 0).is_none());
        assert_eq!(
            find_window(&usage, "omp", "7 day", 0).unwrap().name,
            "Claude 7 Day"
        );
        assert!(find_window(&usage, "claude", "weekly", 0).is_none());
    }

    #[test]
    fn of_several_accounts_the_window_that_resets_first_wins() {
        let on = |account: &str, left, resets_at| UsageWindowInfo {
            account: Some(account.into()),
            ..window("Claude 7 Day", Some(left), Some(resets_at))
        };
        let (one, two) = ("anthropic · one@example.com", "anthropic · two@example.com");
        let usage = [report("agy", vec![on(one, 4, 50_000), on(two, 90, 90_000)])];
        let kind = before_reset("7 day", 20, 5, false);
        // The first reset plans the run, and its account decides it.
        assert_eq!(next_run(&kind, 0, &usage), Some(50_000 - 8 * 3600));
        let Decision::Skip(why) = decide(&kind, &usage, 49_000) else {
            panic!("ran with 4 % left");
        };
        assert_eq!(why, "agy had 4 % of Claude 7 Day left, below your 20 %");
        // Once that window has reset, the other account's is next, even
        // before the usage is read again.
        assert_eq!(next_run(&kind, 50_000, &usage), Some(90_000 - 8 * 3600));
        assert_eq!(decide(&kind, &usage, 50_000), Decision::Run);
        // Naming the account picks its window alone.
        let pinned = before_reset("TWO@example.com · claude 7", 20, 5, false);
        assert_eq!(decide(&pinned, &usage, 0), Decision::Run);
        assert_eq!(next_run(&pinned, 0, &usage), Some(90_000 - 8 * 3600));
        let got = find_window(&usage, "agy", "two@example.com", 0).unwrap();
        assert_eq!(got.account.as_deref(), Some(two));
    }

    #[test]
    fn decide_skips_below_the_least_percent_left() {
        let kind = before_reset("weekly", 20, 5, false);
        let with = |left| {
            [report(
                "agy",
                vec![window("Gemini Pro, weekly", left, Some(1))],
            )]
        };
        assert_eq!(decide(&kind, &with(Some(25)), 0), Decision::Run);
        assert_eq!(decide(&kind, &with(Some(20)), 0), Decision::Run);
        match decide(&kind, &with(Some(6)), 0) {
            Decision::Skip(why) => {
                assert_eq!(
                    why,
                    "agy had 6 % of Gemini Pro, weekly left, below your 20 %"
                );
            }
            Decision::Run => panic!("ran with 6 % left"),
        }
    }

    #[test]
    fn unknown_usage_skips_unless_allowed() {
        let strict = before_reset("weekly", 20, 5, false);
        let lenient = before_reset("weekly", 20, 5, true);
        let no_percent = [report("agy", vec![window("weekly", None, Some(1))])];
        let failed = [UsageReport {
            error: Some("not signed in\u{1b}[2J".into()),
            ..report("agy", Vec::new())
        }];
        for usage in [&no_percent[..], &failed[..], &[]] {
            assert_eq!(decide(&lenient, usage, 0), Decision::Run);
            assert!(matches!(decide(&strict, usage, 0), Decision::Skip(_)));
        }
        let Decision::Skip(why) = decide(&strict, &failed, 0) else {
            panic!("ran with unknown usage");
        };
        assert!(why.contains("cannot be read (not signed in[2J)"), "{why}");
        // Other kinds never look at usage.
        assert_eq!(decide(&ScheduleKind::Once { at: 1 }, &[], 0), Decision::Run);
        assert_eq!(
            decide(&repeat(&[Weekday::Mon], "09:00", "UTC"), &failed, 0),
            Decision::Run
        );
    }

    #[test]
    fn the_reserve_stops_a_run_at_its_threshold() {
        let kind = before_reset("weekly", 20, 5, false);
        let with = |left| [report("agy", vec![window("weekly", left, Some(1))])];
        assert_eq!(reserve_hit(&kind, &with(Some(6)), 0), None);
        let why = reserve_hit(&kind, &with(Some(5)), 0).unwrap();
        assert!(why.starts_with("stopped to keep your reserve"), "{why}");
        assert!(reserve_hit(&kind, &with(Some(0)), 0).is_some());
        // Unknown usage never stops a run.
        assert_eq!(reserve_hit(&kind, &with(None), 0), None);
        assert_eq!(reserve_hit(&kind, &[], 0), None);
        assert_eq!(
            reserve_hit(&ScheduleKind::Once { at: 1 }, &with(Some(0)), 0),
            None
        );
    }
}
