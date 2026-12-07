//! The typed Rust API of the port of `app/schedule_fallback.py` (GLOSSARY: schedule fallback,
//! fallback snapshot): the validated regional GPV backup from the outage-data-ua files, never a
//! source of house or catalogue facts. Depend with
//! `schedule-fallback-rs = { path = "../schedule-fallback-rs", features = ["port-only"] }`.
//!
//! Errors are [`PyError`]s with the original's class (`ScheduleFallbackError`, a scraper
//! `ParseError`; `FetchError`; `ValueError`) and message.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use config_rs::port::api::Settings;
use db_rs::port::api::{DEFAULT_SOURCE, Database, sqlite_error};
use http_client_rs::port::api::ProviderHttpOptions as Options;
use http_client_rs::port::api::{
    Env, VerifyArg, prepare_ssl_context_on, provider_http_options, verify_of,
};
use indexmap::IndexMap;
use proxy_rs::port::api::{ProxyClient, ProxyError, Response, Timeouts, Transport};
use py_datetime::{Aware, Naive, Zone};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::types::Value as Cell;
use scraper_rs::port::api::{Snapshot, source_tz};
use tokio::sync::watch;

/// `FALLBACK_SOURCES`: source id, `regionId` of its file, and the file's URL.
#[rustfmt::skip]
pub const FALLBACK_SOURCES: [(&str, &str, &str); 4] = [
    ("dtek-kyiv", "kyiv", "https://raw.githubusercontent.com/uapowerguardkit/outage-data-ua/refs/heads/main/data/kyiv.json"),
    ("dtek-kyiv-oblast", "kyiv-region", "https://raw.githubusercontent.com/uapowerguardkit/outage-data-ua/refs/heads/main/data/kyiv-region.json"),
    ("dtek-odesa", "odesa", "https://raw.githubusercontent.com/uapowerguardkit/outage-data-ua/refs/heads/main/data/odesa.json"),
    ("dtek-dnipro", "dnipro", "https://raw.githubusercontent.com/uapowerguardkit/outage-data-ua/refs/heads/main/data/dnipro.json"),
];
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub const MIN_REQUEST_INTERVAL: f64 = 120.0;
/// `FUTURE_TOLERANCE` (five minutes) in microseconds.
pub const FUTURE_TOLERANCE_US: i64 = 300_000_000;
const STATUSES: [&str; 7] = ["yes", "no", "maybe", "first", "second", "mfirst", "msecond"];
#[rustfmt::skip]
const FORMATS: [&str; 4] = ["%d.%m.%Y %H:%M", "%d.%m.%Y %H:%M:%S", "%H:%M %d.%m.%Y", "%H:%M:%S %d.%m.%Y"];
/// The keys of `payload["preset"]` merged into the preset; the last five are legends.
const PRESET_KEYS: &str = "data updateFact update days days_mini sch_names time_zone time_type";
const LEGENDS: &str = "days days_mini sch_names time_zone time_type";

pub const NO_FALLBACK: &str = "Для цього джерела немає резервного графіка";
pub const DISABLED: &str = "Резервне джерело графіків вимкнено";
pub const LOAD_FAILED: &str = "Не вдалося завантажити JSON резервного графіка";
pub const TOO_LARGE: &str = "Резервний графік перевищує дозволений розмір";
pub const COMPRESSED: &str = "Резервний графік має непідтримуване стиснення";
pub const NOT_LOADED: &str =
    "Резервний графік ще не завантажено; повторний запит обмежено інтервалом 120 секунд";
pub const DAMAGED: &str = "Збережений резервний графік пошкоджено";
pub const CANCELLED: &str = "Завантаження резервного графіка скасовано";
const BAD_DAY: &str = "Резервний графік: некоректна дата графіка";
const BAD_LEGEND: &str = "Резервний графік: некоректні пояснення графіка";
const BAD_WEEKLY: &str = "Резервний графік: некоректний тижневий графік";
const NO_TODAY: &str = "Резервний графік: немає опублікованого графіка на сьогодні";
const MAX_AGE: &str = "maximum_age має бути додатним скінченним числом";
const STALE: &str = "Резервний графік: неактуальна або некоректна дата";
const NOT_MIDNIGHT: &str = "Резервний графік: дата має бути опівночі за київським часом";
const BAD_HOURS: &str = "Резервний графік: очікується повний день із 24 відомих станів";
const NO_GROUPS: &str = "Резервний графік: немає черг на поточну дату";
const BAD_GROUP: &str = "Резервний графік: некоректна черга";
const OTHER_REGION: &str = "Резервний графік: дані іншого регіону або некоректний JSON";
const FAILED_RUN: &str = "Резервний графік: остання спроба джерела не була успішною";
const NO_FACT: &str = "Резервний графік: немає поточного графіка";
const OLDER: &str = "Резервний графік старіший за останній збережений графік постачальника";
const NOT_TODAY: &str = "Резервний графік не містить актуальної поточної дати";
const LOST_GROUPS: &str = "Резервний графік не містить усіх раніше підтверджених черг на";
const OLDER_WEEKLY: &str =
    "Резервний тижневий графік старіший за останній збережений графік постачальника";
const LOST_WEEKLY: &str = "Резервний тижневий графік не містить усіх раніше підтверджених черг";
const BAD_WEEKLY_GROUP: &str = "Резервний графік: некоректна черга тижневого графіка";

/// `ScheduleFallbackError(message)` (a `ParseError`).
pub fn schedule_error(message: impl Into<String>) -> PyError {
    PyError::new("ScheduleFallbackError", message)
}

/// `Err(ScheduleFallbackError(message))`.
fn fail<T>(message: &str) -> Result<T, PyError> {
    Err(schedule_error(message))
}

/// `FetchError(message)`.
pub fn fetch_error(message: impl Into<String>) -> PyError {
    PyError::new("FetchError", message)
}

/// Whether `class` is `ParseError` or its subclass `ScheduleFallbackError`.
pub fn is_parse_error(class: &str) -> bool {
    matches!(class, "ParseError" | "ScheduleFallbackError")
}

/// `FALLBACK_SOURCES[source_id]`: (`regionId`, URL).
pub fn fallback_source(source_id: &str) -> Option<(&'static str, &'static str)> {
    FALLBACK_SOURCES
        .iter()
        .find(|(id, _, _)| *id == source_id)
        .map(|&(_, region, url)| (region, url))
}

/// The `tzinfo` of an aware time, as far as datetime arithmetic tells them apart: two times in
/// `source_tz()` subtract and compare by wall time (the same tzinfo object); every other pair by
/// UTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tz {
    Kyiv,
    Utc,
    Fixed,
}

/// An aware `datetime`: local time, `utcoffset()` in microseconds (with the fold applied) and
/// its zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct When {
    pub local: Naive,
    pub offset: i64,
    pub tz: Tz,
}

fn kyiv() -> Zone<'static> {
    Zone(source_tz())
}

fn overflow() -> PyError {
    PyError::new("OverflowError", py_datetime::OUT_OF_RANGE)
}

impl When {
    pub const fn at(local: Naive, offset: i64, tz: Tz) -> When {
        When { local, offset, tz }
    }

    /// `naive.replace(tzinfo=source_tz())` (fold 0).
    pub fn kyiv(local: Naive) -> When {
        When::at(local, kyiv().localize(local).offset, Tz::Kyiv)
    }

    fn aware(&self) -> Aware {
        Aware {
            local: self.local,
            offset: self.offset,
        }
    }

    /// `datetime.fromtimestamp(seconds, timezone.utc)`.
    pub fn from_timestamp(seconds: f64) -> Result<When, PyError> {
        let (nan, range) = ("Invalid value NaN (not a number)", "timestamp out of range");
        if seconds.is_nan() {
            return Err(PyError::new("ValueError", nan));
        }
        let parts = py_datetime::timestamp_parts(seconds);
        let (s, us) = parts.ok_or_else(|| PyError::new("OverflowError", range))?;
        let utc = Zone(&jiff::tz::TimeZone::UTC).fromtimestamp(s, us);
        let utc = utc.ok_or_else(|| PyError::new("OSError", "[Errno 22] Invalid argument"))?;
        Ok(When::at(utc.local, 0, Tz::Utc))
    }

    /// `datetime.now(timezone.utc)` (the pinned clock while rust-anything records or checks).
    pub fn now() -> Result<When, PyError> {
        When::from_timestamp(super::pinned::now_secs())
    }

    /// `self - other` in microseconds.
    pub fn minus(&self, other: &When) -> i64 {
        if self.tz == Tz::Kyiv && other.tz == Tz::Kyiv {
            self.local.0 - other.local.0
        } else {
            (self.local.0 - self.offset) - (other.local.0 - other.offset)
        }
    }

    /// `isoformat()`.
    pub fn iso(&self) -> String {
        self.aware().iso()
    }

    /// The instant (clamped to jiff's range).
    pub fn instant(&self) -> jiff::Timestamp {
        let us = Naive(self.local.0 - self.offset).unix_us();
        let edge = if us < 0 {
            jiff::Timestamp::MIN
        } else {
            jiff::Timestamp::MAX
        };
        jiff::Timestamp::from_microsecond(us).unwrap_or(edge)
    }

    /// `astimezone(source_tz()).date()` as (year, month, day).
    fn kyiv_date(&self) -> Result<(i64, i64, i64), PyError> {
        if self.tz == Tz::Kyiv {
            return Ok(self.local.ymd());
        }
        Ok(kyiv()
            .astimezone(self.aware())
            .ok_or_else(overflow)?
            .local
            .ymd())
    }
}

/// `timedelta.total_seconds()` of microseconds.
fn total_seconds(us: i64) -> f64 {
    us as f64 / 1e6
}

/// `_timestamp(value)`: a provider time text (four day-first formats in Kyiv time, then ISO with
/// `Z`, which needs a date and a time), else `None`.
pub fn timestamp(value: Option<&PyValue>) -> Option<When> {
    let Some(PyValue::Str(text)) = value else {
        return None;
    };
    let text = py_text::strip(text);
    if text.is_empty() {
        return None;
    }
    if let Some(local) = FORMATS.iter().find_map(|f| py_datetime::strptime(text, f)) {
        return Some(When::kyiv(local));
    }
    let (local, offset) = py_datetime::fromisoformat(&text.replace('Z', "+00:00"))?;
    if !text.contains('T') && !text.contains(' ') {
        return None;
    }
    Some(match offset {
        None => When::kyiv(local),
        Some(0) => When::at(local, 0, Tz::Utc),
        Some(offset) => When::at(local, offset, Tz::Fixed),
    })
}

fn fresh(value: Option<&PyValue>, name: &str, now: &When, max_age: f64) -> Result<When, PyError> {
    let stale = || schedule_error(format!("{STALE} {name}"));
    let result = timestamp(value).ok_or_else(stale)?;
    if result.minus(now) > FUTURE_TOLERANCE_US || total_seconds(now.minus(&result)) > max_age {
        return Err(stale());
    }
    Ok(result)
}

/// `_day(value)`: a schedule day key (an int or a text of 1-12 ASCII digits) as Kyiv midnight,
/// with its Unix time.
fn day(value: Option<&PyValue>) -> Result<(When, i64), PyError> {
    let bad = || schedule_error(BAD_DAY);
    let digits = |t: &str| (1..=12).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_digit());
    let n = match value {
        Some(PyValue::Int(PyInt::Small(i))) if digits(&i.to_string()) => *i,
        Some(PyValue::Str(t)) if digits(t) => t.parse::<i64>().map_err(|_| bad())?,
        _ => return Err(bad()),
    };
    let at = kyiv().fromtimestamp(n, 0).ok_or_else(bad)?;
    let (h, mi, s, _) = at.local.time();
    if h != 0 || mi != 0 || s != 0 {
        return fail(NOT_MIDNIGHT);
    }
    Ok((When::at(at.local, at.offset, Tz::Kyiv), n))
}

/// `day + timedelta(days=n)` (fold 0) and `int(...timestamp())` of it.
fn later(day: &When, days: i64) -> Result<(When, i64), PyError> {
    let local = day.local.checked_add(days * py_datetime::DAY_US);
    let when = When::kyiv(local.ok_or_else(overflow)?);
    let unix = Naive(when.local.0 - when.offset).unix_us();
    Ok((when, unix.div_euclid(1_000_000)))
}

fn in_range(key: &str, low: u32, high: u32) -> bool {
    (low..=high).any(|n| n.to_string() == key)
}

/// `_GROUP.fullmatch(name)`: `GPV<n>.<n>` with positive decimal numbers.
pub fn is_group(name: &str) -> bool {
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let positive = |s: &str| !s.starts_with('0') && !s.is_empty() && digits(s);
    name.strip_prefix("GPV")
        .and_then(|rest| rest.split_once('.'))
        .is_some_and(|(a, b)| positive(a) && positive(b))
}

fn hours(value: &PyValue) -> Result<(), PyError> {
    let known = |v: &PyValue| matches!(v, PyValue::Str(s) if STATUSES.contains(&s.as_str()));
    match value {
        PyValue::Dict(map) if map.len() == 24 && map.keys().all(|k| in_range(k, 1, 24)) => {
            if map.values().all(known) {
                Ok(())
            } else {
                fail(BAD_HOURS)
            }
        }
        _ => fail(BAD_HOURS),
    }
}

fn groups(value: &PyValue) -> Result<(), PyError> {
    let map = match value {
        PyValue::Dict(map) if !map.is_empty() => map,
        _ => return fail(NO_GROUPS),
    };
    for (group, hourly) in map {
        if !is_group(group) {
            return fail(BAD_GROUP);
        }
        hours(hourly)?;
    }
    Ok(())
}

fn legend(name: &str, value: &PyValue) -> Result<(), PyError> {
    let PyValue::Dict(map) = value else {
        return fail(BAD_LEGEND);
    };
    for (key, item) in map {
        let valid = match name {
            "time_zone" => {
                in_range(key, 1, 24)
                    && matches!(item, PyValue::List(parts)
                        if parts.len() == 3 && parts.iter().all(|p| matches!(p, PyValue::Str(_))))
            }
            _ => {
                let key_ok = match name {
                    "sch_names" => is_group(key),
                    "time_type" => STATUSES.contains(&key.as_str()),
                    _ => in_range(key, 1, 7),
                };
                key_ok && matches!(item, PyValue::Str(_))
            }
        };
        if !valid {
            return fail(BAD_LEGEND);
        }
    }
    Ok(())
}

fn truthy(value: Option<&PyValue>) -> bool {
    value.is_some_and(PyValue::truthy)
}

/// `map.get(a) or map.get(b)`.
fn either<'a>(map: &'a IndexMap<String, PyValue>, a: &str, b: &str) -> Option<&'a PyValue> {
    let first = map.get(a);
    if truthy(first) { first } else { map.get(b) }
}

fn dict_of(value: Option<&PyValue>) -> Option<&IndexMap<String, PyValue>> {
    match value {
        Some(PyValue::Dict(map)) => Some(map),
        _ => None,
    }
}

/// What `parse_schedule` returns: a `Snapshot` without streets or an address catalogue, with
/// `fetched_at` = `now` and `source_update` = the provider's publication time.
#[derive(Clone, Debug, PartialEq)]
pub struct FallbackSnapshot {
    pub fetched_at: When,
    pub preset: IndexMap<String, PyValue>,
    pub fact: IndexMap<String, PyValue>,
    pub messages: PyValue,
    /// `previous["flags"]` as given (a dict from any stored snapshot).
    pub flags: PyValue,
    pub current_week_day_index: PyValue,
    pub source_update: String,
}

impl FallbackSnapshot {
    /// scraper-rs's `Snapshot`; its `flags` is a dict, so a `previous["flags"]` of another type
    /// (never stored by the service) is a `TypeError` here.
    pub fn snapshot(&self) -> Result<Snapshot, PyError> {
        let PyValue::Dict(flags) = &self.flags else {
            let message = format!(
                "Snapshot.flags must be a dict, not {}",
                self.flags.type_name()
            );
            return Err(PyError::new("TypeError", message));
        };
        Ok(Snapshot {
            fetched_at: self.fetched_at.instant(),
            streets: Vec::new(),
            preset: self.preset.clone(),
            fact: self.fact.clone(),
            messages: self.messages.clone(),
            flags: flags.clone(),
            current_week_day_index: self.current_week_day_index.clone(),
            source_update: PyValue::Str(self.source_update.clone()),
            address_catalog: PyValue::Null,
        })
    }
}

/// The first checks of `parse_schedule`: a source with a backup (its region and URL), then a
/// positive finite `maximum_age`.
pub fn check_arguments(
    source_id: &str,
    maximum_age: f64,
) -> Result<(&'static str, &'static str), PyError> {
    let found = fallback_source(source_id).ok_or_else(|| schedule_error(NO_FALLBACK))?;
    if !maximum_age.is_finite() || maximum_age <= 0.0 {
        return Err(PyError::new("ValueError", MAX_AGE));
    }
    Ok(found)
}

/// `parse_schedule(payload, source_id, previous, now=now, maximum_age=maximum_age)`: current,
/// complete GPV data of the source's region, checked against the previous snapshot (no
/// rollback, no lost groups), merged into its preset, flags and messages. `now` `None` is the
/// clock.
pub fn parse_schedule(
    payload: &PyValue,
    source_id: &str,
    previous: Option<&PyValue>,
    now: Option<When>,
    maximum_age: f64,
) -> Result<FallbackSnapshot, PyError> {
    let (region, url) = check_arguments(source_id, maximum_age)?;
    let now = match now {
        Some(now) => now,
        None => When::now()?,
    };
    let same_region = |map: &IndexMap<String, PyValue>| matches!(map.get("regionId"), Some(PyValue::Str(r)) if r == region);
    let payload = match payload {
        PyValue::Dict(map) if same_region(map) => map,
        _ => return fail(OTHER_REGION),
    };
    let status_ok = dict_of(payload.get("lastUpdateStatus")).is_some_and(|s| {
        matches!(s.get("ok"), Some(PyValue::Bool(true)))
            && matches!(s.get("status"), Some(PyValue::Str(t)) if t == "parsed")
            && s.get("code")
                .is_none_or(|c| py_ops::py_eq(c, &PyValue::Int(PyInt::Small(200))))
    });
    if !status_ok {
        return fail(FAILED_RUN);
    }
    let age = maximum_age;
    fresh(payload.get("lastUpdated"), "lastUpdated", &now, age)?;
    let fact = dict_of(payload.get("fact")).ok_or_else(|| schedule_error(NO_FACT))?;
    let provider_updated = fresh(
        either(fact, "update", "updateFact"),
        "fact.update",
        &now,
        age,
    )?;
    let empty = IndexMap::new();
    let previous = dict_of(previous).unwrap_or(&empty);
    let previous_fact = dict_of(previous.get("fact")).unwrap_or(&empty);
    let previous_updated = timestamp(previous.get("source_update"))
        .or_else(|| timestamp(either(previous_fact, "update", "updateFact")));
    if previous_updated.is_some_and(|p| provider_updated.minus(&p) < 0) {
        return fail(OLDER);
    }
    let (today, today_n) = day(fact.get("today"))?;
    if today.local.ymd() != now.kyiv_date()? {
        return fail(NOT_TODAY);
    }
    let fact_data = match fact.get("data") {
        Some(PyValue::Dict(map)) if !map.is_empty() => map,
        _ => return fail(NO_TODAY),
    };
    let mut accepted: IndexMap<String, PyValue> = IndexMap::new();
    for (key, groups_of_day) in fact_data {
        let (at, n) = day(Some(&PyValue::Str(key.clone())))?;
        let tomorrow = later(&today, 1)?.0;
        let date = at.local.ymd();
        if date != today.local.ymd() && date != tomorrow.local.ymd() {
            continue;
        }
        groups(groups_of_day)?;
        accepted.insert(n.to_string(), groups_of_day.clone());
    }
    if !accepted.contains_key(&today_n.to_string()) {
        return fail(NO_TODAY);
    }
    if let Some(previous_days) = dict_of(previous_fact.get("data")) {
        for (offset, label) in [(0, "сьогодні"), (1, "завтра")] {
            let key = if offset == 0 {
                today_n
            } else {
                later(&today, offset)?.1
            }
            .to_string();
            let kept = dict_of(accepted.get(&key));
            let lost = |before: &IndexMap<String, PyValue>| {
                !before
                    .keys()
                    .all(|g| kept.is_some_and(|k| k.contains_key(g)))
            };
            if dict_of(previous_days.get(&key)).is_some_and(lost) {
                return Err(schedule_error(format!("{LOST_GROUPS} {label}")));
            }
        }
    }
    let mut fact = fact.clone();
    fact.insert("data".into(), PyValue::Dict(accepted));
    fact.insert("today".into(), PyValue::Int(PyInt::Small(today_n)));
    let mut preset = dict_of(previous.get("preset")).cloned().unwrap_or_default();
    merge_preset(&mut preset, payload.get("preset"), &now, maximum_age)?;
    preset.shift_remove("address_catalog");
    let updated = provider_updated.iso();
    let source = [
        ("kind", "fallback"),
        ("name", "outage-data-ua"),
        ("url", url),
        ("updated_at", &updated),
    ];
    let text = |(k, v): &(&str, &str)| (k.to_string(), PyValue::Str(v.to_string()));
    preset.insert(
        "schedule_source".into(),
        PyValue::Dict(source.iter().map(text).collect()),
    );
    let kept = |key: &str, default: PyValue| previous.get(key).cloned().unwrap_or(default);
    Ok(FallbackSnapshot {
        fetched_at: now,
        preset,
        fact,
        messages: kept("messages", PyValue::List(Vec::new())),
        flags: kept("flags", PyValue::Dict(IndexMap::new())),
        current_week_day_index: kept("current_week_day_index", PyValue::Null),
        source_update: updated,
    })
}

/// The weekly template and its legends from `payload["preset"]` merged into the retained preset.
fn merge_preset(
    preset: &mut IndexMap<String, PyValue>,
    incoming: Option<&PyValue>,
    now: &When,
    maximum_age: f64,
) -> Result<(), PyError> {
    let incoming = match incoming {
        None | Some(PyValue::Null) => return Ok(()),
        Some(PyValue::Dict(map)) => map,
        Some(_) => return fail(BAD_WEEKLY),
    };
    let weekly = incoming.get("data");
    let published = truthy(weekly);
    if let Some(weekly) = weekly.filter(|w| w.truthy()) {
        let published_at = either(incoming, "updateFact", "update");
        let updated = fresh(published_at, "preset.updateFact", now, maximum_age)?;
        let previous_weekly = preset.get("data");
        let previous_updated = timestamp(either(preset, "updateFact", "update"));
        if truthy(previous_weekly) && previous_updated.is_some_and(|p| updated.minus(&p) < 0) {
            return fail(OLDER_WEEKLY);
        }
        let PyValue::Dict(weekly) = weekly else {
            return fail(BAD_WEEKLY);
        };
        let lost =
            |before: &IndexMap<String, PyValue>| !before.keys().all(|g| weekly.contains_key(g));
        if dict_of(previous_weekly).is_some_and(lost) {
            return fail(LOST_WEEKLY);
        }
        let week =
            |d: &IndexMap<String, PyValue>| d.len() == 7 && d.keys().all(|k| in_range(k, 1, 7));
        for (group, days) in weekly {
            match days {
                PyValue::Dict(d) if is_group(group) && week(d) => d.values().try_for_each(hours)?,
                _ => return fail(BAD_WEEKLY_GROUP),
            }
        }
        preset.shift_remove("updateFact");
        preset.shift_remove("update");
    }
    for (key, value) in incoming {
        if !PRESET_KEYS.split(' ').any(|k| k == key)
            || matches!(value, PyValue::Null)
            || (key == "data" && !value.truthy())
            || (matches!(key.as_str(), "updateFact" | "update") && !published)
        {
            continue;
        }
        if LEGENDS.split(' ').any(|k| k == key) {
            legend(key, value)?;
        }
        preset.insert(key.clone(), value.clone());
    }
    Ok(())
}

/// `json.dumps(value, ensure_ascii=False, separators=(",", ":"))`: dict order kept, Python float
/// text, `NaN`/`Infinity`; `RecursionError` past CPython's 2998 nested containers.
pub fn dumps(value: &PyValue) -> Result<String, PyError> {
    enum Item<'a> {
        Value(&'a PyValue, usize),
        Text(&'static str),
        Key(&'a str),
    }
    let mut out = String::new();
    let mut stack = vec![Item::Value(value, 0)];
    while let Some(item) = stack.pop() {
        let (value, depth) = match item {
            Item::Text(t) => {
                out.push_str(t);
                continue;
            }
            Item::Key(k) => {
                py_httpx::json_str(k, &mut out);
                out.push(':');
                continue;
            }
            Item::Value(value, depth) => (value, depth),
        };
        match value {
            PyValue::Null => out.push_str("null"),
            PyValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            PyValue::Int(i) => out.push_str(&i.to_string()),
            PyValue::Float(x) => out.push_str(&py_codecs::json::json_float(*x)),
            PyValue::Str(s) => py_httpx::json_str(s, &mut out),
            PyValue::List(_) | PyValue::Dict(_) if depth == py_json::MAX_DEPTH => {
                let message = "maximum recursion depth exceeded while encoding a JSON object";
                return Err(PyError::new("RecursionError", message));
            }
            PyValue::List(items) => {
                out.push('[');
                stack.push(Item::Text("]"));
                for (i, item) in items.iter().enumerate().rev() {
                    stack.push(Item::Value(item, depth + 1));
                    if i > 0 {
                        stack.push(Item::Text(","));
                    }
                }
            }
            PyValue::Dict(map) => {
                out.push('{');
                stack.push(Item::Text("}"));
                for (i, (k, v)) in map.iter().enumerate().rev() {
                    stack.push(Item::Value(v, depth + 1));
                    stack.push(Item::Key(k));
                    if i > 0 {
                        stack.push(Item::Text(","));
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Where `fetch_payload` sends its request and reads the environment: `transport` replaces the
/// route `provider_http_options` would choose (tests); `ssl_env` is what `prepare_ssl_context`
/// reads. [`FetchEnv::default`] is the process's.
#[derive(Clone)]
pub struct FetchEnv {
    pub transport: Option<Arc<dyn Transport>>,
    pub ssl_env: Env,
    /// Where `prepare_ssl_context` reads certificate files (rust/app: its tracked pool).
    pub blocking: blocking_pool::BlockingPool,
}

impl Default for FetchEnv {
    fn default() -> Self {
        FetchEnv {
            transport: None,
            ssl_env: py_ssl::process_env(),
            blocking: Default::default(),
        }
    }
}

/// A class name as `PyError` keeps it (each name once for the process).
fn class_name(class: &str) -> &'static str {
    static NAMES: OnceLock<Mutex<Vec<&'static str>>> = OnceLock::new();
    let mut names = lock(NAMES.get_or_init(Mutex::default));
    if let Some(name) = names.iter().find(|n| **n == class) {
        return name;
    }
    let name: &'static str = Box::leak(class.to_string().into_boxed_str());
    names.push(name);
    name
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The `except (httpx.HTTPError, TimeoutError, ValueError, UnicodeError)` of `_fetch_payload`.
fn caught(e: ProxyError) -> PyError {
    if ["HTTPError", "TimeoutError", "ValueError", "UnicodeError"]
        .iter()
        .any(|base| e.is_a(base))
    {
        fetch_error(LOAD_FAILED)
    } else {
        PyError::new(class_name(&e.class), e.message)
    }
}

fn caught_py(e: PyError) -> PyError {
    caught(ProxyError::new(e.class, e.message))
}

/// `_fetch_payload(source_id, settings)`: one GET of the source's pinned file, without
/// redirects or compression, at most 4 MiB, within `min(request_timeout, 20)` seconds, decoded
/// by `json.loads`.
pub async fn fetch_payload(
    source_id: &str,
    settings: &Settings,
    env: &FetchEnv,
) -> Result<PyValue, PyError> {
    let (_, url) = fallback_source(source_id).ok_or_else(|| schedule_error(NO_FALLBACK))?;
    let given = settings.request_timeout;
    // `min(given, 20.0)`: NaN stays NaN.
    let timeout = if 20.0 < given { 20.0 } else { given };
    if !timeout.is_finite() || timeout <= 0.0 {
        let message = "request_timeout має бути додатним скінченним числом";
        return Err(PyError::new("ValueError", message));
    }
    let limit = Duration::try_from_secs_f64(timeout).unwrap_or(Duration::MAX);
    let data = match tokio::time::timeout(limit, download(url, settings, env, timeout)).await {
        Err(_) => return Err(fetch_error(LOAD_FAILED)),
        Ok(data) => data?,
    };
    if env.transport.is_some() {
        return py_codecs::json::loads_bytes(&data).map_err(caught_py);
    }
    env.blocking
        .run(move || py_codecs::json::loads_bytes(&data).map_err(caught_py))
        .await
        .map_err(|e| PyError::new("RuntimeError", e.to_string()))?
}

async fn download(
    url: &str,
    settings: &Settings,
    env: &FetchEnv,
    timeout: f64,
) -> Result<Vec<u8>, PyError> {
    let options =
        provider_http_options(Some(settings), env.transport.clone(), true).map_err(caught)?;
    let trust_env = match &options {
        Options::Transport { trust_env, .. } | Options::Direct { trust_env } => *trust_env,
        Options::Proxy { .. } => false,
    };
    let (ssl_env, pool) = (env.ssl_env.clone(), &env.blocking);
    let ctx = prepare_ssl_context_on(pool, VerifyArg::Bool(true), None, trust_env, ssl_env)
        .await
        .map_err(caught_py)?;
    let transport = options.transport(verify_of(&ctx)).map_err(caught)?;
    let headers = [
        ("Accept", "application/json"),
        ("Accept-Encoding", "identity"),
    ];
    let headers = [headers[0], headers[1], ("User-Agent", "dtek-data-api/1.0")];
    let headers: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let t = Some(timeout);
    let timeouts = Timeouts {
        connect: t,
        read: t,
        write: t,
        pool: t,
    };
    let client = ProxyClient::new(transport, Some(&headers), timeouts, false);
    let mut response = client
        .stream("GET", url, None, None)
        .await
        .map_err(caught)?;
    response.raise_for_status().map_err(caught)?;
    let head = Response::new(response.status, response.headers.clone(), Vec::new()).py_headers();
    let encoding = head
        .get("Content-Encoding")
        .unwrap_or_else(|| "identity".into());
    if py_case::lower(py_text::strip(&encoding)) != "identity" {
        return Err(fetch_error(COMPRESSED));
    }
    let length = head.get("Content-Length").unwrap_or_else(|| "0".into());
    let too_long = match py_text::parse_int(&length) {
        Err(_) => return Err(fetch_error(LOAD_FAILED)),
        Ok(PyInt::Small(n)) => n > MAX_RESPONSE_BYTES as i64,
        Ok(PyInt::Big(text)) => !text.starts_with('-'),
    };
    if too_long {
        return Err(fetch_error(TOO_LARGE));
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.next_bytes(Some(65536)).await.map_err(caught)? {
        if data.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(fetch_error(TOO_LARGE));
        }
        data.extend(chunk);
    }
    Ok(data)
}

/// The cache's clock (`time.time`).
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// `uuid4().hex`.
pub fn uuid4_hex() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        bytes = jiff::Timestamp::now().as_nanosecond().to_le_bytes();
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What a cache reads and sends besides its database: the clock (`None`: `time.time`), the
/// reservation tokens and the fetch's environment.
#[derive(Clone)]
pub struct CacheEnv {
    pub clock: Clock,
    pub token: Arc<dyn Fn() -> String + Send + Sync>,
    pub fetch: FetchEnv,
}

impl Default for CacheEnv {
    fn default() -> Self {
        CacheEnv {
            clock: Arc::new(super::pinned::now_secs),
            token: Arc::new(uuid4_hex),
            fetch: FetchEnv::default(),
        }
    }
}

/// A `schedule_fallback_cache` row as `dict(row)`: the columns in table order (empty: no row).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row(pub Vec<(String, Cell)>);

impl Row {
    pub fn get(&self, name: &str) -> Option<&Cell> {
        self.0.iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }
}

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS schedule_fallback_cache (
                source_id TEXT PRIMARY KEY,
                attempt_token TEXT NOT NULL,
                last_attempt REAL NOT NULL,
                not_before REAL NOT NULL,
                payload TEXT,
                payload_fetched_at REAL,
                last_error TEXT
            )";

/// `_reserve`'s upsert (the original's statement, joined into one line).
const RESERVE: &str = "INSERT INTO schedule_fallback_cache (source_id,attempt_token,last_attempt,not_before) VALUES(?,?,?,?) ON CONFLICT(source_id) DO UPDATE SET attempt_token=excluded.attempt_token, last_attempt=excluded.last_attempt,not_before=excluded.not_before";
/// `_finish`'s update (the original's statement, joined into one line).
const FINISH: &str = "UPDATE schedule_fallback_cache SET not_before=MAX(not_before,?),last_error=?, payload=CASE WHEN ? IS NULL THEN payload ELSE ? END, payload_fetched_at=CASE WHEN ? IS NULL THEN payload_fetched_at ELSE ? END WHERE source_id=? AND attempt_token=?";

/// `SELECT * FROM schedule_fallback_cache WHERE source_id=?`.
pub fn select_row(conn: &rusqlite::Connection, source_id: &str) -> Result<Option<Row>, PyError> {
    let mut statement = conn
        .prepare("SELECT * FROM schedule_fallback_cache WHERE source_id=?")
        .map_err(sqlite_error)?;
    let names: Vec<String> = statement
        .column_names()
        .iter()
        .map(|s| s.to_string())
        .collect();
    let mut rows = statement.query([source_id]).map_err(sqlite_error)?;
    let Some(row) = rows.next().map_err(sqlite_error)? else {
        return Ok(None);
    };
    let mut cells = Vec::with_capacity(names.len());
    for (i, name) in names.into_iter().enumerate() {
        cells.push((name, row.get::<_, Cell>(i).map_err(sqlite_error)?));
    }
    Ok(Some(Row(cells)))
}

/// `now < row["not_before"]`.
fn before(now: f64, cell: Option<&Cell>) -> Result<bool, PyError> {
    match cell {
        Some(Cell::Real(x)) => Ok(now < *x),
        Some(Cell::Integer(i)) => Ok(now < *i as f64),
        other => {
            let name = match other {
                Some(Cell::Text(_)) => "str",
                Some(Cell::Blob(_)) => "bytes",
                _ => "NoneType",
            };
            let message = format!("'<' not supported between instances of 'float' and '{name}'");
            Err(PyError::new("TypeError", message))
        }
    }
}

/// `_payload(row)`: the stored JSON.
fn stored_payload(row: &Row) -> Result<PyValue, PyError> {
    let damaged = |e: PyError| {
        if e.class == "RecursionError" {
            e
        } else {
            fetch_error(DAMAGED)
        }
    };
    match row.get("payload") {
        None | Some(Cell::Null) => Err(fetch_error(NOT_LOADED)),
        Some(Cell::Text(text)) => py_value::loads(text).map_err(|e| match e {
            py_value::DecodeError::Json(_) => fetch_error(DAMAGED),
            py_value::DecodeError::Other(e) => damaged(e),
        }),
        Some(Cell::Blob(bytes)) => py_codecs::json::loads_bytes(bytes).map_err(damaged),
        Some(_) => Err(fetch_error(DAMAGED)),
    }
}

struct Task {
    id: u64,
    cancel: watch::Sender<bool>,
    done: watch::Receiver<bool>,
}

/// `ScheduleFallbackCache(db, clock=...)`: one durable regional GET reservation shared by all
/// users and processes on the database. A reservation is committed before the request; failures
/// and cancellation keep its cooldown; the stored raw JSON is revalidated for every caller.
pub struct ScheduleFallbackCache {
    db: Arc<Database>,
    env: CacheEnv,
    tasks: Mutex<Vec<Task>>,
    next: AtomicU64,
}

/// Removes a background task from the cache's set when its future ends or is dropped
/// (`_finished_task`).
struct Finished {
    cache: Arc<ScheduleFallbackCache>,
    id: u64,
    done: watch::Sender<bool>,
}

impl Drop for Finished {
    fn drop(&mut self) {
        lock(&self.cache.tasks).retain(|t| t.id != self.id);
        self.done.send_replace(true);
    }
}

/// Finishes a reservation as cancelled when the refresh is dropped mid-request.
struct CancelGuard<'a> {
    cache: &'a ScheduleFallbackCache,
    source_id: &'a str,
    token: &'a str,
    armed: bool,
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let (cache, token) = (self.cache, self.token);
            let _ = cache.finish(self.source_id, token, None, Some(CANCELLED));
        }
    }
}

impl ScheduleFallbackCache {
    /// `ScheduleFallbackCache(db)`: creates the table in one transaction.
    pub fn new(db: Arc<Database>) -> Result<Arc<Self>, PyError> {
        Self::with_env(db, CacheEnv::default())
    }

    pub fn with_env(db: Arc<Database>, env: CacheEnv) -> Result<Arc<Self>, PyError> {
        db.transaction(|conn| conn.execute(SCHEMA, []).map_err(sqlite_error))?;
        Ok(Arc::new(ScheduleFallbackCache {
            db,
            env,
            tasks: Mutex::default(),
            next: AtomicU64::new(0),
        }))
    }

    /// The database the cache was given.
    pub fn database(&self) -> &Arc<Database> {
        &self.db
    }

    /// `_reserve(source_id)`: the row before, and the new token, or `None` during the cooldown.
    pub fn reserve(&self, source_id: &str) -> Result<(Row, Option<String>), PyError> {
        self.db.transaction(|conn| {
            let now = (self.env.clock)();
            let row = select_row(conn, source_id)?;
            if let Some(row) = &row
                && before(now, row.get("not_before"))?
            {
                return Ok((row.clone(), None));
            }
            let token = (self.env.token)();
            let next = now + MIN_REQUEST_INTERVAL;
            let args = rusqlite::params![source_id, token, now, next];
            conn.execute(RESERVE, args).map_err(sqlite_error)?;
            Ok((row.unwrap_or_default(), Some(token)))
        })
    }

    fn read(&self, source_id: &str) -> Result<Row, PyError> {
        self.db
            .read(|conn| Ok(select_row(conn, source_id)?.unwrap_or_default()))
    }

    /// `_finish(source_id, token, payload=..., error=...)`: whether the reservation was still
    /// this token's.
    pub fn finish(
        &self,
        source_id: &str,
        token: &str,
        payload: Option<&str>,
        error: Option<&str>,
    ) -> Result<bool, PyError> {
        self.db.transaction(|conn| {
            let now = (self.env.clock)();
            let (next, p) = (now + MIN_REQUEST_INTERVAL, payload);
            let args = rusqlite::params![next, error, p, p, p, now, source_id, token];
            Ok(conn.execute(FINISH, args).map_err(sqlite_error)? > 0)
        })
    }

    fn parse(
        &self,
        payload: &PyValue,
        source_id: &str,
        settings: &Settings,
        previous: Option<&PyValue>,
    ) -> Result<FallbackSnapshot, PyError> {
        let now = When::from_timestamp((self.env.clock)())?;
        let max_age = settings.schedule_fallback_max_age_seconds;
        parse_schedule(payload, source_id, previous, Some(now), max_age)
    }

    fn cached(
        &self,
        source_id: &str,
        settings: &Settings,
        previous: Option<&PyValue>,
    ) -> Result<FallbackSnapshot, PyError> {
        let payload = stored_payload(&self.read(source_id)?)?;
        self.parse(&payload, source_id, settings, previous)
    }

    /// `fetch(source_id, settings, previous)`: the stored copy during the cooldown; otherwise a
    /// reservation, then the stored copy (refreshed in a background task) or, without a usable
    /// one, the result of the request.
    pub async fn fetch(
        self: &Arc<Self>,
        source_id: &str,
        settings: Arc<Settings>,
        previous: Option<PyValue>,
    ) -> Result<FallbackSnapshot, PyError> {
        if fallback_source(source_id).is_none() {
            return Err(schedule_error(NO_FALLBACK));
        }
        if !settings.schedule_fallback_enabled {
            return Err(fetch_error(DISABLED));
        }
        let (row, token) = self.reserve(source_id)?;
        let Some(token) = token else {
            return self.cached(source_id, &settings, previous.as_ref());
        };
        let cached = match stored_payload(&row)
            .and_then(|p| self.parse(&p, source_id, &settings, previous.as_ref()))
        {
            Ok(snapshot) => Some(snapshot),
            Err(e) if e.class == "FetchError" || is_parse_error(e.class) => None,
            Err(e) => return Err(e),
        };
        let Some(cached) = cached else {
            return self
                .refresh(source_id, &settings, previous.as_ref(), &row, &token)
                .await;
        };
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (done_tx, done) = watch::channel(false);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let finished = Finished {
            cache: Arc::clone(self),
            id,
            done: done_tx,
        };
        let source_id = source_id.to_string();
        let mut tasks = lock(&self.tasks);
        tokio::spawn(async move {
            let cache = Arc::clone(&finished.cache);
            let inline = cache.env.fetch.transport.is_some();
            // The last valid payload survives a failed refresh; `aclose()` cancels cooperatively
            // so reservation cleanup runs outside `Drop` (and on `blocking` in live mode).
            tokio::select! {
                _ = cache.refresh(&source_id, &settings, previous.as_ref(), &row, &token) => {}
                () = async { let _ = cancel_rx.wait_for(|c| *c).await; } => {
                    if inline {
                        let _ = cache.finish(&source_id, &token, None, Some(CANCELLED));
                    } else {
                        let db_cache = Arc::clone(&cache);
                        let (sid, tok) = (source_id.clone(), token.clone());
                        let _ = cache
                            .env
                            .fetch
                            .blocking
                            .run(move || db_cache.finish(&sid, &tok, None, Some(CANCELLED)))
                            .await;
                    }
                }
            }
            drop(finished);
        });
        tasks.push(Task {
            id,
            cancel: cancel_tx,
            done,
        });
        Ok(cached)
    }

    /// `len(cache._tasks)`: background refreshes still running.
    pub fn tasks(&self) -> usize {
        lock(&self.tasks).len()
    }

    /// `aclose()`: cancels the background refreshes and waits for them.
    pub async fn aclose(&self) {
        let tasks: Vec<(watch::Sender<bool>, watch::Receiver<bool>)> = lock(&self.tasks)
            .iter()
            .map(|t| (t.cancel.clone(), t.done.clone()))
            .collect();
        for (cancel, _) in &tasks {
            cancel.send_replace(true);
        }
        for (_, mut done) in tasks {
            let _ = done.wait_for(|d| *d).await;
        }
    }

    async fn refresh(
        &self,
        source_id: &str,
        settings: &Settings,
        previous: Option<&PyValue>,
        row: &Row,
        token: &str,
    ) -> Result<FallbackSnapshot, PyError> {
        let mut guard = CancelGuard {
            cache: self,
            source_id,
            token,
            armed: true,
        };
        let outcome = self
            .refresh_once(source_id, settings, previous, row, token)
            .await;
        guard.armed = false;
        let exc = match outcome {
            Ok(snapshot) => return Ok(snapshot),
            Err(exc) => exc,
        };
        let text: String = exc.message.chars().take(1000).collect();
        self.finish(source_id, token, None, Some(&text))?;
        // A failed refresh may still have a useful previously downloaded payload.
        match self.cached(source_id, settings, previous) {
            Ok(snapshot) => Ok(snapshot),
            Err(e) if e.class == "FetchError" || is_parse_error(e.class) => Err(exc),
            Err(e) => Err(e),
        }
    }

    async fn refresh_once(
        &self,
        source_id: &str,
        settings: &Settings,
        previous: Option<&PyValue>,
        row: &Row,
        token: &str,
    ) -> Result<FallbackSnapshot, PyError> {
        let payload = fetch_payload(source_id, settings, &self.env.fetch).await?;
        // A known complete backup is not replaced by a partial or regressed publication.
        if !matches!(row.get("payload"), None | Some(Cell::Null)) {
            self.parse(&payload, source_id, settings, Some(&stored_payload(row)?))?;
        }
        let snapshot = self.parse(&payload, source_id, settings, previous)?;
        let encoded = dumps(&payload)?;
        if !self.finish(source_id, token, Some(&encoded), None)? {
            return self.cached(source_id, settings, previous);
        }
        Ok(snapshot)
    }
}

/// The process-wide cache of [`fetch_schedule`] (`_default_cache`).
#[derive(Default)]
pub struct DefaultCache(Mutex<Option<Arc<ScheduleFallbackCache>>>);

impl DefaultCache {
    /// The cache in the slot (`_default_cache`).
    pub fn get(&self) -> Option<Arc<ScheduleFallbackCache>> {
        lock(&self.0).clone()
    }

    /// `_default_cache = cache`.
    pub fn set(&self, cache: Option<Arc<ScheduleFallbackCache>>) {
        *lock(&self.0) = cache;
    }
}

/// `fetch_schedule(source_id, settings, previous)`: the compatibility wrapper over a
/// process-wide cache on `Database(":memory:")`.
pub async fn fetch_schedule(
    source_id: &str,
    settings: Arc<Settings>,
    previous: Option<PyValue>,
) -> Result<FallbackSnapshot, PyError> {
    static DEFAULT: OnceLock<DefaultCache> = OnceLock::new();
    let slot = DEFAULT.get_or_init(DefaultCache::default);
    fetch_schedule_in(slot, CacheEnv::default(), source_id, settings, previous).await
}

/// [`fetch_schedule`] over `slot`, creating its cache with `env` when it is empty.
pub async fn fetch_schedule_in(
    slot: &DefaultCache,
    env: CacheEnv,
    source_id: &str,
    settings: Arc<Settings>,
    previous: Option<PyValue>,
) -> Result<FallbackSnapshot, PyError> {
    if fallback_source(source_id).is_none() {
        return Err(schedule_error(NO_FALLBACK));
    }
    let cache = {
        let mut held = lock(&slot.0);
        match &*held {
            Some(cache) => Arc::clone(cache),
            None => {
                let db = Arc::new(Database::open(":memory:", DEFAULT_SOURCE)?);
                let cache = ScheduleFallbackCache::with_env(db, env)?;
                *held = Some(Arc::clone(&cache));
                cache
            }
        }
    };
    cache.fetch(source_id, settings, previous).await
}
