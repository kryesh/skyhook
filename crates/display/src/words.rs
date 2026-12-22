//! Words every front end says of a session alike: a count as a person reads it, how long
//! something took, how long ago a session was last active, when something was on the
//! reader's clock, a run of a request's attempts, what a stopped turn is called, and what an
//! agent at work is doing.

use chrono::{DateTime, Datelike as _, NaiveDate, TimeZone};

/// Normalize only as much text as the preview needs, without allocating a full
/// normalized copy. Whitespace-only tails still have to be inspected to preserve
/// the distinction between an exact fit and a truncated preview.
pub fn brief(value: &str, limit: usize) -> String {
    let mut text = String::with_capacity(value.len().min(limit.saturating_add(3)));
    let mut remaining = limit;
    let mut whitespace = false;
    let mut started = false;
    for ch in value.chars() {
        if ch.is_whitespace() {
            whitespace |= started;
            continue;
        }
        if whitespace {
            if remaining == 0 {
                text.push('…');
                return text;
            }
            text.push(' ');
            remaining -= 1;
            whitespace = false;
        }
        if remaining == 0 {
            text.push('…');
            return text;
        }
        text.push(ch);
        remaining -= 1;
        started = true;
    }
    text
}

/// The lifetime of a session's approval mode and temporary grants.
pub const APPROVAL_LIFETIME: &str = "until the session unloads";
pub const ALLOW_SCOPE: &str = "Allow proposed scope until the session unloads";

/// What a turn that ended without its answer is called.
pub const TURN_FAILED: &str = "Turn failed";
/// A request can fail without ending the turn.
pub const REQUEST_FAILED: &str = "Request failed";

/// What a turn that stopped as `failure` is called: interrupted or cancelled as the job
/// that ran it would have ended, else [`TURN_FAILED`].
pub fn stopped(failure: &crate::session::TurnFailure) -> &'static str {
    match failure.ended() {
        crate::job::JobState::Failed => TURN_FAILED,
        ended => ended.word(),
    }
}

/// Reasoning whose section has no title of its own.
pub const REASONING: &str = "Reasoning";

/// An agent waiting on its model.
pub const WORKING: &str = "Working";
/// An agent whose tools run.
pub const RUNNING_TOOLS: &str = "Running tools";
/// An agent compacting its context.
pub const COMPACTING: &str = "Compacting";
/// An agent waiting on the agents it started.
pub const WAITING_ON_AGENTS: &str = "Waiting on agents";

/// An agent whose model request is being retried, at its `attempt`.
pub fn retrying(attempt: u64) -> String {
    format!("Retrying · attempt {attempt}")
}

/// What an agent at work is doing, none at rest.
pub fn activity(state: &crate::session::AgentActivity) -> Option<String> {
    use crate::session::AgentDisplayState;
    match AgentDisplayState::of_activity(state) {
        AgentDisplayState::Ready | AgentDisplayState::Job(_) => None,
        doing => Some(doing.label()),
    }
}

/// A count as a person reads it: `950`, `8.4k`, `200k`, `1.2m`.
pub fn count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}m", n as f64 / 1_000_000.)
    } else if n >= 1000 {
        let value = format!("{:.1}", n as f64 / 1000.);
        format!("{}k", value.trim_end_matches(".0"))
    } else {
        n.to_string()
    }
}

/// Input as a person reads it: everything read, then what of it no cache held, as
/// `200k (31.2k)`.
pub fn input(usage: &crate::provider::protocol::UsageTotals) -> String {
    format!(
        "{} ({})",
        count(usage.all_input()),
        count(usage.input_tokens)
    )
}

/// `n` in full, its thousands separated by commas: `1,234,567`.
pub fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// `part`'s share of `whole`, to the whole per cent, a half to the even one; none of no whole.
pub fn percent(part: u64, whole: u64) -> Option<u64> {
    (whole > 0).then(|| (part as f64 / whole as f64 * 100.).round_ties_even() as u64)
}

/// How long `ms` milliseconds lasted: milliseconds under a second, tenths of a second under
/// a minute, whole seconds above. A negative span, from clocks disagreeing, reads as zero.
pub fn duration(ms: i64) -> String {
    let millis = ms.max(0);
    let tenths = millis / 100;
    let seconds = tenths / 10;
    let (hours, minutes, seconds) = (seconds / 3600, seconds % 3600 / 60, seconds % 60);
    if millis < 1000 {
        format!("{millis}ms")
    } else if hours > 0 {
        format!("{hours}h {minutes:02}m {seconds:02}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{seconds}.{}s", tenths % 10)
    }
}

/// How long before `now` the moment `then` was (epoch milliseconds), as a session's last
/// activity is told: `now`, `3m ago`, `2h ago`, `Yesterday`, `4d ago`, `2w ago`.
pub fn ago(now: i64, then: i64) -> String {
    match Span::between(now, then) {
        Span::Now => "now".to_owned(),
        Span::Minutes(minutes) => format!("{minutes}m ago"),
        Span::Hours(hours) => format!("{hours}h ago"),
        Span::Days(1) => "Yesterday".to_owned(),
        Span::Days(days) => format!("{days}d ago"),
        Span::Weeks(weeks) => format!("{weeks}w ago"),
    }
}

/// [`ago`] in the fewest words, as a narrow list's column has room for: `now`, `3m`, `2h`,
/// `1d`, `2w`.
pub fn ago_short(now: i64, then: i64) -> String {
    match Span::between(now, then) {
        Span::Now => "now".to_owned(),
        Span::Minutes(minutes) => format!("{minutes}m"),
        Span::Hours(hours) => format!("{hours}h"),
        Span::Days(days) => format!("{days}d"),
        Span::Weeks(weeks) => format!("{weeks}w"),
    }
}

/// How long ago something was, in its largest whole unit up to weeks.
enum Span {
    Now,
    Minutes(i64),
    Hours(i64),
    Days(i64),
    Weeks(i64),
}

impl Span {
    fn between(now: i64, then: i64) -> Self {
        let minutes = (now - then) / 60_000;
        let (hours, days) = (minutes / 60, minutes / 60 / 24);
        match () {
            () if minutes < 1 => Self::Now,
            () if minutes < 60 => Self::Minutes(minutes),
            () if hours < 24 => Self::Hours(hours),
            () if days < 7 => Self::Days(days),
            () => Self::Weeks(days / 7),
        }
    }
}

/// How finely a time of day is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Precision {
    Minutes,
    Seconds,
}

/// `at` (epoch milliseconds) on `zone`'s wall clock: the time alone on `today`, `zone`'s
/// current day, with the date on another, and with the year in another year.
pub fn local_time<Tz: TimeZone>(
    at: i64,
    today: NaiveDate,
    zone: &Tz,
    precision: Precision,
) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let at = DateTime::from_timestamp_millis(at)
        .unwrap_or_default()
        .with_timezone(zone);
    let time = match precision {
        Precision::Minutes => "%H:%M",
        Precision::Seconds => "%H:%M:%S",
    };
    let date = if at.date_naive() == today {
        ""
    } else if at.year() == today.year() {
        "%b %-d "
    } else {
        "%b %-d %Y "
    };
    at.format(&format!("{date}{time}")).to_string()
}

/// Attempts `first` through `last` of a request: `attempt 5`, `attempts 1–4`.
pub fn attempts(first: u64, last: u64) -> String {
    match first == last {
        true => format!("attempt {first}"),
        false => format!("attempts {first}–{last}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A count reads to a tenth of its unit, a whole one without its tenth; input reads
    /// as everything read, then what no cache held; a run of attempts names one attempt
    /// or the range.
    #[test]
    fn counts_and_attempts_read_as_a_person_reads_them() {
        let counts = [950, 8_400, 200_000, 1_200_000].map(count);
        assert_eq!(counts, ["950", "8.4k", "200k", "1.2m"]);
        let usage = crate::provider::protocol::UsageTotals {
            input_tokens: 31_200,
            cached_input_tokens: 168_800,
            ..Default::default()
        };
        assert_eq!(input(&usage), "200k (31.2k)");
        assert_eq!(
            (attempts(5, 5), attempts(1, 4)),
            ("attempt 5".to_owned(), "attempts 1–4".to_owned())
        );
    }

    #[test]
    fn numbers_group_their_thousands() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1000), "1,000");
        assert_eq!(grouped(10_816_684), "10,816,684");
    }

    #[test]
    fn durations_format_for_people() {
        for (millis, expected) in [
            (-5, "0ms"),
            (999, "999ms"),
            (1_000, "1.0s"),
            (5_260, "5.2s"),
            (65_900, "1m 05s"),
            (3_725_000, "1h 02m 05s"),
        ] {
            assert_eq!(duration(millis), expected);
        }
    }

    #[test]
    fn last_activity_is_told_by_how_long_ago_it_was() {
        const MINUTE: i64 = 60_000;
        let (now, day) = (100 * 24 * 60 * MINUTE, 24 * 60 * MINUTE);
        let agos = [
            (30_000, "now", "now"),
            (3 * MINUTE, "3m ago", "3m"),
            (2 * 60 * MINUTE, "2h ago", "2h"),
            (day + 3 * 60 * MINUTE, "Yesterday", "1d"),
            (5 * day, "5d ago", "5d"),
            (21 * day, "3w ago", "3w"),
        ];
        for (before, said, short) in agos {
            assert_eq!(ago(now, now - before), said);
            assert_eq!(ago_short(now, now - before), short);
        }
    }

    #[test]
    fn local_times_name_the_date_only_off_today() {
        let zone = chrono::FixedOffset::east_opt(10 * 3600).unwrap();
        let millis = |text: &str| {
            let at = DateTime::parse_from_rfc3339(text).unwrap();
            at.timestamp_millis()
        };
        let today = NaiveDate::from_ymd_opt(2026, 9, 29).unwrap();
        for (at, precision, expected) in [
            ("2026-09-29T00:05:09+10:00", Precision::Minutes, "00:05"),
            ("2026-09-29T14:02:31+10:00", Precision::Seconds, "14:02:31"),
            // The zone's day, not UTC's: this is still the 28th in UTC.
            ("2026-09-29T05:00:00+10:00", Precision::Minutes, "05:00"),
            (
                "2026-09-28T23:59:00+10:00",
                Precision::Minutes,
                "Sep 28 23:59",
            ),
            (
                "2025-12-31T08:00:00+10:00",
                Precision::Minutes,
                "Dec 31 2025 08:00",
            ),
        ] {
            assert_eq!(local_time(millis(at), today, &zone, precision), expected);
        }
    }

    /// Each activity of an agent at work reads as both front ends say it, a retry with its
    /// attempt; one at rest says nothing.
    #[test]
    fn an_agent_at_work_says_what_it_is_doing() {
        use crate::session::{AgentActivity, TurnFailure};
        let said = [
            AgentActivity::Working,
            AgentActivity::Tools,
            AgentActivity::WaitingChildren,
            AgentActivity::Compacting,
            AgentActivity::Reconnecting { attempt: 3 },
            AgentActivity::Idle,
            AgentActivity::Stopped(TurnFailure::Interrupted),
        ]
        .map(|state| activity(&state));
        let words = [
            "Working",
            "Running tools",
            "Waiting on agents",
            "Compacting",
            "Retrying · attempt 3",
        ];
        assert_eq!(said[..5], words.map(|word| Some(word.to_owned())));
        assert_eq!(said[5..], [None, None]);
    }
}
