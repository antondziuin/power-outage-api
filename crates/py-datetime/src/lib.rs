//! CPython 3.13 `datetime` semantics the original relies on, for the unit crates of the port.
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 1). It holds
//! what these calls give and where they raise, with a `zoneinfo.ZoneInfo` as a jiff time zone
//! (ADR-018):
//!
//! * [`fromisoformat`]: the C parser of `datetime.fromisoformat` (`Modules/_datetimemodule.c`),
//!   which reads UTF-8 bytes, stops at a NUL as in a C string, takes a non-ASCII separator as `T`
//!   and accepts forms the pure-Python twin refuses (`2026-10-01T12:00:00:5`).
//! * [`strptime`]: `datetime.strptime` for `%Y %m %d %H %M %S` (the `_strptime` regexes:
//!   Unicode digits, `\s+` for whitespace, backtracking alternatives, no leap seconds).
//! * [`fromtimestamp`] / [`timestamp_parts`]: `datetime.fromtimestamp(t, tz)`, with the
//!   microseconds rounded half to even and, on Windows, the CRT `gmtime` range.
//! * [`Zone`]: `replace(tzinfo=zone)` (fold 0: the offset before a gap or fold), `fromutc`,
//!   `astimezone`, with CPython's year range 1..=9999 (`OverflowError` past it).
//! * [`Naive::iso`], [`Aware::iso`]: `isoformat()`, offsets with seconds and microseconds.
//!
//! Errors are `None`; the messages are not reproduced.

#![forbid(unsafe_code)]

use jiff::tz::{AmbiguousOffset, TimeZone};

pub const DAY_US: i64 = 86_400_000_000;
const SECOND_US: i64 = 1_000_000;
/// Days from 0001-01-01 to 1970-01-01, and to 10000-01-01.
const EPOCH_DAYS: i64 = 719_162;
const END_DAYS: i64 = 3_652_059;
const DAYS_BEFORE_MONTH: [i64; 13] = [0, 0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
/// The message of the `OverflowError` arithmetic past year 9999 (or before year 1) raises.
pub const OUT_OF_RANGE: &str = "date value out of range";

fn is_leap(y: i64) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        2 if is_leap(y) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days since 0001-01-01 (`toordinal() - 1`).
fn ymd_days(y: i64, m: i64, d: i64) -> i64 {
    let (p, leap) = (y - 1, i64::from(m > 2 && is_leap(y)));
    p * 365 + p / 4 - p / 100 + p / 400 + DAYS_BEFORE_MONTH[m as usize] + leap + d - 1
}

/// `_ord2ymd(n + 1)`.
fn days_ymd(n: i64) -> (i64, i64, i64) {
    let (n400, n) = (n.div_euclid(146_097), n.rem_euclid(146_097));
    let (n100, n) = (n / 36_524, n % 36_524);
    let (n4, n) = (n / 1461, n % 1461);
    let (n1, n) = (n / 365, n % 365);
    let year = n400 * 400 + 1 + n100 * 100 + n4 * 4 + n1;
    if n1 == 4 || n100 == 4 {
        return (year - 1, 12, 31);
    }
    let mut month = (n + 50) >> 5;
    let mut before = DAYS_BEFORE_MONTH[month as usize] + i64::from(month > 2 && is_leap(year));
    if before > n {
        month -= 1;
        before -= days_in_month(year, month);
    }
    (year, month, n - before + 1)
}

/// A naive `datetime`: microseconds since 0001-01-01T00:00, years 1..=9999.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Naive(pub i64);

impl Naive {
    /// `datetime(y, mo, d, h, mi, s, us)`; `None` where it raises `ValueError`.
    pub fn new(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64, us: i64) -> Option<Naive> {
        let ok = (1..=9999).contains(&y)
            && (1..=12).contains(&mo)
            && (1..=days_in_month(y, mo)).contains(&d)
            && (0..24).contains(&h)
            && (0..60).contains(&mi)
            && (0..60).contains(&s)
            && (0..SECOND_US).contains(&us);
        ok.then(|| Naive(ymd_days(y, mo, d) * DAY_US + ((h * 60 + mi) * 60 + s) * SECOND_US + us))
    }

    /// `self + timedelta(microseconds=us)`; `None` where it raises `OverflowError`.
    pub fn checked_add(self, us: i64) -> Option<Naive> {
        let at = self.0.checked_add(us)?;
        (0..END_DAYS * DAY_US).contains(&at).then_some(Naive(at))
    }

    /// The UTC time `us` microseconds after the Unix epoch.
    pub fn from_unix_us(us: i64) -> Option<Naive> {
        Naive(EPOCH_DAYS * DAY_US).checked_add(us)
    }

    /// Microseconds since the Unix epoch, reading `self` as UTC.
    pub fn unix_us(self) -> i64 {
        self.0 - EPOCH_DAYS * DAY_US
    }

    /// `(year, month, day)`.
    pub fn ymd(self) -> (i64, i64, i64) {
        days_ymd(self.0.div_euclid(DAY_US))
    }

    /// `(hour, minute, second, microsecond)`.
    pub fn time(self) -> (i64, i64, i64, i64) {
        let us = self.0.rem_euclid(DAY_US);
        let s = us / SECOND_US;
        (s / 3600, s / 60 % 60, s % 60, us % SECOND_US)
    }

    /// `date().isoformat()`.
    pub fn date_iso(self) -> String {
        let (y, m, d) = self.ymd();
        format!("{y:04}-{m:02}-{d:02}")
    }

    /// `isoformat()`.
    pub fn iso(self) -> String {
        let (h, mi, s, us) = self.time();
        let frac = if us == 0 {
            String::new()
        } else {
            format!(".{us:06}")
        };
        format!("{}T{h:02}:{mi:02}:{s:02}{frac}", self.date_iso())
    }
}

/// An aware `datetime`: the local time and its UTC offset in microseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Aware {
    pub local: Naive,
    pub offset: i64,
}

impl Aware {
    /// `isoformat()`.
    pub fn iso(&self) -> String {
        let a = self.offset.unsigned_abs();
        let sign = if self.offset < 0 { '-' } else { '+' };
        let (h, m, s, us) = (
            a / 3_600_000_000,
            a / 60_000_000 % 60,
            a / (SECOND_US as u64) % 60,
            a % (SECOND_US as u64),
        );
        let tail = match (s, us) {
            (0, 0) => String::new(),
            (_, 0) => format!(":{s:02}"),
            _ => format!(":{s:02}.{us:06}"),
        };
        format!("{}{sign}{h:02}:{m:02}{tail}", self.local.iso())
    }

    /// The UTC time; `None` where `astimezone` raises `OverflowError`.
    pub fn utc(&self) -> Option<Naive> {
        self.local.checked_add(self.offset.checked_neg()?)
    }
}

/// A `zoneinfo.ZoneInfo` as CPython reads it.
#[derive(Clone, Copy)]
pub struct Zone<'a>(pub &'a TimeZone);

impl Zone<'_> {
    /// The offset at a UTC time. jiff's timestamps end a day short of year 10000 (and start
    /// later than year 1 minus a day); the zone's rule gives the same offset there.
    pub fn utc_offset(&self, utc: Naive) -> i64 {
        let seconds = utc.0.div_euclid(SECOND_US) - EPOCH_DAYS * 86_400;
        let (min, max) = (
            jiff::Timestamp::MIN.as_second(),
            jiff::Timestamp::MAX.as_second(),
        );
        // INFALLIBLE: the clamped second is inside jiff's range.
        let at = jiff::Timestamp::from_second(seconds.clamp(min, max))
            .unwrap_or(jiff::Timestamp::UNIX_EPOCH);
        i64::from(self.0.to_offset(at).seconds()) * SECOND_US
    }

    /// `utcoffset()` of a local time with fold 0: before a gap or in a fold, the offset in force
    /// before the transition.
    pub fn local_offset(&self, local: Naive) -> i64 {
        let ((y, mo, d), (h, mi, s, _)) = (local.ymd(), local.time());
        let narrow = |v: i64| i8::try_from(v).unwrap_or(0);
        let civil = jiff::civil::DateTime::new(
            y as i16,
            narrow(mo),
            narrow(d),
            narrow(h),
            narrow(mi),
            narrow(s),
            0,
        );
        let offset = civil.map(|dt| match self.0.to_ambiguous_timestamp(dt).offset() {
            AmbiguousOffset::Unambiguous { offset } => offset,
            AmbiguousOffset::Gap { before, .. } | AmbiguousOffset::Fold { before, .. } => before,
        });
        // INFALLIBLE: every `Naive` is a valid civil time of jiff.
        offset.map_or(0, |o| i64::from(o.seconds()) * SECOND_US)
    }

    /// `zone.fromutc(utc)`; `None` past year 9999.
    pub fn fromutc(&self, utc: Naive) -> Option<Aware> {
        let offset = self.utc_offset(utc);
        Some(Aware {
            local: utc.checked_add(offset)?,
            offset,
        })
    }

    /// `naive.replace(tzinfo=zone)`.
    pub fn localize(&self, local: Naive) -> Aware {
        Aware {
            local,
            offset: self.local_offset(local),
        }
    }

    /// `aware.astimezone(zone)` of a value in another time zone; `None` for `OverflowError`.
    pub fn astimezone(&self, value: Aware) -> Option<Aware> {
        self.fromutc(value.utc()?)
    }

    /// `datetime.now(zone)` at `now`.
    pub fn now(&self, now: jiff::Timestamp) -> Option<Aware> {
        self.fromutc(Naive::from_unix_us(now.as_microsecond())?)
    }

    /// `datetime.fromtimestamp(t, zone)` of `t` given as [`timestamp_parts`] or an `int`.
    /// `None` where it raises (`OSError` outside the Windows CRT range on Windows, `ValueError`
    /// or `OverflowError` past the years 1..=9999).
    pub fn fromtimestamp(&self, seconds: i64, us: i64) -> Option<Aware> {
        // The Windows CRT gmtime refuses times before 1969-12-31T12:00Z and after 3001-01-19T21:59:59Z.
        if cfg!(windows) && !(-43_200..=32_536_850_399).contains(&seconds) {
            return None;
        }
        self.fromutc(Naive::from_unix_us(
            seconds.checked_mul(SECOND_US)?.checked_add(us)?,
        )?)
    }
}

/// `_PyTime_ObjectToTimeval` of a `float` (`_PyTime_ROUND_HALF_EVEN`): whole seconds and
/// microseconds; `None` for NaN (`ValueError`) and outside `time_t` (`OverflowError`).
pub fn timestamp_parts(x: f64) -> Option<(i64, i64)> {
    if x.is_nan() {
        return None;
    }
    let (mut int, mut frac) = (x.trunc(), (x.fract() * 1e6).round_ties_even());
    if frac >= 1e6 {
        (frac, int) = (frac - 1e6, int + 1.0);
    } else if frac < 0.0 {
        (frac, int) = (frac + 1e6, int - 1.0);
    }
    (-9.223_372_036_854_776e18..9.223_372_036_854_776e18)
        .contains(&int)
        .then_some((int as i64, frac as i64))
}

#[derive(Clone, Copy)]
enum Class {
    Digit,
    Range(char, char),
    Space,
}

enum Token {
    Field(usize, &'static [&'static [Class]]),
    Lit(char),
    Spaces,
}

use Class::{Digit, Range as R, Space};

// The `_strptime` regexes of %Y %m %d %H %M %S (fields 0..=5).
const YEAR: &[&[Class]] = &[&[Digit, Digit, Digit, Digit]];
const MONTH: &[&[Class]] = &[
    &[R('1', '1'), R('0', '2')],
    &[R('0', '0'), R('1', '9')],
    &[R('1', '9')],
];
const DAY: &[&[Class]] = &[
    &[R('3', '3'), R('0', '1')],
    &[R('1', '2'), Digit],
    &[R('0', '0'), R('1', '9')],
    &[R('1', '9')],
    &[Space, R('1', '9')],
];
const HOUR: &[&[Class]] = &[
    &[R('2', '2'), R('0', '3')],
    &[R('0', '1'), Digit],
    &[Digit],
    &[Space, Digit],
];
const MINUTE: &[&[Class]] = &[&[R('0', '5'), Digit], &[Digit]];
const SECOND: &[&[Class]] = &[&[R('6', '6'), R('0', '1')], &[R('0', '5'), Digit], &[Digit]];

/// The regex of a format, or `None` for a directive this crate does not hold.
fn compile(format: &str) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut chars = format.chars().peekable();
    while let Some(c) = chars.next() {
        tokens.push(match c {
            '%' => match chars.next()? {
                'Y' => Token::Field(0, YEAR),
                'm' => Token::Field(1, MONTH),
                'd' => Token::Field(2, DAY),
                'H' => Token::Field(3, HOUR),
                'M' => Token::Field(4, MINUTE),
                'S' => Token::Field(5, SECOND),
                '%' => Token::Lit('%'),
                _ => return None,
            },
            c if py_text::is_space(c) => {
                while chars.next_if(|c| py_text::is_space(*c)).is_some() {}
                Token::Spaces
            }
            c => Token::Lit(c),
        });
    }
    Some(tokens)
}

fn literal(want: char, c: char) -> bool {
    match want {
        // _strptime matches `'` as `['ʼ]`; IGNORECASE (ASCII letters here).
        '\'' => c == '\'' || c == '\u{2BC}',
        want => want.eq_ignore_ascii_case(&c),
    }
}

/// `re.match` of the format's regex: the end of the first match the backtracking finds.
fn run(
    tokens: &[Token],
    chars: &[char],
    at: usize,
    caps: &mut [(usize, usize); 6],
) -> Option<usize> {
    let Some((token, rest)) = tokens.split_first() else {
        return Some(at);
    };
    match token {
        Token::Lit(want) => chars
            .get(at)
            .filter(|c| literal(*want, **c))
            .and_then(|_| run(rest, chars, at + 1, caps)),
        Token::Spaces => {
            let end = at
                + chars.get(at..).map_or(0, |s| {
                    s.iter().take_while(|c| py_text::is_space(**c)).count()
                });
            (at + 1..=end)
                .rev()
                .find_map(|end| run(rest, chars, end, caps))
        }
        Token::Field(field, alternatives) => alternatives.iter().find_map(|alt| {
            let text = chars.get(at..at + alt.len())?;
            let fits = alt.iter().zip(text).all(|(class, &c)| match class {
                Digit => py_text::decimal(c).is_some(),
                R(lo, hi) => (*lo..=*hi).contains(&c),
                Space => c == ' ',
            });
            caps[*field] = (at, at + alt.len());
            fits.then(|| run(rest, chars, at + alt.len(), caps))
                .flatten()
        }),
    }
}

/// `datetime.strptime(text, format)` for formats made of `%Y %m %d %H %M %S %%`, whitespace and
/// other characters; `None` where it raises `ValueError` (or the format holds another directive).
/// Fields the format leaves out default to 1900-01-01T00:00:00.
pub fn strptime(text: &str, format: &str) -> Option<Naive> {
    let tokens = compile(format)?;
    let chars: Vec<char> = text.chars().collect();
    let mut caps = [(0, 0); 6];
    if run(&tokens, &chars, 0, &mut caps)? != chars.len() {
        return None;
    }
    let defaults = [1900, 1, 1, 0, 0, 0];
    let mut fields = [0; 6];
    for (i, (a, b)) in caps.into_iter().enumerate() {
        let digits = chars[a..b].iter().filter_map(|c| py_text::decimal(*c));
        fields[i] = if a == b {
            defaults[i]
        } else {
            digits.fold(0, |v, d| v * 10 + i64::from(d))
        };
    }
    let [y, mo, d, h, mi, s] = fields;
    Naive::new(y, mo, d, h, mi, s, 0)
}

/// The bytes the C parser reads: a NUL past the end, as in a C string.
struct Bytes<'a>(&'a [u8]);

impl Bytes<'_> {
    fn at(&self, i: usize) -> u8 {
        self.0.get(i).copied().unwrap_or(0)
    }

    fn digits(&self, at: usize, n: usize) -> Option<(i64, usize)> {
        let mut value = 0;
        for i in at..at + n {
            let c = self.at(i);
            if !c.is_ascii_digit() {
                return None;
            }
            value = value * 10 + i64::from(c - b'0');
        }
        Some((value, at + n))
    }

    /// `_find_isoformat_datetime_separator`.
    fn separator(&self) -> Option<usize> {
        let len = self.0.len();
        if len == 7 {
            return Some(7);
        }
        match (self.at(4), self.at(5)) {
            (b'-', b'W') if len > 8 && self.at(8) == b'-' => match len {
                9 => None,
                _ if len > 10 && self.at(10).is_ascii_digit() => Some(8),
                _ => Some(10),
            },
            (b'-', b'W') => Some(8),
            (b'-', _) => Some(10),
            (b'W', _) => {
                let idx = 7 + self.0.get(7..).map_or(0, |rest| {
                    rest.iter().take_while(|c| c.is_ascii_digit()).count()
                });
                Some(if idx < 9 {
                    idx
                } else if idx % 2 == 0 {
                    7
                } else {
                    8
                })
            }
            _ => Some(8),
        }
    }

    /// `parse_isoformat_date` over the first `len` bytes.
    fn date(&self, len: usize) -> Option<(i64, i64, i64)> {
        let (year, mut p) = self.digits(0, 4)?;
        let dash = self.at(p) == b'-';
        p += usize::from(dash);
        let separator = |p: usize| (!dash || self.at(p) == b'-').then_some(p + usize::from(dash));
        if self.at(p) == b'W' {
            let (week, p) = self.digits(p + 1, 2)?;
            let day = match p < len {
                true => self.digits(separator(p)?, 1)?.0,
                false => 1,
            };
            return iso_to_ymd(year, week, day);
        }
        let (month, p) = self.digits(p, 2)?;
        let (day, _) = self.digits(separator(p)?, 2)?;
        Some((year, month, day))
    }

    /// `parse_hh_mm_ss_ff`: `(stopped before a NUL, [h, m, s], us)`.
    fn hms(&self, start: usize, end: usize) -> Option<(bool, [i64; 3], i64)> {
        let (mut values, mut p, mut colon) = ([0; 3], start, true);
        for i in 0..3 {
            (values[i], p) = self.digits(p, 2)?;
            let c = self.at(p);
            p += 1;
            if i == 0 {
                colon = c == b':';
            }
            if p >= end {
                return Some((c != 0, values, 0));
            } else if colon && c == b':' {
                continue;
            } else if c == b'.' || c == b',' {
                break;
            } else if !colon {
                p -= 1;
            } else {
                return None;
            }
        }
        let n = (end - p).min(6);
        let (mut us, mut p) = self.digits(p, n)?;
        us *= 10_i64.pow(6 - n as u32);
        while self.at(p).is_ascii_digit() {
            p += 1;
        }
        Some((self.at(p) != 0, values, us))
    }

    /// `parse_isoformat_time` from `start` to the end: `(h, m, s, us, offset in us)`.
    fn time(&self, start: usize) -> Option<([i64; 3], i64, Option<i64>)> {
        // timezone() refuses an offset of a day or more.
        self.time_any(start)
            .filter(|(_, _, offset)| offset.is_none_or(|o| o.abs() < DAY_US))
    }

    /// [`Bytes::time`] with any offset.
    fn time_any(&self, start: usize) -> Option<([i64; 3], i64, Option<i64>)> {
        let end = self.0.len();
        let mut tz = start;
        while !matches!(self.at(tz), b'Z' | b'+' | b'-') {
            tz += 1;
            if tz >= end {
                break;
            }
        }
        let (more, values, us) = self.hms(start, tz)?;
        if tz == end {
            return (!more).then_some((values, us, None));
        }
        if self.at(tz) == b'Z' {
            return (self.at(tz + 1) == 0).then_some((values, us, Some(0)));
        }
        let sign = if self.at(tz) == b'-' { -1 } else { 1 };
        let (more, [h, m, s], tz_us) = self.hms(tz + 1, end)?;
        let seconds = sign * (h * 3600 + m * 60 + s);
        // A zero offset is UTC, whatever its microseconds.
        let offset = if seconds == 0 {
            0
        } else {
            seconds * SECOND_US + sign * tz_us
        };
        (!more).then_some((values, us, Some(offset)))
    }
}

/// `iso_to_ymd` of the C module.
fn iso_to_ymd(year: i64, week: i64, day: i64) -> Option<(i64, i64, i64)> {
    if !(1..=9999).contains(&year) {
        return None;
    }
    let first = ymd_days(year, 1, 1);
    let weekday = first.rem_euclid(7); // 0 for a Monday
    if !(1..=52).contains(&week)
        && !(week == 53 && (weekday == 3 || (weekday == 2 && is_leap(year))))
    {
        return None;
    }
    if !(1..=7).contains(&day) {
        return None;
    }
    let monday = first - weekday + if weekday > 3 { 7 } else { 0 };
    Some(days_ymd(monday + (week - 1) * 7 + day - 1))
}

/// `datetime.fromisoformat(text)`: the naive time and the offset in microseconds (`None` for a
/// naive result); `None` where it raises.
pub fn fromisoformat(text: &str) -> Option<(Naive, Option<i64>)> {
    let mut chars: Vec<char> = text.chars().collect();
    if chars.len() < 7 {
        return None;
    }
    if let Some(at) = [7, 8, 10]
        .into_iter()
        .find(|&at| chars.get(at).is_some_and(|c| !c.is_ascii()))
    {
        chars[at] = 'T';
    }
    let text: String = chars.into_iter().collect();
    let bytes = Bytes(text.as_bytes());
    let separator = bytes.separator()?;
    let (y, mo, d) = bytes.date(separator)?;
    let ([h, mi, s], us, offset) = match text.len() > separator {
        true => bytes.time(separator + 1)?,
        false => ([0; 3], 0, None),
    };
    Some((Naive::new(y, mo, d, h, mi, s, us)?, offset))
}

/// [`fromisoformat`] with the message of the `ValueError` it raises: an invalid string, then an
/// offset of a day or more (`timezone()`), then the first field out of range (`datetime()`), in
/// the C module's order.
pub fn fromisoformat_checked(text: &str) -> Result<(Naive, Option<i64>), String> {
    let invalid = || format!("Invalid isoformat string: {}", py_text::repr(text));
    let mut chars: Vec<char> = text.chars().collect();
    if chars.len() < 7 {
        return Err(invalid());
    }
    if let Some(at) = [7, 8, 10]
        .into_iter()
        .find(|&at| chars.get(at).is_some_and(|c| !c.is_ascii()))
    {
        chars[at] = 'T';
    }
    let sanitized: String = chars.into_iter().collect();
    let bytes = Bytes(sanitized.as_bytes());
    let separator = bytes.separator().ok_or_else(invalid)?;
    let (y, mo, d) = bytes.date(separator).ok_or_else(invalid)?;
    let ([h, mi, s], us, offset) = match sanitized.len() > separator {
        true => bytes.time_any(separator + 1).ok_or_else(invalid)?,
        false => ([0; 3], 0, None),
    };
    if let Some(offset) = offset.filter(|o| o.abs() >= DAY_US) {
        let (days, rest) = (offset.div_euclid(DAY_US), offset.rem_euclid(DAY_US));
        let fields = [
            ("days", days),
            ("seconds", rest / SECOND_US),
            ("microseconds", rest % SECOND_US),
        ];
        let shown: Vec<String> = fields
            .iter()
            .filter(|(_, v)| *v != 0)
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        let bounds = "-timedelta(hours=24) and timedelta(hours=24)";
        return Err(format!(
            "offset must be a timedelta strictly between {bounds}, not datetime.timedelta({}).",
            shown.join(", ")
        ));
    }
    let range = if !(1..=9999).contains(&y) {
        format!("year {y} is out of range")
    } else if !(1..=12).contains(&mo) {
        "month must be in 1..12".to_string()
    } else if !(1..=days_in_month(y, mo)).contains(&d) {
        "day is out of range for month".to_string()
    } else if !(0..24).contains(&h) {
        "hour must be in 0..23".to_string()
    } else if !(0..60).contains(&mi) {
        "minute must be in 0..59".to_string()
    } else {
        "second must be in 0..59".to_string()
    };
    Naive::new(y, mo, d, h, mi, s, us)
        .map(|local| (local, offset))
        .ok_or(range)
}
