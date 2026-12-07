//! `email.utils.formatdate(timeval, usegmt=True)` of CPython 3.13: the `date` header uvicorn
//! writes (`uvicorn/server.py`, once per second from `time.time()`) and Starlette's
//! `last-modified` (`FileResponse.set_stat_headers`, from `st_mtime`).
//!
//! `formatdate` calls `datetime.fromtimestamp(timeval, timezone.utc)`. That splits the float
//! into whole seconds and microseconds, rounding the microseconds half to even
//! (`_PyTime_ObjectToTimeval`, `_PyTime_ROUND_HALF_EVEN`), so `1.9999996` is second 2. Only the
//! seconds are written. Then `gmtime` runs, whose range depends on the platform, and `datetime`
//! refuses years outside 1..9999.

use std::fmt;

/// `formatdate` raised: NaN (`ValueError`), a value outside `time_t` (`OverflowError`), a value
/// the platform's `gmtime` refuses (`OSError` on Windows), or a year outside 1..9999
/// (`ValueError`). The original answers 500 for a `last-modified` that fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateError {
    NotANumber,
    Overflow,
    OutOfRange,
}

impl DateError {
    /// The Python exception class.
    pub fn class(self) -> &'static str {
        match self {
            DateError::NotANumber => "ValueError",
            DateError::Overflow => "OverflowError",
            DateError::OutOfRange if cfg!(windows) => "OSError",
            DateError::OutOfRange => "ValueError",
        }
    }
}

impl fmt::Display for DateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "formatdate raised {}", self.class())
    }
}

impl std::error::Error for DateError {}

/// The seconds `gmtime` accepts. Windows' `gmtime_s` (checked with CPython 3.13 on Windows 11):
/// from 12 hours before the epoch to 3001-01-19 21:59:59. Elsewhere `gmtime_r` takes any
/// `time_t` and `datetime` limits the year to 1..9999 (from the CPython source; not run here).
#[cfg(windows)]
const SECONDS: (i64, i64) = (-43_200, 32_536_850_399);
#[cfg(not(windows))]
const SECONDS: (i64, i64) = (-62_135_596_800, 253_402_300_799);

const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// CPython's `_PyTime_RoundHalfEven`.
fn round_half_even(x: f64) -> f64 {
    let rounded = x.round();
    if (x - rounded).abs() == 0.5 {
        2.0 * (x / 2.0).round()
    } else {
        rounded
    }
}

/// The whole seconds of `datetime.fromtimestamp(timeval)` (`pytime_double_to_denominator`
/// with 10**6 and half-even rounding; the microseconds are dropped by `formatdate`).
pub fn timestamp_seconds(timeval: f64) -> Result<i64, DateError> {
    if timeval.is_nan() {
        return Err(DateError::NotANumber);
    }
    let mut intpart = timeval.trunc();
    // modf: exact, the sign follows the value.
    let floatpart = round_half_even((timeval - intpart) * 1e6);
    if floatpart >= 1e6 {
        intpart += 1.0;
    } else if floatpart < 0.0 {
        intpart -= 1.0;
    }
    // _Py_InIntegralTypeRange(time_t, intpart); 2**63 itself is refused here (CPython's
    // check lets it through and then casts out of range).
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    if !(-LIMIT..LIMIT).contains(&intpart) {
        return Err(DateError::Overflow);
    }
    Ok(intpart as i64)
}

/// `formatdate(secs, usegmt=True)` for a whole number of seconds, e.g.
/// `Fri, 20 Nov 2026 08:00:00 GMT`.
pub fn formatdate_secs(secs: i64) -> Result<String, DateError> {
    if !(SECONDS.0..=SECONDS.1).contains(&secs) {
        return Err(DateError::OutOfRange);
    }
    let days = secs.div_euclid(86_400);
    let clock = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    // 1970-01-01 was a Thursday; Python's weekday() counts from Monday.
    let weekday = (days + 3).rem_euclid(7) as usize;
    Ok(format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[weekday],
        day,
        MONTHS[month as usize - 1],
        year,
        clock / 3600,
        clock / 60 % 60,
        clock % 60
    ))
}

/// `formatdate(timeval, usegmt=True)`.
pub fn formatdate(timeval: f64) -> Result<String, DateError> {
    formatdate_secs(timestamp_seconds(timeval)?)
}

/// Proleptic Gregorian date of a day count from 1970-01-01 (H. Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_dates() {
        assert_eq!(formatdate_secs(0).unwrap(), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(
            formatdate_secs(1_795_161_600).unwrap(),
            "Fri, 20 Nov 2026 08:00:00 GMT"
        );
        assert_eq!(
            formatdate(0.9999995).unwrap(),
            "Thu, 01 Jan 1970 00:00:01 GMT"
        );
        assert_eq!(formatdate(f64::NAN), Err(DateError::NotANumber));
    }
}
