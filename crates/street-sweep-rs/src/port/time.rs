//! CPython semantics the sweep needs: `datetime` values parsed from stored text (naive or
//! aware), `timedelta(seconds=...)`, `iso`, `total_seconds`, `max`/`min` of floats, `round`
//! and the `:g` format.

use std::cmp::Ordering;

use py_datetime::{Aware, DAY_US, Naive, OUT_OF_RANGE};
use py_value::{PyError, PyValue};
use street_sweep_coordination_rs::port::api::timedelta_us;

const MAX_DAYS: i128 = 999_999_999;

/// A `datetime`: naive (`offset` `None`) or aware (offset in microseconds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Moment {
    pub local: Naive,
    pub offset: Option<i64>,
}

fn overflow() -> PyError {
    PyError::new("OverflowError", OUT_OF_RANGE)
}

/// `timedelta(seconds=n)` of an int, in microseconds, with CPython's bounds.
pub fn int_delta_us(seconds: i64) -> Result<i128, PyError> {
    let us = i128::from(seconds) * 1_000_000;
    let days = us.div_euclid(i128::from(DAY_US));
    if i32::try_from(days).is_err() {
        return Err(PyError::new(
            "OverflowError",
            "Python int too large to convert to C int",
        ));
    }
    if days.abs() > MAX_DAYS {
        let message = format!("days={days}; must have magnitude <= {MAX_DAYS}");
        return Err(PyError::new("OverflowError", message));
    }
    Ok(us)
}

impl Moment {
    /// An aware UTC time from the clock.
    pub fn utc(at: jiff::Timestamp) -> Moment {
        let local = Naive::from_unix_us(at.as_microsecond()).unwrap_or(Naive(0));
        Moment {
            local,
            offset: Some(0),
        }
    }

    fn key(self, other: Moment, what: &str) -> Result<(i64, i64), PyError> {
        match (self.offset, other.offset) {
            (Some(a), Some(b)) => Ok((self.local.0 - a, other.local.0 - b)),
            (None, None) => Ok((self.local.0, other.local.0)),
            _ => Err(PyError::new(
                "TypeError",
                format!("can't {what} offset-naive and offset-aware datetimes"),
            )),
        }
    }

    /// `(self - other).total_seconds()`.
    pub fn seconds_since(self, other: Moment) -> Result<f64, PyError> {
        let (a, b) = self.key(other, "subtract")?;
        Ok(total_seconds(i128::from(a) - i128::from(b)))
    }

    /// `self < other`.
    pub fn lt(self, other: Moment) -> Result<bool, PyError> {
        let (a, b) = self.key(other, "compare")?;
        Ok(a.cmp(&b) == Ordering::Less)
    }

    /// `max(self, other)`.
    pub fn max(self, other: Moment) -> Result<Moment, PyError> {
        Ok(if self.lt(other)? { other } else { self })
    }

    /// `min(self, other)`.
    pub fn min(self, other: Moment) -> Result<Moment, PyError> {
        Ok(if other.lt(self)? { other } else { self })
    }

    fn add_us(self, us: i128) -> Result<Moment, PyError> {
        let us = i64::try_from(us).map_err(|_| overflow())?;
        let local = self.local.checked_add(us).ok_or_else(overflow)?;
        Ok(Moment { local, ..self })
    }

    /// `self + timedelta(seconds=x)` of a float.
    pub fn plus(self, seconds: f64) -> Result<Moment, PyError> {
        self.add_us(timedelta_us(seconds)?)
    }

    /// `self - timedelta(seconds=x)` of a float.
    pub fn minus(self, seconds: f64) -> Result<Moment, PyError> {
        self.add_us(-timedelta_us(seconds)?)
    }

    /// `self + timedelta(seconds=n)` of an int.
    pub fn plus_int(self, seconds: i64) -> Result<Moment, PyError> {
        self.add_us(int_delta_us(seconds)?)
    }

    /// `iso(self)`: UTC (a naive time is read as UTC), whole seconds, `+00:00`.
    pub fn iso(self) -> Result<String, PyError> {
        let utc = match self.offset {
            None => self.local,
            Some(offset) => Aware {
                local: self.local,
                offset,
            }
            .utc()
            .ok_or_else(overflow)?,
        };
        let ((y, mo, d), (h, mi, s, _)) = (utc.ymd(), utc.time());
        Ok(format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}+00:00"))
    }
}

/// `timedelta.total_seconds()`: microseconds over 10**6, correctly rounded.
pub fn total_seconds(us: i128) -> f64 {
    let sign = if us < 0 { "-" } else { "" };
    let a = us.unsigned_abs();
    let text = format!("{sign}{}.{:06}", a / 1_000_000, a % 1_000_000);
    text.parse().unwrap_or(f64::NAN)
}

/// `_parse(value)` of stored text: `None` for nothing or text `fromisoformat` refuses.
pub fn parse(value: Option<&str>) -> Option<Moment> {
    let value = value.filter(|v| !v.is_empty())?;
    py_datetime::fromisoformat(value).map(|(local, offset)| Moment { local, offset })
}

/// `_parse(value)` of any value: a falsy value is `None`, any other non-str a `TypeError`.
pub fn parse_value(value: Option<&PyValue>) -> Result<Option<Moment>, PyError> {
    match value {
        None => Ok(None),
        Some(v) if !v.truthy() => Ok(None),
        Some(PyValue::Str(s)) => Ok(parse(Some(s))),
        Some(_) => Err(PyError::new(
            "TypeError",
            "fromisoformat: argument must be str",
        )),
    }
}

/// `_seconds_until(value, now)`.
pub fn seconds_until(value: Option<&str>, now: Moment) -> Result<f64, PyError> {
    match parse(value) {
        Some(moment) => Ok(pymax(0.0, moment.seconds_since(now)?)),
        None => Ok(0.0),
    }
}

/// `max(a, b)` of floats: `a` unless `b > a`.
pub fn pymax(a: f64, b: f64) -> f64 {
    if b > a { b } else { a }
}

/// `min(a, b)` of floats: `a` unless `b < a`.
pub fn pymin(a: f64, b: f64) -> f64 {
    if b < a { b } else { a }
}

/// `round(x, digits)` of a float.
pub fn round(x: f64, digits: usize) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.digits$}").parse().unwrap_or(x)
}

/// `f"{value:g}"`.
pub fn format_g(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.into();
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0" } else { "0" }.into();
    }
    let scientific = format!("{value:.5e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let trim = |text: &str| -> String {
        if text.contains('.') {
            text.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            text.to_string()
        }
    };
    if (-4..6).contains(&exponent) {
        let decimals = usize::try_from(5 - exponent).unwrap_or(0);
        trim(&format!("{value:.decimals$}"))
    } else {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(mantissa), exponent.abs())
    }
}

/// `_number(value)`: `:g` with a decimal comma.
pub fn number(value: f64) -> String {
    format_g(value).replace('.', ",")
}
