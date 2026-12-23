//! What `/loop` and `/schedule` take, read into a [`WakeWire`]. The words are
//! read here, on the machine whose clock and time zone count.

use jiff::civil::{Time, Weekday};
use jiff::{Timestamp, ToSpan, Zoned};
use teumi_protocol::WakeWire;

pub const LOOP_USAGE: &str = "/loop [5m] [x10] <what to do> [until `<command>`]: again and again \
     until the command succeeds. Without a time it goes on at once and needs `until` or a count. \
     /loop off stops it";
pub const SCHEDULE_USAGE: &str = "/schedule <when> <what to do>: 30m, 17:30, tomorrow 9:00, \
     mon 9am, daily 9:00, every 2h, or `reset` for when the rate limit ends. /schedule off \
     removes it";

/// Rounds of a loop that names no count and no time between rounds.
const ROUNDS: u32 = 25;
/// A loop with a time between rounds ends by itself after this many minutes.
const LOOP_MINUTES: u32 = 7 * DAY;
/// How far ahead a time may be.
const AHEAD_DAYS: i64 = 60;
const DAY: u32 = 24 * 60;

/// Minutes in `90s`, `5m`, `2h`, `1d`; seconds round up.
fn minutes(word: &str) -> Option<u32> {
    let split = word.find(|c: char| !c.is_ascii_digit())?;
    let (count, unit) = word.split_at(split);
    let count: u32 = count.parse().ok()?;
    let minutes = match unit {
        "s" | "sec" | "secs" => count.div_ceil(60),
        "m" | "min" | "mins" => count,
        "h" | "hr" | "hour" | "hours" => count.checked_mul(60)?,
        "d" | "day" | "days" => count.checked_mul(DAY)?,
        _ => return None,
    };
    (minutes > 0).then_some(minutes)
}

/// `17:30`, `9`, `9am`, `9:15pm`. A bare number is a time only after a day.
fn time(word: &str, bare: bool) -> Option<Time> {
    let word = word.to_ascii_lowercase();
    let (digits, noon) = match (word.strip_suffix("am"), word.strip_suffix("pm")) {
        (Some(digits), _) => (digits, Some(0)),
        (_, Some(digits)) => (digits, Some(12)),
        _ => (word.as_str(), None),
    };
    if noon.is_none() && !bare && !digits.contains(':') {
        return None;
    }
    let (hour, minute) = digits.split_once(':').unwrap_or((digits, "0"));
    let (hour, minute): (i8, i8) = (hour.parse().ok()?, minute.parse().ok()?);
    let hour = match noon {
        Some(_) if !(1..=12).contains(&hour) => return None,
        Some(noon) => hour % 12 + noon,
        None => hour,
    };
    Time::new(hour, minute, 0, 0).ok()
}

fn weekday(word: &str) -> Option<Weekday> {
    let short = word.get(..3)?;
    if short != word && !word.ends_with("day") {
        return None;
    }
    Some(match short {
        "mon" => Weekday::Monday,
        "tue" => Weekday::Tuesday,
        "wed" => Weekday::Wednesday,
        "thu" => Weekday::Thursday,
        "fri" => Weekday::Friday,
        "sat" => Weekday::Saturday,
        "sun" => Weekday::Sunday,
        _ => return None,
    })
}

/// The first word, and what follows it.
fn first(text: &str) -> (&str, &str) {
    let text = text.trim_start();
    text.split_once(char::is_whitespace)
        .map_or((text, ""), |(word, rest)| (word, rest.trim_start()))
}

/// How a time is shown: `17:30` today, `Thu 17:30` within a week, else with
/// the date.
pub fn shown(at_unix: u64, now: &Zoned) -> String {
    let Ok(at) = Timestamp::from_second(i64::try_from(at_unix).unwrap_or(i64::MAX)) else {
        return String::new();
    };
    let at = at.to_zoned(now.time_zone().clone());
    let days = (at.timestamp().as_second() - now.timestamp().as_second()) / (i64::from(DAY) * 60);
    let format = if at.date() == now.date() {
        "%H:%M"
    } else if (0..6).contains(&days) {
        "%a %H:%M"
    } else {
        "%b %-d %H:%M"
    };
    at.strftime(format).to_string()
}

/// The firing after `last`, later than `now`. Whole days keep the time on the
/// wall clock when the clocks change.
pub fn next(last: u64, every_minutes: u32, now: &Zoned) -> u64 {
    let now_unix = unix(now);
    let step = u64::from(every_minutes.max(1)) * 60;
    if !every_minutes.is_multiple_of(DAY) || last > now_unix {
        return now_unix.saturating_add(step);
    }
    let days = i64::from(every_minutes / DAY);
    let mut at = i64::try_from(last)
        .ok()
        .and_then(|last| Timestamp::from_second(last).ok())
        .map(|last| last.to_zoned(now.time_zone().clone()));
    while let Some(due) = at {
        if due > *now {
            return unix(&due);
        }
        at = due.checked_add(days.days()).ok();
    }
    now_unix.saturating_add(step)
}

fn unix(at: &Zoned) -> u64 {
    u64::try_from(at.timestamp().as_second()).unwrap_or(0)
}

/// `/loop`: the wake of its first round, which is due at once.
pub fn read_loop(text: &str, now: &Zoned) -> Result<WakeWire, String> {
    let (mut every, mut rounds) = (None, None);
    let mut rest = text.trim();
    loop {
        let (word, after) = first(rest);
        if let (None, Some(value)) = (every, minutes(word)) {
            every = Some(value);
        } else if let (None, Some(value)) =
            (rounds, word.strip_prefix('x').and_then(|n| n.parse().ok()))
        {
            rounds = Some(value);
        } else {
            break;
        }
        rest = after;
    }
    // The command is the last thing, in backticks; other words after "until"
    // are for the agent.
    let mut until = None;
    if let Some(body) = rest.strip_suffix('`') {
        if let Some((before, command)) = body.rsplit_once("until `") {
            until = Some(command.trim().to_string());
            rest = before.trim_end();
        }
    }
    if rest.is_empty() || until.as_deref() == Some("") || rounds == Some(0) {
        return Err(LOOP_USAGE.into());
    }
    if every.is_none() && until.is_none() && rounds.is_none() {
        return Err(
            "how long? /loop 10m <what to do> repeats every ten minutes, /loop x5 <what to do> \
             five times, and until `<command>` at the end stops it when the command succeeds. \
             /goal keeps the agent going until it finds the goal is met"
                .into(),
        );
    }
    if every.is_some_and(|every| every > LOOP_MINUTES) {
        return Err("a loop repeats at least once a week: /schedule takes later times".into());
    }
    let most = every.map_or(ROUNDS, |every| (LOOP_MINUTES / every).max(1));
    Ok(WakeWire {
        next_at_unix: unix(now),
        every_minutes: every,
        prompt: rest.to_string(),
        until,
        rounds: rounds.unwrap_or(most).min(1000),
        ..WakeWire::default()
    })
}

/// `/schedule`: when the prompt runs. `reset` is when the rate limit ends, as
/// far as the last failed run said, and `go_on` the prompt when none is given.
pub fn read_schedule(
    text: &str,
    now: &Zoned,
    reset: Option<u64>,
    go_on: Option<&str>,
) -> Result<WakeWire, String> {
    let lower = text.to_lowercase();
    // Only ASCII words are looked at, so both texts are cut the same way.
    let text = if lower.len() == text.len() {
        text
    } else {
        &lower
    };
    let (word, rest) = first(text);
    let word = word.to_ascii_lowercase();
    if word == "reset" {
        let at = reset.filter(|at| *at > unix(now)).ok_or(
            "no rate limit with a known end stopped this session. Say a time: /schedule 17:30 go on",
        )?;
        let prompt = if rest.is_empty() { go_on } else { Some(rest) };
        return Ok(WakeWire {
            // A little later, so that the provider agrees it is over.
            next_at_unix: at + 30,
            prompt: prompt.ok_or(SCHEDULE_USAGE)?.to_string(),
            ..WakeWire::default()
        });
    }
    let (at, every, prompt) = timing(&word, rest, now).ok_or(SCHEDULE_USAGE)?;
    if prompt.trim().is_empty() {
        return Err(SCHEDULE_USAGE.into());
    }
    if every.is_some_and(|every| every < crate::wake::MIN_EVERY_MINUTES) {
        return Err(format!(
            "at most every {} minutes; /loop can go faster",
            crate::wake::MIN_EVERY_MINUTES
        ));
    }
    let at = unix(&at);
    if at <= unix(now) {
        return Err("that time has passed".into());
    }
    if at > unix(now) + (AHEAD_DAYS as u64) * u64::from(DAY) * 60 {
        return Err(format!("at most {AHEAD_DAYS} days ahead"));
    }
    Ok(WakeWire {
        next_at_unix: at,
        every_minutes: every,
        prompt: prompt.trim().to_string(),
        ..WakeWire::default()
    })
}

/// The first firing, the minutes between firings, and the rest of the text.
fn timing<'a>(word: &str, rest: &'a str, now: &Zoned) -> Option<(Zoned, Option<u32>, &'a str)> {
    let later = |minutes: u32| now.checked_add(i64::from(minutes).minutes()).ok();
    let on = |date: jiff::civil::Date, time: Time| {
        date.to_datetime(time)
            .to_zoned(now.time_zone().clone())
            .ok()
    };
    // The next time the wall clock shows `time`.
    let coming = |time: Time| {
        let today = on(now.date(), time)?;
        if today > *now {
            Some(today)
        } else {
            on(now.date().tomorrow().ok()?, time)
        }
    };
    if let Some(minutes) = minutes(word) {
        return Some((later(minutes)?, None, rest));
    }
    if let Some(time) = time(word, false) {
        return Some((coming(time)?, None, rest));
    }
    let (second, after) = first(rest);
    let second_lower = second.to_ascii_lowercase();
    match word {
        "in" => Some((later(minutes(&second_lower)?)?, None, after)),
        "at" => Some((coming(time(second, true)?)?, None, after)),
        "daily" => Some((coming(time(second, true)?)?, Some(DAY), after)),
        "every" => {
            if let Some(minutes) = minutes(&second_lower) {
                return Some((later(minutes)?, Some(minutes), after));
            }
            let (third, after) = first(after);
            if second_lower == "day" {
                return Some((coming(time(third, true)?)?, Some(DAY), after));
            }
            let date = next_weekday(now, weekday(&second_lower)?, time(third, true)?)?;
            Some((date, Some(7 * DAY), after))
        }
        "tomorrow" => Some((
            on(now.date().tomorrow().ok()?, time(second, true)?)?,
            None,
            after,
        )),
        _ => {
            if let Some(day) = weekday(word) {
                return Some((next_weekday(now, day, time(second, true)?)?, None, after));
            }
            let date: jiff::civil::Date = word.parse().ok()?;
            Some((on(date, time(second, true)?)?, None, after))
        }
    }
}

/// The next `day` at `time`; today counts while the time is still ahead.
fn next_weekday(now: &Zoned, day: Weekday, time: Time) -> Option<Zoned> {
    let mut date = now.date();
    for _ in 0..8 {
        if date.weekday() == day {
            let at = date
                .to_datetime(time)
                .to_zoned(now.time_zone().clone())
                .ok()?;
            if at > *now {
                return Some(at);
            }
        }
        date = date.tomorrow().ok()?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wednesday, December 23, 2026, 14:00, seven hours behind UTC.
    fn now() -> Zoned {
        let zone = jiff::tz::TimeZone::fixed(jiff::tz::offset(-7));
        jiff::civil::date(2026, 12, 23)
            .at(14, 0, 0, 0)
            .to_zoned(zone)
            .unwrap()
    }

    fn at(text: &str) -> (String, Option<u32>, String) {
        let wire =
            read_schedule(text, &now(), None, None).unwrap_or_else(|e| panic!("{text}: {e}"));
        let at = Timestamp::from_second(wire.next_at_unix as i64).unwrap();
        let at = at.to_zoned(now().time_zone().clone());
        (
            at.strftime("%a %d %H:%M").to_string(),
            wire.every_minutes,
            wire.prompt,
        )
    }

    #[test]
    fn a_schedule_reads_the_ways_people_say_a_time() {
        let once = |when: &str| (when.to_string(), None, "Run it".to_string());
        assert_eq!(at("30m Run it"), once("Wed 23 14:30"));
        assert_eq!(at("in 2h Run it"), once("Wed 23 16:00"));
        assert_eq!(at("17:30 Run it"), once("Wed 23 17:30"));
        assert_eq!(at("at 9 Run it"), once("Thu 24 09:00"));
        assert_eq!(at("12am Run it"), once("Thu 24 00:00"));
        assert_eq!(at("Tomorrow 9:15pm Run it"), once("Thu 24 21:15"));
        assert_eq!(at("fri 9 Run it"), once("Fri 25 09:00"));
        assert_eq!(at("wed 9 Run it"), once("Wed 30 09:00"));
        assert_eq!(at("2027-01-02 8:00 Run it"), once("Sat 02 08:00"));
        let every = |when: &str, every: u32| (when.to_string(), Some(every), "Run it".to_string());
        assert_eq!(at("every 2h Run it"), every("Wed 23 16:00", 120));
        assert_eq!(at("daily 9:00 Run it"), every("Thu 24 09:00", DAY));
        assert_eq!(at("every day 15:00 Run it"), every("Wed 23 15:00", DAY));
        assert_eq!(
            at("every monday 9am Run it"),
            every("Mon 28 09:00", 7 * DAY)
        );
    }

    #[test]
    fn what_is_no_time_is_refused() {
        for text in [
            "",
            "30m",
            "17:30",
            "9 lives",
            "monkey 9 x",
            "25:00 x",
            "13pm x",
            "every 1m x",
            "2026-12-01 9:00 x",
            "2027-06-01 9:00 x",
            "run the tests at 9",
            "reset",
            "0m x",
        ] {
            assert!(
                read_schedule(text, &now(), None, Some("go on")).is_err(),
                "{text}"
            );
        }
        let reset = unix(&now()) + 600;
        let wire = read_schedule("reset", &now(), Some(reset), Some("go on")).unwrap();
        assert_eq!(
            (wire.next_at_unix, wire.prompt.as_str()),
            (reset + 30, "go on")
        );
        assert!(read_schedule("reset", &now(), Some(reset - 900), Some("go on")).is_err());
    }

    #[test]
    fn a_loop_takes_a_time_a_count_and_a_command() {
        let read = |text: &str| read_loop(text, &now()).unwrap();
        let wire = read("fix the tests until `cargo test`");
        assert_eq!(wire.prompt, "fix the tests");
        assert_eq!(wire.until.as_deref(), Some("cargo test"));
        assert_eq!((wire.every_minutes, wire.rounds), (None, ROUNDS));
        assert_eq!(wire.next_at_unix, unix(&now()));
        let wire = read("10m check the build and wait until it is green");
        assert_eq!(wire.prompt, "check the build and wait until it is green");
        assert_eq!(
            (wire.every_minutes, wire.rounds, wire.until),
            (Some(10), 1000, None)
        );
        let wire = read("x3 5m look at `main`");
        assert_eq!(
            (wire.every_minutes, wire.rounds, wire.prompt.as_str()),
            (Some(5), 3, "look at `main`")
        );
        for text in [
            "",
            "5m",
            "x0 go",
            "go on",
            "until `true`",
            "go until ``",
            "30d go",
        ] {
            assert!(read_loop(text, &now()).is_err(), "{text}");
        }
    }

    #[test]
    fn a_daily_time_keeps_the_wall_clock() {
        let zone = jiff::tz::TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap();
        let day = |month, day, hour| {
            jiff::civil::date(2026, month, day)
                .at(hour, 0, 0, 0)
                .to_zoned(zone.clone())
                .unwrap()
        };
        let sent = day(10, 31, 9);
        assert_eq!(next(unix(&sent), DAY, &sent), unix(&day(11, 1, 9)));
        // Days that passed while nothing ran are left out.
        assert_eq!(
            next(unix(&sent), DAY, &day(11, 4, 12)),
            unix(&day(11, 5, 9))
        );
        assert_eq!(next(unix(&sent), 90, &sent), unix(&sent) + 5400);
    }

    #[test]
    fn a_time_is_shown_as_short_as_it_can_be() {
        let at = |hours: u64| shown(unix(&now()) + hours * 3600, &now());
        assert_eq!(at(2), "16:00");
        assert_eq!(at(20), "Thu 10:00");
        assert_eq!(at(24 * 20), "Jan 12 14:00");
    }
}
