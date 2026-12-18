//! The typed Rust API of the port of `app/mykolaiv.py` (GLOSSARY names): the Mykolaivoblenergo
//! open API adapter. [`MykolaivAdapter::parse`] turns the five endpoints' JSON into a scraper
//! [`Snapshot`]; [`MykolaivFetcher`] fetches them (directly, then through the configured proxy,
//! then through the UA pool). Depend with
//! `mykolaiv-rs = { path = "../mykolaiv-rs", features = ["port-only"] }`.
//!
//! Errors of the parser are [`PyError`]s: `ParseError` (a `ValueError`) with the original's
//! message, `OverflowError` where a date leaves the years 1..=9999, `RecursionError` for JSON
//! nested past CPython's limit. Errors of the fetcher are proxy-rs [`ProxyError`]s.

mod fetcher;

use std::collections::HashSet;

use indexmap::IndexMap;
use py_datetime::{Aware, DAY_US, Naive, OUT_OF_RANGE, Zone};
pub use py_value::{PyError, PyInt, PyValue};
pub use scraper_rs::port::api::{Snapshot, source_tz};

pub use fetcher::{MykolaivEnv, MykolaivFetcher, NowFn, json_dumps, urljoin};
pub use fetchers_rs::port::api::{FetchResult, Fetcher, ProxyError, Settings};

/// `ENDPOINTS`: the payload key of each endpoint and its path on the provider's origin.
pub const ENDPOINTS: [(&str, &str); 5] = [
    ("gpv", "/api/outage-queue/by-type/3"),
    ("gav", "/api/outage-queue/by-type/1"),
    ("sgav", "/api/outage-queue/by-type/2"),
    ("time_series", "/api/schedule/time-series"),
    ("schedules", "/api/v2/schedule/active"),
];
/// `STATUS_TYPES`: the provider's cell types and the stored slot statuses.
pub const STATUS_TYPES: [(&str, &str); 4] = [
    ("ENABLE", "yes"),
    ("OFF", "planned_off"),
    ("SURE_OFF", "actual_off"),
    ("PROBABLY_OFF", "maybe"),
];
/// `STATUS_NAMES`: the legend of the slot statuses (`preset.time_type`).
pub const STATUS_NAMES: [(&str, &str); 4] = [
    ("yes", "Світло є"),
    ("planned_off", "Заплановане відключення"),
    ("actual_off", "Актуальне відключення"),
    ("maybe", "Електропостачання можливе"),
];
/// The default `url` of `MykolaivFetcher.fetch`.
pub const DEFAULT_URL: &str = "https://off.energy.mk.ua/";
/// The queue lists: payload key, code prefix, `type_id`, label of the message.
const QUEUES: [(&str, &str, i64, &str); 3] = [
    ("gpv", "GPV", 3, "ГПВ"),
    ("gav", "GAV", 1, "ГАВ"),
    ("sgav", "SGAV", 2, "СГАВ"),
];

/// `None`, for a missing key read with `.get`.
static NONE: PyValue = PyValue::Null;

/// `ParseError(f"Миколаївобленерго: {text}")`.
fn failure(text: impl std::fmt::Display) -> PyError {
    PyError::new("ParseError", format!("Миколаївобленерго: {text}"))
}

fn overflow() -> PyError {
    PyError::new("OverflowError", OUT_OF_RANGE)
}

/// The `tzinfo` object of a datetime the module makes. Which object it is decides how two
/// datetimes compare: with the same object, by their local fields (fold ignored); otherwise by
/// the UTC instant. `fromisoformat` gives `timezone.utc` (one object) for a zero offset and a new
/// `timezone` for any other; a naive time gets `source_tz()` (one cached `ZoneInfo`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TzKind {
    Zone,
    Utc,
    Fixed,
}

/// An aware `datetime` of the module and its `tzinfo` object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DateTime {
    pub at: Aware,
    pub tz: TzKind,
}

impl DateTime {
    /// `isoformat()`.
    pub fn iso(&self) -> String {
        self.at.iso()
    }

    /// `self > other`.
    pub fn gt(&self, other: &DateTime) -> bool {
        if self.tz == TzKind::Zone && other.tz == TzKind::Zone {
            self.at.local > other.at.local
        } else {
            self.at.local.0 - self.at.offset > other.at.local.0 - other.at.offset
        }
    }

    /// `astimezone(source_tz())`: the same value when it is in that zone already.
    pub fn to_zone(&self) -> Result<Aware, PyError> {
        if self.tz == TzKind::Zone {
            return Ok(self.at);
        }
        Zone(source_tz()).astimezone(self.at).ok_or_else(overflow)
    }

    /// `astimezone(timezone.utc)`.
    pub fn to_utc(&self) -> Result<Aware, PyError> {
        if self.tz == TzKind::Utc {
            return Ok(self.at);
        }
        let local = self.at.utc().ok_or_else(overflow)?;
        Ok(Aware { local, offset: 0 })
    }

    /// `datetime.now(timezone.utc)` at `now`.
    pub fn now(now: jiff::Timestamp) -> Result<DateTime, PyError> {
        let local = Naive::from_unix_us(now.as_microsecond()).ok_or_else(overflow)?;
        Ok(DateTime {
            at: Aware { local, offset: 0 },
            tz: TzKind::Utc,
        })
    }
}

/// `_rows(payload, key)`: the list of objects under `key`.
pub fn rows<'a>(
    payload: &'a IndexMap<String, PyValue>,
    key: &str,
) -> Result<&'a [PyValue], PyError> {
    match payload.get(key) {
        Some(PyValue::List(items)) if items.iter().all(|r| matches!(r, PyValue::Dict(_))) => {
            Ok(items)
        }
        _ => Err(failure(format!("{key} має бути масивом об’єктів"))),
    }
}

/// `_id(value)`: a positive decimal id of at most 18 ASCII digits, without leading zeros.
pub fn id(value: &PyValue) -> Result<String, PyError> {
    let raw = value.py_str();
    let digits = !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit());
    match raw.parse::<i64>() {
        Ok(n) if digits && raw.len() <= 18 && n > 0 && !matches!(value, PyValue::Bool(_)) => {
            Ok(n.to_string())
        }
        _ => Err(failure(format!("некоректний ID {}", value.repr()))),
    }
}

/// `_datetime(value)`: an ISO date-time with `Z` read as `+00:00`; a naive one in `source_tz()`.
pub fn datetime(value: &PyValue) -> Result<DateTime, PyError> {
    let bad = || failure(format!("некоректна дата {}", value.repr()));
    let PyValue::Str(text) = value else {
        return Err(bad());
    };
    let (local, offset) =
        py_datetime::fromisoformat_checked(&text.replace('Z', "+00:00")).map_err(|_| bad())?;
    Ok(match offset {
        None => DateTime {
            at: Zone(source_tz()).localize(local),
            tz: TzKind::Zone,
        },
        // The C parser gives `timezone.utc` when the whole seconds of the offset are zero.
        Some(offset) if offset.abs() < 1_000_000 => DateTime {
            at: Aware { local, offset: 0 },
            tz: TzKind::Utc,
        },
        Some(offset) => DateTime {
            at: Aware { local, offset },
            tz: TzKind::Fixed,
        },
    })
}

/// `_minute(value)`: `"HH:MM:SS"` on a half hour, as minutes since midnight.
pub fn minute(value: &PyValue) -> Result<i64, PyError> {
    let bad = || failure(format!("некоректний проміжок {}", value.repr()));
    let PyValue::Str(text) = value else {
        return Err(bad());
    };
    let parts: Vec<i64> = text
        .split(':')
        .map(|part| match py_text::parse_int(part) {
            Ok(PyInt::Small(n)) => Ok(n),
            _ => Err(bad()),
        })
        .collect::<Result<_, _>>()?;
    match parts[..] {
        [hour, minute, 0] if (0..24).contains(&hour) && (minute == 0 || minute == 30) => {
            Ok(hour * 60 + minute)
        }
        _ => Err(bad()),
    }
}

/// `value == number` for a value from JSON.
fn eq_int(value: Option<&PyValue>, number: i64) -> bool {
    match value {
        Some(PyValue::Bool(b)) => i64::from(*b) == number,
        Some(PyValue::Int(PyInt::Small(i))) => *i == number,
        Some(PyValue::Float(x)) => *x == number as f64,
        _ => false,
    }
}

/// `int(datetime.combine(date, time(), source_tz()).timestamp())` of the date of `local`.
fn midnight(local: Naive) -> i64 {
    let midnight = Naive(local.0.div_euclid(DAY_US) * DAY_US);
    let at = Zone(source_tz()).localize(midnight);
    (at.local.unix_us() - at.offset) / 1_000_000
}

/// `date.isoweekday()` of the date of `local` (0001-01-01 was a Monday).
fn isoweekday(local: Naive) -> i64 {
    local.0.div_euclid(DAY_US).rem_euclid(7) + 1
}

/// A dict of strings.
fn dict<K: Into<String>, V: Into<String>>(pairs: impl IntoIterator<Item = (K, V)>) -> PyValue {
    PyValue::Dict(
        pairs
            .into_iter()
            .map(|(k, v)| (k.into(), PyValue::Str(v.into())))
            .collect(),
    )
}

/// What `MykolaivAdapter.parse` returns: the [`Snapshot`] and its `fetched_at` exactly (UTC).
/// `snapshot.fetched_at` is that time; past jiff's range (the last day of year 9999) it is the
/// Unix epoch, and [`MykolaivAdapter::parse`] refuses it.
#[derive(Clone, Debug, PartialEq)]
pub struct Parsed {
    pub fetched_at: Aware,
    pub snapshot: Snapshot,
}

/// The adapter of the `mykolaiv` source (`MykolaivAdapter`).
#[derive(Clone, Copy, Debug, Default)]
pub struct MykolaivAdapter;

impl MykolaivAdapter {
    /// `provides_catalog`: the snapshot holds no streets (regional_address collects them).
    pub const PROVIDES_CATALOG: bool = false;

    /// `build_fetcher(settings, browsers)`: the open JSON API needs no browser.
    pub fn build_fetcher(&self, settings: std::sync::Arc<Settings>) -> MykolaivFetcher {
        MykolaivFetcher::new(settings)
    }

    /// [`Self::build_fetcher`] whose `get_active_proxy_pool()` is `pool` when one is given (the
    /// source service's: `BrowserSide::pool`), the process global otherwise.
    pub fn pooled_fetcher(
        &self,
        settings: std::sync::Arc<Settings>,
        pool: Option<proxy_pool_rs::port::api::UkrainianProxyPool>,
    ) -> MykolaivFetcher {
        let mut env = MykolaivEnv::default();
        env.fetch.pool = pool;
        MykolaivFetcher::with_env(settings, None, env)
    }

    /// [`Self::build_fetcher`] beside `browsers`: the side's fetch environment (the source
    /// service's hooks, blocking pool and UA pool) with this module's logger, and
    /// `datetime.now(timezone.utc)` read from the side's `utcnow` hook, the process's one wall
    /// clock; a side without an environment gives [`Self::pooled_fetcher`] with its pool.
    pub fn side_fetcher(
        &self,
        settings: std::sync::Arc<Settings>,
        browsers: &dyn fetchers_rs::port::api::BrowserSide,
    ) -> MykolaivFetcher {
        let Some(fetch) = browsers.env() else {
            return self.pooled_fetcher(settings, browsers.pool());
        };
        let now = fetch.proxy_hooks.utcnow.clone();
        let log = MykolaivEnv::default().fetch.log;
        let fetch = fetchers_rs::port::api::FetchEnv { log, ..fetch };
        MykolaivFetcher::with_env(settings, None, MykolaivEnv { fetch, now })
    }

    /// `parse(fetched)`, with `now` as `datetime.now(timezone.utc)` for a payload without
    /// `fetched_at`.
    pub fn parse(&self, fetched: &FetchResult, now: jiff::Timestamp) -> Result<Snapshot, PyError> {
        let parsed = parse_at(&fetched.html, now)?;
        let utc = parsed.fetched_at.local.unix_us();
        jiff::Timestamp::from_microsecond(utc).map_err(|_| overflow())?;
        Ok(parsed.snapshot)
    }
}

/// `MykolaivAdapter().parse(FetchResult(html))` at the clock reading `now`.
pub fn parse_at(html: &str, now: jiff::Timestamp) -> Result<Parsed, PyError> {
    let payload = match py_value::loads(html) {
        Ok(payload) => payload,
        Err(py_value::DecodeError::Other(e)) if e.class == "RecursionError" => return Err(e),
        Err(_) => return Err(failure("некоректний JSON")),
    };
    let PyValue::Dict(payload) = &payload else {
        return Err(failure("очікується JSON-об’єкт"));
    };
    let fetched_at = match payload.get("fetched_at") {
        Some(value) => datetime(value)?,
        None => DateTime::now(now)?,
    };
    let local_today = fetched_at.to_zone()?.local;
    let today_ts = midnight(local_today);
    let mut group_ids: IndexMap<String, String> = IndexMap::new();
    let mut names: IndexMap<String, PyValue> = IndexMap::new();
    let mut flags: IndexMap<String, PyValue> = IndexMap::new();
    let mut messages = Vec::new();
    let mut updates = Vec::new();
    for (key, prefix, type_id, label) in QUEUES {
        let mut seen_ids = HashSet::new();
        let mut active_names = Vec::new();
        for queue in rows(payload, key)? {
            let queue_id = id(queue.get("id").unwrap_or(&NONE))?;
            let name = match queue.get("name") {
                Some(PyValue::Str(name)) if !py_text::strip(name).is_empty() => Some(name),
                _ => None,
            };
            let enabled = queue.get("enabled");
            let Some(name) = name.filter(|name| {
                !seen_ids.contains(&queue_id)
                    && !name.contains('/')
                    && eq_int(queue.get("type_id"), type_id)
                    && (eq_int(enabled, 0) || eq_int(enabled, 1))
            }) else {
                return Err(failure(format!("некоректна черга {}", queue.repr())));
            };
            seen_ids.insert(queue_id.clone());
            if queue.get("deleted").is_some_and(PyValue::truthy) {
                continue;
            }
            let name = py_text::strip(name);
            let code = format!("{prefix}{name}");
            if flags.contains_key(&code) {
                return Err(failure(format!("повторна назва черги {code}")));
            }
            let active = enabled.is_some_and(PyValue::truthy);
            flags.insert(code.clone(), PyValue::Bool(active));
            if let Some(updated) = queue.get("updated_at").filter(|v| v.truthy()) {
                updates.push(datetime(updated)?);
            }
            if active {
                active_names.push(name);
            }
            if key == "gpv" {
                group_ids.insert(queue_id, code.clone());
                names.insert(code, PyValue::Str(format!("Черга {name}")));
            }
        }
        let text = match active_names.is_empty() {
            true => "Активних черг немає".to_string(),
            false => format!("Активні черги: {}", active_names.join(", ")),
        };
        messages.push(dict([("title", label), ("text", text.as_str())]));
    }
    if group_ids.is_empty() {
        return Err(failure("порожній перелік черг ГПВ"));
    }

    let mut slot_ids: IndexMap<String, String> = IndexMap::new();
    let mut windows: IndexMap<String, PyValue> = IndexMap::new();
    for slot in rows(payload, "time_series")? {
        let field = |name| slot.get(name).unwrap_or(&NONE);
        let slot_id = id(field("id"))?;
        let start = minute(field("start"))?;
        let end = match minute(field("end"))? {
            0 => 1440,
            end => end,
        };
        let code = (start / 30 + 1).to_string();
        if slot_ids.contains_key(&slot_id) || end - start != 30 || windows.contains_key(&code) {
            return Err(failure("повторний або не 30-хвилинний проміжок"));
        }
        slot_ids.insert(slot_id, code.clone());
        // `slot["start"][:5]`: both are strings, as `_minute` read them.
        let cut = |name| field(name).py_str().chars().take(5).collect::<String>();
        let (left, right) = (cut("start"), cut("end"));
        let window = [format!("{left}–{right}"), left, right];
        windows.insert(code, PyValue::List(window.map(PyValue::Str).into()));
    }
    if windows.len() != 48 {
        return Err(failure("очікується 48 проміжків на добу"));
    }
    // The codes are "1".."48": sorted by their int value.
    windows.sort_by(|a, _, b, _| {
        a.parse::<i64>()
            .unwrap_or_default()
            .cmp(&b.parse().unwrap_or_default())
    });

    // An explicit ENABLE outranks the POSSIBLE_OUTAGE overlay. Keep missing
    // cells distinct from ENABLE until all series for the day have been read.
    type Slots = IndexMap<String, Option<&'static str>>;
    let mut fact_data: IndexMap<String, IndexMap<String, Slots>> = IndexMap::new();
    for schedule in rows(payload, "schedules")? {
        let from = datetime(schedule.get("from").unwrap_or(&NONE))?;
        let date_key = midnight(from.to_zone()?.local).to_string();
        let day = fact_data.entry(date_key).or_insert_with(|| {
            let slots: Slots = windows.keys().map(|k| (k.clone(), None)).collect();
            names
                .keys()
                .map(|code| (code.clone(), slots.clone()))
                .collect()
        });
        let series = match schedule.get("series") {
            None | Some(PyValue::Null) => &[][..],
            Some(PyValue::List(items)) if items.iter().all(|r| matches!(r, PyValue::Dict(_))) => {
                items
            }
            Some(_) => return Err(failure("некоректний перелік комірок графіка")),
        };
        for cell in series {
            let field = |name| cell.get(name).unwrap_or(&NONE);
            let group_id = id(field("outage_queue_id"))?;
            let slot_id = id(field("time_series_id"))?;
            let unknown = || failure(format!("невідома комірка графіка {}", cell.repr()));
            let hour = group_ids
                .get(&group_id)
                .and_then(|code| day.get_mut(code))
                .and_then(|hours| hours.get_mut(slot_ids.get(&slot_id)?))
                .ok_or_else(unknown)?;
            let PyValue::Str(kind) = field("type") else {
                return Err(unknown());
            };
            if kind == "POSSIBLE_OUTAGE" {
                hour.get_or_insert("maybe");
            } else {
                let (_, status) = STATUS_TYPES
                    .iter()
                    .find(|(k, _)| k == kind)
                    .ok_or_else(unknown)?;
                // SURE_OFF wins over later cells of the same day.
                if *hour != Some("actual_off") {
                    *hour = Some(status);
                }
            }
        }
        if let Some(updated) = schedule.get("updated_at").filter(|v| v.truthy()) {
            updates.push(datetime(updated)?);
        }
    }

    let fetched_at = fetched_at.to_utc()?;
    let mut latest: Option<&DateTime> = None;
    for update in &updates {
        if latest.is_none_or(|max| update.gt(max)) {
            latest = Some(update);
        }
    }
    let source_update = match latest {
        Some(max) => PyValue::Str(max.to_zone()?.iso()),
        None => PyValue::Null,
    };
    let fact_data = fact_data
        .into_iter()
        .map(|(date, groups)| {
            let groups = groups
                .into_iter()
                .map(|(code, hours)| {
                    let filled = hours
                        .into_iter()
                        .map(|(key, state)| (key, state.unwrap_or("yes")));
                    (code, dict(filled))
                })
                .collect();
            (date, PyValue::Dict(groups))
        })
        .collect();
    let int = |n: i64| PyValue::Int(PyInt::Small(n));
    let preset: IndexMap<String, PyValue> = [
        ("data", PyValue::Dict(IndexMap::new())),
        ("sch_names", PyValue::Dict(names)),
        ("time_zone", PyValue::Dict(windows)),
        ("time_type", dict(STATUS_NAMES)),
        ("slot_minutes", int(30)),
        ("schedule_kind", PyValue::Str("dated".into())),
        ("streets_available", PyValue::Bool(false)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    let fact = [
        ("data".to_string(), PyValue::Dict(fact_data)),
        ("today".to_string(), int(today_ts)),
    ];
    let snapshot = Snapshot {
        fetched_at: jiff::Timestamp::from_microsecond(fetched_at.local.unix_us())
            .unwrap_or(jiff::Timestamp::UNIX_EPOCH),
        streets: Vec::new(),
        preset,
        fact: fact.into_iter().collect(),
        messages: PyValue::List(messages),
        flags,
        current_week_day_index: int(isoweekday(local_today)),
        source_update,
        address_catalog: PyValue::Null,
    };
    Ok(Parsed {
        fetched_at,
        snapshot,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn possible_outage_only_fills_unspecified_half_hours() {
        let clock = |i: i32| format!("{:02}:{:02}:00", i / 2 % 24, i % 2 * 30);
        let slots: Vec<_> = (1..=48)
            .map(|i| json!({"id":i, "start":clock(i-1), "end":clock(i)}))
            .collect();
        let cell =
            |slot, kind: &str| json!({"outage_queue_id":14,"time_series_id":slot,"type":kind});
        let mut series = vec![
            cell(1, "OFF"),
            cell(2, "SURE_OFF"),
            cell(3, "PROBABLY_OFF"),
            cell(4, "ENABLE"),
        ];
        series.extend((1..=5).map(|i| cell(i, "POSSIBLE_OUTAGE")));
        series.push(cell(48, "POSSIBLE_OUTAGE"));
        let now = "2026-12-18T16:40:10Z".parse().unwrap();
        let parse = |series: &[serde_json::Value]| {
            parse_at(
                &json!({
                    "gpv":[{"id":14,"name":"1.1","type_id":3,"enabled":1}],
                    "gav":[], "sgav":[], "time_series":slots,
                    "schedules":[{"from":"2026-12-17T22:00:00Z","series":series}]
                })
                .to_string(),
                now,
            )
        };
        for _ in 0..2 {
            let snap = parse(&series).unwrap().snapshot;
            let day = snap.fact["data"]
                .get("1797544800")
                .unwrap()
                .get("GPV1.1")
                .unwrap();
            let states = ["1", "2", "3", "4", "5", "6", "48"].map(|k| day.get(k).unwrap().py_str());
            assert_eq!(
                states,
                [
                    "planned_off",
                    "actual_off",
                    "maybe",
                    "yes",
                    "maybe",
                    "yes",
                    "maybe"
                ]
            );
            series.reverse();
        }
        series.push(cell(1, "NEW_UNKNOWN_TYPE"));
        assert!(parse(&series).is_err());
    }
}
