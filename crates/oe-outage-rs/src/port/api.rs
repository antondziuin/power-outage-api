//! The typed Rust API of the port of `app/oe_outage.py` (GLOSSARY: OE_OUTAGE_DATA): the open
//! JSON schedules from OE_OUTAGE_DATA and eos_ua. [`parse_payload`] validates a publication and builds the
//! scraper's [`Snapshot`], [`OeOutageAdapter`] is the poller's adapter (revision guard in
//! [`validate_snapshot`]) and [`OeOutageFetcher`] downloads the JSON. Datetimes are
//! `py_datetime::Aware` values (local time and UTC offset), as the original's aware `datetime`s.
//! Depend with `oe-outage-rs = { path = "../oe-outage-rs", features = ["port-only"] }`.

mod fetch;

use std::collections::BTreeSet;
use std::sync::Arc;

use indexmap::IndexMap;
use py_datetime::{Aware, DAY_US, Naive, Zone};
use py_value::{PyError, PyInt, PyValue};

pub use config_rs::port::api::Settings;
pub use fetch::{DEFAULT_USER_AGENT, OeOutageFetcher, fetch_error};
pub use fetchers_rs::port::api::{FetchEnv, FetchResult, Fetcher};
pub use scraper_rs::port::api::{Snapshot, source_tz};

pub const PROJECT_URL: &str = "https://github.com/yaroslav2901/OE_OUTAGE_DATA";
const EOS_URL: &str = "https://github.com/oldevnet/eos_ua";

fn eos_region(expected: Option<&str>) -> bool {
    sources_rs::port::api::EOS_REGIONS
        .iter()
        .any(|&(id, ..)| Some(id) == expected)
}

fn feed_error(mut error: PyError, eos: bool) -> PyError {
    if eos {
        error.message = error.message.replacen("OE_OUTAGE_DATA:", "eos_ua:", 1);
    }
    error
}

pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// `MAX_PUBLICATION_AGE` (48 hours) and `FUTURE_TOLERANCE` (5 minutes), in microseconds.
pub const MAX_PUBLICATION_AGE_US: i64 = 48 * 3_600_000_000;
pub const FUTURE_TOLERANCE_US: i64 = 5 * 60_000_000;
/// `STATUSES`: the hour states and their labels, in the original's order.
#[rustfmt::skip]
pub const STATUSES: [(&str, &str); 7] = [
    ("yes", "Світло є"), ("no", "Світла немає"), ("maybe", "Можливе відключення"),
    ("first", "Світла не буде перші 30 хв."), ("second", "Світла не буде другі 30 хв."),
    ("mfirst", "Можливе відключення перші 30 хв."), ("msecond", "Можливе відключення другі 30 хв."),
];
/// `REGION_IDS_BY_FILE`: the `regionId` each data file must carry.
#[rustfmt::skip]
pub const REGION_IDS_BY_FILE: [(&str, &str); 12] = [
    ("Cherkasyoblenergo.json", "Cherkasy"), ("Chernihivoblenergo.json", "Chernihivoblenergo"),
    ("Kharkivoblenerho.json", "Kharkiv"), ("Khmelnytskoblenerho.json", "Khmelnytskoblenerho"),
    ("Lvivoblenerho.json", "Lviv"), ("Poltavaoblenergo.json", "Poltava"),
    ("Prykarpattiaoblenerho.json", "Ivano-Frankivsk"), ("Rivneoblenergo.json", "Rivne"),
    ("Ternopiloblenerho.json", "Ternopil"), ("Zakarpattiaoblenerho.json", "Uzhhorod"),
    ("Zaporizhzhiaoblenergo.json", "Zaporizhzhia"), ("Zhytomyroblenergo.json", "Zhytomyr"),
];

/// Microseconds from 0001-01-01 to the Unix epoch.
const EPOCH_US: i64 = 719_162 * DAY_US;

/// scraper's `ParseError(message)`.
pub fn parse_error(message: impl Into<String>) -> PyError {
    PyError::new("ParseError", message)
}

fn oe(message: &str) -> PyError {
    parse_error(format!("OE_OUTAGE_DATA: {message}"))
}

/// The `OverflowError` of datetime arithmetic past the years 1..=9999.
fn overflow() -> PyError {
    PyError::new("OverflowError", py_datetime::OUT_OF_RANGE)
}

fn kyiv() -> Zone<'static> {
    Zone(source_tz())
}

/// The instant of an aware datetime, in microseconds from 0001-01-01T00:00Z (no range check: the
/// original compares and subtracts aware datetimes without converting them).
pub fn instant(value: &Aware) -> i64 {
    value.local.0 - value.offset
}

/// `int(value.timestamp())`.
pub fn unix_seconds(value: &Aware) -> i64 {
    (instant(value) - EPOCH_US).div_euclid(1_000_000)
}

/// An aware `datetime` at `now` in UTC (`datetime.now(timezone.utc)`).
pub fn utc_now(now: jiff::Timestamp) -> Result<Aware, PyError> {
    let local = Naive::from_unix_us(now.as_microsecond()).ok_or_else(overflow)?;
    Ok(Aware { local, offset: 0 })
}

/// `_timestamp(value, name, local=..., reference=...)`: an ISO time with an offset, or with
/// `local` a Kyiv wall time `%d.%m.%Y %H:%M[:%S]` (in a repeated hour, the latest instant the
/// reference has reached, else the earliest). `ParseError` for anything else, also where the
/// conversion to UTC leaves the years 1..=9999 (the original's `OverflowError`).
pub fn timestamp(
    value: &PyValue,
    name: &str,
    local: bool,
    reference: Option<&Aware>,
) -> Result<Aware, PyError> {
    let bad = || oe(&format!("некоректна дата {name}"));
    let PyValue::Str(text) = value else {
        return Err(bad());
    };
    if py_text::strip(text).is_empty() {
        return Err(bad());
    }
    if local {
        for format in ["%d.%m.%Y %H:%M", "%d.%m.%Y %H:%M:%S"] {
            let Some(naive) = py_datetime::strptime(text, format) else {
                continue;
            };
            // `naive.replace(tzinfo=source_tz(), fold=0 and 1)`: the offsets in force before and
            // after a clock change near the wall time; those that give it back are real instants.
            let mut candidates: Vec<(Naive, Aware)> = Vec::new();
            for shift in [-DAY_US, DAY_US] {
                let offset = kyiv().utc_offset(Naive(naive.0 + shift));
                let candidate = Aware {
                    local: naive,
                    offset,
                };
                let at = candidate.utc().ok_or_else(bad)?;
                let back = kyiv().fromutc(at).ok_or_else(bad)?;
                if back.local == naive && candidates.iter().all(|(i, _)| *i != at) {
                    candidates.push((at, candidate));
                }
            }
            let mut reached = None;
            for (at, _) in &candidates {
                if let Some(reference) = reference {
                    let limit = reference.utc().ok_or_else(bad)?;
                    reached = reached.max((*at <= limit).then_some(*at));
                }
            }
            let pick = reached.or_else(|| candidates.iter().map(|(at, _)| *at).min());
            let found = candidates.into_iter().find(|(at, _)| Some(*at) == pick);
            return found.map(|(_, c)| c).ok_or_else(bad);
        }
    }
    match py_datetime::fromisoformat(&text.replace('Z', "+00:00")) {
        Some((local, Some(offset))) => Ok(Aware { local, offset }),
        _ => Err(bad()),
    }
}

/// `_day(value)`: a schedule date label, Unix seconds of Kyiv midnight or of UTC midnight (the
/// same Kyiv calendar day), as Kyiv midnight.
pub fn day(value: &PyValue) -> Result<Aware, PyError> {
    let bad = || oe("некоректна дата графіка");
    let text = match value {
        PyValue::Str(s) => s.clone(),
        PyValue::Int(i) => i.to_string(),
        _ => return Err(bad()),
    };
    if !(1..=12).contains(&text.len()) || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let seconds: i64 = text.parse().map_err(|_| bad())?;
    let result = kyiv().fromtimestamp(seconds, 0).ok_or_else(bad)?;
    let midnight = Naive(result.local.0.div_euclid(DAY_US) * DAY_US);
    if result.local == midnight {
        return Ok(result);
    }
    if (seconds * 1_000_000 + EPOCH_US).rem_euclid(DAY_US) != 0 {
        return Err(oe(
            "дата графіка має бути опівночі за київським часом або UTC",
        ));
    }
    Ok(kyiv().localize(midnight))
}

/// `str(value)` of a JSON `str`, else `None`.
fn text(value: Option<&PyValue>) -> Option<&str> {
    match value {
        Some(PyValue::Str(s)) => Some(s),
        _ => None,
    }
}

/// `GROUP.fullmatch(group)`: `GPV[1-9][0-9]*\.[1-9][0-9]*`.
fn is_group(group: &str) -> bool {
    let number = |s: &str| {
        s.starts_with(|c: char| ('1'..='9').contains(&c)) && s.bytes().all(|b| b.is_ascii_digit())
    };
    group
        .strip_prefix("GPV")
        .and_then(|rest| rest.split_once('.'))
        .is_some_and(|(a, b)| number(a) && number(b))
}

/// `set(map) == HOURS`: the keys are exactly `"1"`..`"24"`.
fn hour_keys(map: &IndexMap<String, PyValue>) -> bool {
    map.len() == 24 && (1..=24).all(|h| map.contains_key(&h.to_string()))
}

fn is_status(value: &str) -> bool {
    STATUSES.iter().any(|(k, _)| *k == value)
}

fn dict(entries: Vec<(&str, PyValue)>) -> PyValue {
    PyValue::Dict(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

fn str_value(text: impl Into<String>) -> PyValue {
    PyValue::Str(text.into())
}

/// The default `time_zone` of a publication without a `preset` (Cherkasy).
fn default_zones() -> IndexMap<String, PyValue> {
    (1..=24)
        .map(|h| {
            let slot = [
                format!("{:02}-{h:02}", h - 1),
                format!("{:02}:00", h - 1),
                format!("{h:02}:00"),
            ];
            (
                h.to_string(),
                PyValue::List(slot.into_iter().map(PyValue::Str).collect()),
            )
        })
        .collect()
}

/// `json.loads(text)` as `parse_payload` reads it: `TypeError`, `ValueError` (the decoder's
/// `JSONDecodeError` among them) and `RecursionError` are the caller's `ParseError`.
pub fn loads(text: &str) -> Result<PyValue, PyError> {
    py_value::loads(text).map_err(|e| match e {
        py_value::DecodeError::Json(message) => PyError::new("JSONDecodeError", message),
        py_value::DecodeError::Other(e) => e,
    })
}

/// `parse_payload(text, now=now, expected_region=...)` with `now` in UTC.
pub fn parse_payload(
    text: &str,
    now: jiff::Timestamp,
    expected_region: Option<&str>,
) -> Result<Snapshot, PyError> {
    parse_payload_at(text, &utc_now(now)?, expected_region)
}

/// `parse_payload(text, now=now, expected_region=...)` with `now` in any fixed offset.
pub fn parse_payload_at(
    text: &str,
    now: &Aware,
    expected_region: Option<&str>,
) -> Result<Snapshot, PyError> {
    parse_loaded(loads(text), now, expected_region)
        .map_err(|error| feed_error(error, eos_region(expected_region)))
}

/// The rest of `parse_payload` after `json.loads`, given what it returned or raised.
pub fn parse_loaded(
    loaded: Result<PyValue, PyError>,
    now: &Aware,
    expected_region: Option<&str>,
) -> Result<Snapshot, PyError> {
    let payload = match loaded.map(PyValue::into_dict) {
        Ok(Ok(payload)) => payload,
        Ok(Err(_)) => return Err(oe("немає ідентифікатора області")),
        Err(_) => return Err(oe("некоректний JSON")),
    };
    let Some(region) = text(payload.get("regionId")).filter(|r| !py_text::strip(r).is_empty())
    else {
        return Err(oe("немає ідентифікатора області"));
    };
    if expected_region.is_some_and(|expected| expected != region) {
        return Err(oe(
            "область у відповіді не відповідає налаштованому джерелу",
        ));
    }
    let null = PyValue::Null;
    let mut published = timestamp(
        payload.get("lastUpdated").unwrap_or(&null),
        "lastUpdated",
        false,
        None,
    )?;
    let (now_at, mut published_at) = (instant(now), instant(&published));
    // Some OE_OUTAGE_DATA feeds (e.g. Chernihivoblenergo.json) stamp Kyiv local wall-clock
    // time with a trailing `Z`. Only recover when `fact.update` matches the exact same local
    // wall-clock time within 5 minutes and the Kyiv-localized instant is fresh.
    if published.offset == 0
        && published_at - now_at > FUTURE_TOLERANCE_US
        && let Some(PyValue::Dict(fact_dict)) = payload.get("fact")
        && let Ok(provider_local) = timestamp(
            fact_dict.get("update").unwrap_or(&null),
            "fact.update",
            true,
            None,
        )
        && (published.local.0 - provider_local.local.0).abs() <= FUTURE_TOLERANCE_US
    {
        let kyiv_published = kyiv().localize(published.local);
        let kyiv_at = instant(&kyiv_published);
        if now_at - kyiv_at <= MAX_PUBLICATION_AGE_US && kyiv_at - now_at <= FUTURE_TOLERANCE_US {
            published = kyiv_published;
            published_at = kyiv_at;
        }
    }
    if now_at - published_at > MAX_PUBLICATION_AGE_US || published_at - now_at > FUTURE_TOLERANCE_US
    {
        return Err(oe("файл графіка застарів або має майбутню дату оновлення"));
    }
    let fact = match payload.get("fact") {
        Some(PyValue::Dict(fact)) => fact,
        _ => return Err(oe("немає опублікованих графіків")),
    };
    let data = match fact.get("data") {
        Some(PyValue::Dict(data)) if !data.is_empty() => data,
        _ => return Err(oe("немає опублікованих графіків")),
    };
    let update = fact.get("update").unwrap_or(&null);
    let mut provider_updated = timestamp(update, "fact.update", true, Some(&published))?;
    // Some OE_OUTAGE_DATA feeds (e.g. Khmelnytskoblenerho.json) roll the local calendar date
    // forward right after Kyiv midnight while keeping the previous evening's HH:MM in `fact.update`
    // (e.g. `lastUpdated=2026-12-08T22:02:22Z` -> `09.12.2026 00:02` Kyiv with `fact.update="09.12.2026 22:50"`).
    // Recover strictly when `fact.update` is a Kyiv local string on the same Kyiv day as `published`
    // and shifting back by exactly 1 day places it within 12 hours before `published` and not in the future.
    if instant(&provider_updated) - now_at > FUTURE_TOLERANCE_US
        && text(Some(update)).is_some_and(|raw| !raw.contains('T') && !raw.contains('t'))
        && let Some(published_kyiv) = kyiv().astimezone(published)
        && published_kyiv.local.0.div_euclid(DAY_US) == provider_updated.local.0.div_euclid(DAY_US)
        // Never move a provider update back into a different schedule date
        // when it is already the final representable day.
        && provider_updated.local.checked_add(DAY_US).is_some()
        && let Some(prev_local) = provider_updated.local.checked_add(-DAY_US)
    {
        let prev_day = kyiv().localize(prev_local);
        let prev_at = instant(&prev_day);
        if prev_at <= published_at + FUTURE_TOLERANCE_US
            && published_at - prev_at <= 12 * 3_600_000_000
            && prev_at - now_at <= FUTURE_TOLERANCE_US
        {
            provider_updated = prev_day;
        }
    }
    if instant(&provider_updated) - now_at > FUTURE_TOLERANCE_US {
        return Err(oe("майбутня дата fact.update"));
    }
    day(fact.get("today").unwrap_or(&null))?;
    let today = kyiv()
        .astimezone(*now)
        .ok_or_else(overflow)?
        .local
        .0
        .div_euclid(DAY_US);
    let mut accepted: IndexMap<String, PyValue> = IndexMap::new();
    let mut groups = BTreeSet::new();
    for (label, queues) in data {
        let day = day(&PyValue::Str(label.clone()))?;
        let queues_map = match queues {
            PyValue::Dict(q) if !q.is_empty() => q,
            _ => return Err(oe("порожній або некоректний перелік черг")),
        };
        // Chernivtsi publishes whole queues "1".."12". Keep their numbers:
        // inventing subgroups would change which schedule subscribers select.
        let mut normalized = IndexMap::new();
        for (group, hours) in queues_map {
            let key = if expected_region == Some("chernivtsi") {
                match group.parse::<u8>() {
                    Ok(n @ 1..=12) if group == &n.to_string() => format!("GPV{n}"),
                    _ => return Err(oe("некоректна черга")),
                }
            } else if is_group(group) {
                group.clone()
            } else {
                return Err(oe("некоректна черга"));
            };
            let full = match hours {
                PyValue::Dict(h) => {
                    hour_keys(h) && h.values().all(|s| text(Some(s)).is_some_and(is_status))
                }
                _ => false,
            };
            if !full {
                return Err(oe("очікується повний день із 24 відомих станів"));
            }
            normalized.insert(key, hours.clone());
        }
        let tomorrow = Naive(today * DAY_US)
            .checked_add(DAY_US)
            .ok_or_else(overflow)?;
        let date = day.local.0.div_euclid(DAY_US);
        if date == today || date == tomorrow.0.div_euclid(DAY_US) {
            groups.extend(normalized.keys().cloned());
            accepted.insert(unix_seconds(&day).to_string(), PyValue::Dict(normalized));
        }
    }
    if accepted.is_empty() {
        return Err(oe("немає графіка на сьогодні або завтра"));
    }

    let empty = IndexMap::new();
    let incoming = match payload.get("preset") {
        None => &empty,
        Some(PyValue::Dict(preset)) => preset,
        Some(_) => return Err(oe("немає опису часових проміжків")),
    };
    let zones = match incoming.get("time_zone") {
        None => default_zones(),
        Some(PyValue::Dict(zones)) if hour_keys(zones) => zones.clone(),
        Some(_) => return Err(oe("очікується 24 часових проміжки")),
    };
    for hour in 1..=24 {
        let ok = match zones.get(&hour.to_string()) {
            Some(PyValue::List(slot)) if slot.len() == 3 => {
                slot.iter().all(|v| matches!(v, PyValue::Str(_)))
                    && text(slot.get(1)) == Some(format!("{:02}:00", hour - 1).as_str())
                    && text(slot.get(2)) == Some(format!("{hour:02}:00").as_str())
            }
            _ => false,
        };
        if !ok {
            return Err(oe("некоректні межі часового проміжку"));
        }
    }
    let types = match incoming.get("time_type") {
        None => &empty,
        Some(PyValue::Dict(types)) => types,
        Some(_) => return Err(oe("некоректна легенда станів")),
    };
    if types.iter().any(|(key, label)| {
        !is_status(key) || !text(Some(label)).is_some_and(|l| !py_text::strip(l).is_empty())
    }) {
        return Err(oe("некоректна легенда станів"));
    }

    let names = groups
        .iter()
        .map(|g| (g.clone(), str_value(format!("Черга {}", &g[3..]))))
        .collect();
    let labels = STATUSES
        .iter()
        .map(|(k, v)| {
            (
                k.to_string(),
                types.get(*k).cloned().unwrap_or_else(|| str_value(*v)),
            )
        })
        .collect();
    let (name, url) = if eos_region(expected_region) {
        ("eos_ua", EOS_URL)
    } else {
        ("OE_OUTAGE_DATA", PROJECT_URL)
    };
    let source = dict(vec![
        ("kind", str_value("primary")),
        ("name", str_value(name)),
        ("url", str_value(url)),
        ("updated_at", str_value(provider_updated.iso())),
        ("last_updated", str_value(published.iso())),
    ]);
    let preset = [
        ("data", PyValue::Dict(IndexMap::new())),
        ("sch_names", PyValue::Dict(names)),
        ("time_zone", PyValue::Dict(zones)),
        ("time_type", PyValue::Dict(labels)),
        ("slot_minutes", PyValue::Int(PyInt::Small(60))),
        ("schedule_kind", str_value("dated")),
        ("streets_available", PyValue::Bool(false)),
        ("schedule_source", source),
    ];
    let today_at = unix_seconds(&kyiv().localize(Naive(today * DAY_US)));
    let fact = [
        ("data", PyValue::Dict(accepted)),
        ("today", PyValue::Int(PyInt::Small(today_at))),
        ("update", update.clone()),
    ];
    let fetched_at =
        jiff::Timestamp::from_microsecond(now_at - EPOCH_US).map_err(|_| overflow())?;
    Ok(Snapshot {
        fetched_at,
        streets: Vec::new(),
        preset: preset
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
        fact: fact.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
        messages: PyValue::List(Vec::new()),
        flags: IndexMap::new(),
        current_week_day_index: PyValue::Null,
        source_update: str_value(provider_updated.iso()),
        address_catalog: PyValue::Null,
    })
}

/// `OeOutageAdapter.validate_snapshot(snapshot, previous)`: a cached older response must not
/// replace the source's accepted publication. `previous` is the stored snapshot dict; another
/// value raises the original's `AttributeError`.
pub fn validate_snapshot(snapshot: &Snapshot, previous: Option<&PyValue>) -> Result<(), PyError> {
    let Some(previous) = previous else {
        return Ok(());
    };
    let preset = py_ops::get(previous, "preset")?;
    let origin = py_ops::or_dict(
        py_ops::or_dict(preset, "get")?.get("schedule_source"),
        "get",
    )?;
    if !matches!(text(origin.get("name")), Some("OE_OUTAGE_DATA" | "eos_ua")) {
        return Ok(());
    }
    let stored = py_ops::get(previous, "source_update")?;
    let Some(previous_update) = stored
        .filter(|v| v.truthy())
        .or_else(|| origin.get("updated_at"))
        .filter(|v| !matches!(v, PyValue::Null))
    else {
        return Ok(());
    };
    let updated = timestamp(&snapshot.source_update, "fact.update", false, None)?;
    let accepted = timestamp(previous_update, "збереженого fact.update", false, None)?;
    if instant(&updated) < instant(&accepted) {
        return Err(oe("графік старіший за останню прийняту публікацію"));
    }
    if instant(&updated) == instant(&accepted)
        && origin
            .get("last_updated")
            .is_some_and(|v| !matches!(v, PyValue::Null))
    {
        let source = snapshot
            .preset
            .get("schedule_source")
            .ok_or_else(|| PyError::new("KeyError", "'schedule_source'"))?;
        let published = timestamp(
            py_ops::item(source, "last_updated")?,
            "lastUpdated",
            false,
            None,
        )?;
        let accepted_published = timestamp(
            &origin["last_updated"],
            "збереженого lastUpdated",
            false,
            None,
        )?;
        if instant(&published) < instant(&accepted_published) {
            return Err(oe("файл старіший за останню прийняту версію графіка"));
        }
    }
    Ok(())
}

/// The `regionId` the source URL's data file must carry (`REGION_IDS_BY_FILE` of the last path
/// segment), as `build_fetcher` sets `expected_region`; `ValueError` where `urlsplit` raises.
pub fn expected_region(source_url: &str) -> Result<Option<String>, PyError> {
    let split = py_net::urlsplit::urlsplit(source_url)
        .map_err(|e| PyError::new("ValueError", e.message))?;
    let file = split.path.rsplit('/').next().unwrap_or_default();
    if let Some((id, ..)) = sources_rs::port::api::EOS_REGIONS
        .iter()
        .find(|(_, _, _, stem)| file.strip_suffix(".json") == Some(*stem))
    {
        return Ok(Some((*id).to_string()));
    }
    Ok(REGION_IDS_BY_FILE
        .iter()
        .find(|(f, _)| *f == file)
        .map(|(_, r)| r.to_string()))
}

/// `OeOutageAdapter`: the poller's adapter of the `oe_outage` sources.
#[derive(Clone, Debug, Default)]
pub struct OeOutageAdapter {
    pub expected_region: Option<String>,
}

impl OeOutageAdapter {
    /// The snapshot holds no streets; regional_address builds the address catalog.
    pub const PROVIDES_CATALOG: bool = false;

    pub fn new() -> Self {
        Self::default()
    }

    /// `build_fetcher(settings)`: remembers the region the source URL names.
    pub fn build_fetcher(&mut self, settings: Arc<Settings>) -> Result<OeOutageFetcher, PyError> {
        self.build_fetcher_in(settings, None)
    }

    /// [`Self::build_fetcher`] whose fetcher takes `env` (the source service's, given by
    /// `BrowserSide::env`: its hooks, blocking pool and provider log); `None`: the process's.
    pub fn build_fetcher_in(
        &mut self,
        settings: Arc<Settings>,
        env: Option<FetchEnv>,
    ) -> Result<OeOutageFetcher, PyError> {
        self.expected_region = expected_region(&settings.source_url)?;
        let env = env.unwrap_or_default();
        Ok(OeOutageFetcher::with_env(settings, None, env))
    }

    /// `parse(fetched)` at the current time.
    pub fn parse(&self, fetched: &FetchResult) -> Result<Snapshot, PyError> {
        self.parse_at(fetched, jiff::Timestamp::now())
    }

    /// `parse(fetched)` with the clock at `now`.
    pub fn parse_at(
        &self,
        fetched: &FetchResult,
        now: jiff::Timestamp,
    ) -> Result<Snapshot, PyError> {
        parse_payload(&fetched.html, now, self.expected_region.as_deref())
    }

    pub fn validate_snapshot(
        &self,
        snapshot: &Snapshot,
        previous: Option<&PyValue>,
    ) -> Result<(), PyError> {
        validate_snapshot(snapshot, previous)
            .map_err(|error| feed_error(error, eos_region(self.expected_region.as_deref())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovers_kyiv_wall_clock_stamped_with_z_when_fact_update_matches() {
        let mut hours = serde_json::Map::new();
        for h in 1..=24 {
            hours.insert(h.to_string(), serde_json::Value::String("yes".into()));
        }
        let payload = serde_json::json!({
            "regionId": "Chernihivoblenergo",
            "lastUpdated": "2026-12-08T12:32:39.263116Z",
            "fact": {
                "today": 1796680800,
                "update": "08.12.2026 12:32",
                "data": {
                    "1796680800": {
                        "GPV1.1": hours,
                    }
                }
            }
        })
        .to_string();
        let now: jiff::Timestamp = "2026-12-08T11:04:14Z".parse().unwrap();
        let snap = parse_payload(&payload, now, Some("Chernihivoblenergo")).unwrap();
        assert_eq!(
            snap.source_update,
            PyValue::Str("2026-12-08T12:32:00+02:00".into())
        );

        // Mismatched future Z timestamp (not matching fact.update wall clock) MUST still fail.
        let bad_payload = payload.replace("12:32:39.263116Z", "11:10:00.000000Z");
        assert!(parse_payload(&bad_payload, now, Some("Chernihivoblenergo")).is_err());
    }

    #[test]
    fn recovers_kyiv_midnight_rollover_future_fact_update_and_rejects_real_future() {
        let mut hours = serde_json::Map::new();
        for h in 1..=24 {
            hours.insert(h.to_string(), serde_json::Value::String("yes".into()));
        }
        // Khmelnytskoblenerho midnight bug: lastUpdated=00:02 Kyiv on 09.12, fact.update="09.12.2026 22:50"
        let payload = serde_json::json!({
            "regionId": "Khmelnytskoblenerho",
            "lastUpdated": "2026-12-08T22:02:22.697Z",
            "fact": {
                "today": 1796767200,
                "update": "09.12.2026 22:50",
                "data": {
                    "1796767200": {
                        "GPV1.1": hours,
                    }
                }
            }
        })
        .to_string();
        let now: jiff::Timestamp = "2026-12-09T07:05:00Z".parse().unwrap();
        let snap = parse_payload(&payload, now, Some("Khmelnytskoblenerho")).unwrap();
        assert_eq!(
            snap.source_update,
            PyValue::Str("2026-12-08T22:50:00+02:00".into())
        );

        // Real future fact.update (e.g. midday +2h ahead of now/lastUpdated) MUST still fail.
        let midday_future = serde_json::json!({
            "regionId": "Khmelnytskoblenerho",
            "lastUpdated": "2026-12-09T07:00:00Z",
            "fact": {
                "today": 1796767200,
                "update": "09.12.2026 11:00",
                "data": {
                    "1796767200": {
                        "GPV1.1": hours,
                    }
                }
            }
        })
        .to_string();
        assert!(parse_payload(&midday_future, now, Some("Khmelnytskoblenerho")).is_err());

        // ISO future fact.update MUST still fail.
        let iso_future = serde_json::json!({
            "regionId": "Khmelnytskoblenerho",
            "lastUpdated": "2026-12-08T22:02:22.697Z",
            "fact": {
                "today": 1796767200,
                "update": "2026-12-09T22:50:00+02:00",
                "data": {
                    "1796767200": {
                        "GPV1.1": hours,
                    }
                }
            }
        })
        .to_string();
        assert!(parse_payload(&iso_future, now, Some("Khmelnytskoblenerho")).is_err());
    }
}
