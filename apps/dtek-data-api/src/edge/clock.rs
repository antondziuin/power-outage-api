//! The wall clock of the Rust answers (ADR-020, E3 of rust/notes/p3-plan.md).
//!
//! `POWER_TEST_NOW` is read once at startup. When it is set, every wall-clock read returns that
//! instant for the life of the process, as `rust/harness/clock.py` does for the original; the
//! `date` header of a Rust answer is then `Fri, 20 Nov 2026 08:00:00 GMT` under the harness.
//! Unset, the real clock is used. Monotonic time is never touched.

use std::time::{SystemTime, UNIX_EPOCH};

use starlette_compat::date::DateError;
use starlette_compat::uvicorn::date_value;

/// The variable of the clock contract (rust/harness/README.md "Clock contract").
pub const TEST_NOW: &str = "POWER_TEST_NOW";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clock {
    Real,
    /// Nanoseconds since the Unix epoch, as `clock.py` keeps them (`_now_ns`).
    Frozen(i64),
}

impl Clock {
    /// The clock for a value of `POWER_TEST_NOW` (already trimmed; `None` when unset).
    pub fn from_test_now(value: Option<&str>) -> Result<Clock, String> {
        match value {
            None => Ok(Clock::Real),
            Some(text) => parse_instant(text).map(Clock::Frozen).ok_or_else(|| {
                format!(
                    "`{text}` is not an ISO-8601 instant with a UTC offset \
                     (for example 2026-11-20T10:00:00+02:00)"
                )
            }),
        }
    }

    /// `time.time()`: seconds since the epoch as a float, `ns / 1e9` as CPython divides.
    pub fn now(&self) -> f64 {
        match self {
            Clock::Frozen(ns) => *ns as f64 / 1e9,
            Clock::Real => match SystemTime::now().duration_since(UNIX_EPOCH) {
                Ok(after) => after.as_nanos() as f64 / 1e9,
                Err(before) => -(before.duration().as_nanos() as f64) / 1e9,
            },
        }
    }

    /// `time.time_ns()`: what a log record's `created` is made of.
    pub fn now_ns(&self) -> i64 {
        match self {
            Clock::Frozen(ns) => *ns,
            Clock::Real => match SystemTime::now().duration_since(UNIX_EPOCH) {
                Ok(after) => i64::try_from(after.as_nanos()).unwrap_or(i64::MAX),
                Err(before) => {
                    i64::try_from(before.duration().as_nanos()).map_or(i64::MIN, |ns| -ns)
                }
            },
        }
    }

    /// uvicorn's `date` header: `formatdate(time.time(), usegmt=True)`.
    pub fn date(&self) -> Result<String, DateError> {
        date_value(self.now())
    }
}

/// `clock.parse`: `datetime.fromisoformat` of the value, with a trailing `Z` read as `+00:00`,
/// and an offset required. Taken: `YYYY-MM-DD`, one separator character, `HH[:MM[:SS[.f]]]`
/// (`.` or `,`, digits after the sixth dropped), then `Z`, `±HH[:MM[:SS[.f]]]` or `±HHMM`.
/// The basic forms (`20261120T100000`) are refused.
fn parse_instant(text: &str) -> Option<i64> {
    let chars: Vec<char> = text.chars().collect();
    let date: String = chars.get(..10)?.iter().collect();
    let (year, month, day) = parse_date(&date)?;
    // Any one character separates the date from the time, as in CPython 3.11 and later.
    let rest: String = chars.get(11..)?.iter().collect();
    let (time, offset) = split_offset(&rest)?;
    let micros_of_day = parse_time(time)?;
    let offset_micros = parse_offset(offset)?;
    let days = days_from_civil(year, month, day);
    let micros =
        i128::from(days) * 86_400_000_000 + i128::from(micros_of_day) - i128::from(offset_micros);
    i64::try_from(micros * 1000).ok()
}

fn digits(text: &str) -> Option<u32> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

fn parse_date(text: &str) -> Option<(i64, u32, u32)> {
    let bytes = text.as_bytes();
    if !text.is_ascii() || bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year = digits(&text[0..4])?;
    let month = digits(&text[5..7])?;
    let day = digits(&text[8..10])?;
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let length = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    (year >= 1 && (1..=length).contains(&day)).then_some((i64::from(year), month, day))
}

/// The time and the offset: the offset starts at the first `+`, `-`, `Z` or `z`.
fn split_offset(text: &str) -> Option<(&str, &str)> {
    let at = text.find(['+', '-', 'Z', 'z'])?;
    Some((&text[..at], &text[at..]))
}

/// `HH[:MM[:SS[.f]]]` as microseconds of the day.
fn parse_time(text: &str) -> Option<i64> {
    let (clock, fraction) = match text.find(['.', ',']) {
        Some(at) => (&text[..at], Some(&text[at + 1..])),
        None => (text, None),
    };
    let parts: Vec<&str> = clock.split(':').collect();
    if parts.is_empty() || parts.len() > 3 || parts.iter().any(|part| part.len() != 2) {
        return None;
    }
    if fraction.is_some() && parts.len() != 3 {
        return None;
    }
    let hour = digits(parts[0])?;
    let minute = parts.get(1).map_or(Some(0), |part| digits(part))?;
    let second = parts.get(2).map_or(Some(0), |part| digits(part))?;
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let micros = match fraction {
        None => 0,
        Some(fraction) => {
            digits(fraction)?;
            let kept: String = fraction.chars().take(6).collect();
            let scale = 10_i64.pow(6 - u32::try_from(kept.len()).ok()?);
            i64::from(digits(&kept)?) * scale
        }
    };
    Some(((i64::from(hour) * 60 + i64::from(minute)) * 60 + i64::from(second)) * 1_000_000 + micros)
}

/// `Z`, `±HH`, `±HH:MM`, `±HH:MM:SS[.f]` or `±HHMM`, as microseconds east of UTC.
fn parse_offset(text: &str) -> Option<i64> {
    if text == "Z" || text == "z" {
        return Some(0);
    }
    let sign = match text.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let body = &text[1..];
    let micros = if body.is_ascii() && body.len() == 4 && !body.contains(':') {
        let hours = digits(&body[..2])?;
        let minutes = digits(&body[2..])?;
        (minutes <= 59).then_some(())?;
        (i64::from(hours) * 60 + i64::from(minutes)) * 60_000_000
    } else {
        parse_time(body)?
    };
    // `timezone` takes offsets strictly between -24 and +24 hours.
    (micros < 86_400_000_000).then_some(sign * micros)
}

/// Days from 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day_of_year =
        (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frozen(text: &str) -> i64 {
        match Clock::from_test_now(Some(text)) {
            Ok(Clock::Frozen(ns)) => ns,
            other => panic!("{text}: {other:?}"),
        }
    }

    #[test]
    fn the_harness_instant_gives_the_recorded_date_header() {
        let clock = Clock::from_test_now(Some("2026-11-20T10:00:00+02:00")).unwrap();
        assert_eq!(clock, Clock::Frozen(1_795_161_600_000_000_000));
        assert_eq!(clock.now(), 1_795_161_600.0);
        assert_eq!(clock.date().unwrap(), "Fri, 20 Nov 2026 08:00:00 GMT");
        // Frozen: every read is the same instant.
        assert_eq!(clock.date().unwrap(), clock.date().unwrap());
    }

    #[test]
    fn the_forms_of_fromisoformat_that_clock_py_takes() {
        let base = 1_795_161_600_000_000_000;
        for text in [
            "2026-11-20T10:00:00+02:00",
            "2026-11-20 10:00+02",
            "2026-11-20x10:00:00+02:00",
            "2026-11-20T10+02:00",
            "2026-11-20T10:00:00+0200",
            "2026-11-20T08:00:00Z",
            "2026-11-20t08:00:00z",
            "2026-11-20T08:00:00-00:00",
            "2026-11-20T05:00:00-03:00",
        ] {
            assert_eq!(frozen(text), base, "{text}");
        }
        assert_eq!(
            frozen("2026-11-20T10:00:00.1234567+02:00"),
            base + 123_456_000
        );
        assert_eq!(frozen("2026-11-20T10:00:00,5+02:00"), base + 500_000_000);
        assert_eq!(
            frozen("2026-11-20T10:00:00+02:00:30.5"),
            base - 30_500_000_000
        );
        assert_eq!(frozen("1970-01-01T00:00:00+00:00"), 0);
        assert_eq!(frozen("1969-12-31T23:59:59Z"), -1_000_000_000);
        assert_eq!(frozen("2024-02-29T00:00:00Z"), 1_709_164_800_000_000_000);
    }

    #[test]
    fn a_value_without_an_offset_or_out_of_range_is_refused() {
        for text in [
            "2026-11-20T10:00:00",
            "2026-11-20",
            "2026-11-20T24:00:00+00:00",
            "2026-02-29T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-11-20T10:00:00+24:00",
            "20261120T100000+0200",
            "now",
            "",
        ] {
            assert!(Clock::from_test_now(Some(text)).is_err(), "{text}");
        }
        assert_eq!(Clock::from_test_now(None), Ok(Clock::Real));
    }

    #[test]
    fn the_real_clock_moves() {
        let now = Clock::Real.now();
        assert!(now > 1_763_625_600.0, "{now}");
        assert!(Clock::Real.date().unwrap().ends_with(" GMT"));
    }

    #[test]
    fn non_ascii_offsets_and_dates_are_refused_without_panicking() {
        for text in [
            "2026-01-01T00:00:00+aЖb",
            "2026-01-01T00:00:00-ЖЖ",
            "2026-01-01T00:00:00+0Ж0",
            "2026-01-01T00:00:00+Ж00",
            "aЖb-11-20T00:00:00Z",
        ] {
            assert!(Clock::from_test_now(Some(text)).is_err(), "{text}");
        }
        assert_eq!(parse_date("aЖb-11-20"), None);
    }
}
