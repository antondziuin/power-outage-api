//! The Rust API of `scraper.py`: the parser of the DTEK schedule page (GLOSSARY: `Snapshot`,
//! `Preset`, `Fact`, `HourStatus`). Values from the page are [`PyValue`]s, the shape
//! `json.JSONDecoder` gives the original, so later units see the same dicts in the same order.

use indexmap::IndexMap;
use std::collections::BTreeSet;
use std::sync::OnceLock;

use py_text::{decimal, is_space};
pub use py_value::{DecodeError, PyError, PyInt, PyValue, raw_decode};

pub const SCHEDULE_URL: &str = "https://www.dtek-kem.com.ua/ua/shutdowns";

/// Hour statuses the server writes (GLOSSARY: `HourStatus`).
pub const STATUS_ON: &str = "yes";
pub const STATUS_OFF: &str = "no";
pub const STATUS_MAYBE: &str = "maybe";
pub const STATUS_FIRST: &str = "first";
pub const STATUS_SECOND: &str = "second";
pub const STATUS_MFIRST: &str = "mfirst";
pub const STATUS_MSECOND: &str = "msecond";

/// `_FLAG_FIELDS`: the interface flags read with [`extract_literal`].
pub const FLAG_FIELDS: [&str; 6] = [
    "showCurOutage",
    "showCurSchedule",
    "showTableSchedule",
    "showTablePlan",
    "showTableFact",
    "showUserGroup",
];

/// `source_tz()`: Europe/Kyiv from the tz database built into the binary (ADR-018), UTC+3 if
/// it is missing (the original's fallback when the system has no tzdata).
pub fn source_tz() -> &'static jiff::tz::TimeZone {
    static ZONE: OnceLock<jiff::tz::TimeZone> = OnceLock::new();
    ZONE.get_or_init(|| {
        jiff::tz::TimeZone::get("Europe/Kyiv")
            .unwrap_or_else(|_| jiff::tz::TimeZone::fixed(jiff::tz::offset(3)))
    })
}

/// `ParseError` (a `ValueError`) with its message, or another exception the original lets
/// through (`ValueError` for an integer over 4300 digits, `RecursionError`).
pub type ParseFailure = PyError;

fn parse_error(message: impl Into<String>) -> PyError {
    PyError::new("ParseError", message)
}

/// One parsed page (`Snapshot`). `None` of the original is [`PyValue::Null`] in the `PyValue`
/// fields.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub fetched_at: jiff::Timestamp,
    pub streets: Vec<String>,
    /// `DisconSchedule.preset` (GLOSSARY: `Preset`).
    pub preset: IndexMap<String, PyValue>,
    /// `DisconSchedule.fact` (GLOSSARY: `Fact`).
    pub fact: IndexMap<String, PyValue>,
    /// Usually a list; whatever `parse` was given otherwise.
    pub messages: PyValue,
    pub flags: IndexMap<String, PyValue>,
    /// A page literal (`true`/`false`/int/float) or `Null`.
    pub current_week_day_index: PyValue,
    pub source_update: PyValue,
    /// The raw `DisconSchedule.streets` value (list or dict), `Null` when absent.
    pub address_catalog: PyValue,
}

/// `dict.get(key) or {}`.
fn get_or_empty(map: &IndexMap<String, PyValue>, key: &str) -> PyValue {
    match map.get(key) {
        Some(value) if value.truthy() => value.clone(),
        _ => PyValue::Dict(IndexMap::new()),
    }
}

/// A Python `int` as an `i64`; beyond it this API raises `OverflowError` (the original returns
/// the big `int`).
fn to_i64(value: PyInt) -> Result<i64, PyError> {
    match value {
        PyInt::Small(i) => Ok(i),
        PyInt::Big(_) => Err(PyError::new(
            "OverflowError",
            "Python int too large to convert to C long",
        )),
    }
}

/// `sorted(set(map(str, values)))`.
fn sorted_names(values: &PyValue) -> Result<PyValue, PyError> {
    let names: BTreeSet<String> = values.iter_items()?.iter().map(PyValue::py_str).collect();
    Ok(PyValue::List(names.into_iter().map(PyValue::Str).collect()))
}

impl Snapshot {
    /// `schedule`: `{group: {weekday: {hour: status}}}` (`preset.get("data") or {}`).
    pub fn schedule(&self) -> PyValue {
        get_or_empty(&self.preset, "data")
    }

    /// `fact_schedule`: `{unix_date: {group: {hour: status}}}` (`fact.get("data") or {}`).
    pub fn fact_schedule(&self) -> PyValue {
        get_or_empty(&self.fact, "data")
    }

    /// `fact_dates()`: the dates (timestamps) with a fact schedule, sorted.
    pub fn fact_dates(&self) -> Result<Vec<i64>, PyError> {
        let mut dates = self
            .fact_schedule()
            .iter_items()?
            .iter()
            .map(|ts| to_i64(ts.py_int()?))
            .collect::<Result<Vec<_>, _>>()?;
        dates.sort_unstable();
        Ok(dates)
    }

    /// `int(fact["today"])` exactly, `None` when it is missing or `None`.
    fn today_value(&self) -> Result<PyValue, PyError> {
        match self.fact.get("today") {
            None | Some(PyValue::Null) => Ok(PyValue::Null),
            Some(value) => value.py_int().map(PyValue::Int),
        }
    }

    /// `today_timestamp`.
    pub fn today_timestamp(&self) -> Result<Option<i64>, PyError> {
        match &self.today_value()? {
            PyValue::Int(i) => to_i64(i.clone()).map(Some),
            _ => Ok(None),
        }
    }

    /// `today_date`: the Kyiv date of `today_timestamp`, not the UTC one.
    pub fn today_date(&self) -> Result<Option<jiff::civil::Date>, PyError> {
        let Some(ts) = self.today_timestamp()? else {
            return Ok(None);
        };
        // CPython builds the UTC datetime first (years 1..=9999), then converts it to the zone.
        let year_error =
            |year: String| PyError::new("ValueError", format!("year {year} is out of range"));
        let instant = jiff::Timestamp::from_second(ts).map_err(|_| year_error(String::new()))?;
        let utc_year = instant.to_zoned(jiff::tz::TimeZone::UTC).year();
        if !(1..=9999).contains(&utc_year) {
            return Err(year_error(utc_year.to_string()));
        }
        let date = instant.to_zoned(source_tz().clone()).date();
        if !(1..=9999).contains(&date.year()) {
            return Err(PyError::new("OverflowError", "date value out of range"));
        }
        Ok(Some(date))
    }

    /// `content()`: the normalized content the change detection hashes.
    pub fn content(&self) -> Result<PyValue, PyError> {
        let mut preset = IndexMap::new();
        for key in ["days", "days_mini", "sch_names", "time_zone", "time_type"] {
            let value = self.preset.get(key).cloned();
            preset.insert(
                key.to_string(),
                value.unwrap_or_else(|| PyValue::Dict(IndexMap::new())),
            );
        }
        preset.insert("data".to_string(), self.schedule());
        // The template's own publication time is kept for fallback rollback checks.
        for key in [
            "updateFact",
            "update",
            "slot_minutes",
            "schedule_kind",
            "streets_available",
            "schedule_source",
        ] {
            if let Some(value) = self.preset.get(key) {
                preset.insert(key.to_string(), value.clone());
            }
        }
        match &self.address_catalog {
            PyValue::Null => {}
            list @ PyValue::List(_) => {
                preset.insert("address_catalog".to_string(), sorted_names(list)?);
            }
            PyValue::Dict(cities) => {
                let mut sorted: Vec<_> = cities.iter().collect();
                sorted.sort_by(|a, b| a.0.cmp(b.0));
                let mut catalog = IndexMap::new();
                for (city, names) in sorted {
                    catalog.insert(city.clone(), sorted_names(names)?);
                }
                preset.insert("address_catalog".to_string(), PyValue::Dict(catalog));
            }
            other => {
                let message = format!("'{}' object has no attribute 'items'", other.type_name());
                return Err(PyError::new("AttributeError", message));
            }
        }
        let streets: BTreeSet<&String> = self.streets.iter().collect();
        let fact = IndexMap::from([
            ("data".to_string(), self.fact_schedule()),
            ("today".to_string(), self.today_value()?),
        ]);
        Ok(PyValue::Dict(IndexMap::from([
            (
                "streets".to_string(),
                PyValue::List(streets.into_iter().cloned().map(PyValue::Str).collect()),
            ),
            ("preset".to_string(), PyValue::Dict(preset)),
            ("fact".to_string(), PyValue::Dict(fact)),
            ("messages".to_string(), self.messages.clone()),
            ("flags".to_string(), PyValue::Dict(self.flags.clone())),
            (
                "current_week_day_index".to_string(),
                self.current_week_day_index.clone(),
            ),
            ("source_update".to_string(), self.source_update.clone()),
        ])))
    }
}

/// The byte offsets after each match of `DisconSchedule\.<name>\s*=\s*`, first to last, as
/// `re.search` tries them, with Python's `\s` (`str.isspace`).
fn assignments<'a>(html: &'a str, name: &str) -> impl Iterator<Item = usize> + 'a {
    let prefix = format!("DisconSchedule.{name}");
    let mut from = 0;
    std::iter::from_fn(move || {
        while let Some(found) = html[from..].find(&prefix) {
            let start = from + found;
            // The prefix starts with an ASCII letter: the next byte is a character boundary.
            from = start + 1;
            let rest = html[start + prefix.len()..].trim_start_matches(is_space);
            if let Some(value) = rest.strip_prefix('=') {
                return Some(html.len() - value.trim_start_matches(is_space).len());
            }
        }
        None
    })
}

/// `_extract_json`: the JSON value of `DisconSchedule.<name> = <json>`.
pub fn extract_json(html: &str, name: &str) -> Result<PyValue, ParseFailure> {
    let Some(pos) = assignments(html, name).next() else {
        return Err(parse_error(format!(
            "На сторінці немає DisconSchedule.{name}"
        )));
    };
    match raw_decode(html, pos) {
        Ok((value, _)) => Ok(value),
        Err(DecodeError::Json(exc)) => Err(parse_error(format!(
            "DisconSchedule.{name}: некоректний JSON ({exc})"
        ))),
        Err(DecodeError::Other(err)) => Err(err),
    }
}

/// `(true|false|null|-?\d+(?:\.\d+)?)` at the start of `text` (`\d`: any Unicode decimal digit)
/// as `_extract_literal` converts it, or no match.
fn literal(text: &str) -> Option<Result<PyValue, PyError>> {
    for (word, value) in [
        ("true", PyValue::Bool(true)),
        ("false", PyValue::Bool(false)),
        ("null", PyValue::Null),
    ] {
        if text.starts_with(word) {
            return Some(Ok(value));
        }
    }
    let digits = |s: &str| s.len() - s.trim_start_matches(|c| decimal(c).is_some()).len();
    let sign = usize::from(text.starts_with('-'));
    let whole = digits(&text[sign..]);
    if whole == 0 {
        return None;
    }
    let mut end = sign + whole;
    if let Some(after) = text[end..].strip_prefix('.')
        && digits(after) > 0
    {
        end += 1 + digits(after);
    }
    let raw = &text[..end];
    Some(if raw.contains('.') {
        // float(raw) reads the digits of any script; the text is a valid number.
        Ok(PyValue::Float(
            py_text::parse_float(raw).unwrap_or(f64::NAN),
        ))
    } else {
        py_value::int_from_str(raw).map(PyValue::Int)
    })
}

/// `_extract_literal`: a JS literal of `DisconSchedule.<name> = <lit>`; `Null` for `null` and
/// when there is none.
pub fn extract_literal(html: &str, name: &str) -> Result<PyValue, PyError> {
    assignments(html, name)
        .find_map(|pos| literal(&html[pos..]))
        .unwrap_or(Ok(PyValue::Null))
}

/// `_as_collection`: a list or dict as it is, a falsy value as `[]`, anything else in a list.
pub fn as_collection(value: Option<&PyValue>) -> PyValue {
    match value {
        Some(value) if !value.truthy() => PyValue::List(Vec::new()),
        None => PyValue::List(Vec::new()),
        Some(value @ (PyValue::List(_) | PyValue::Dict(_))) => value.clone(),
        Some(value) => PyValue::List(vec![value.clone()]),
    }
}

/// `_normalize_streets`: Kyiv gives a list, the regional sites `{settlement: [streets]}`.
pub fn normalize_streets(value: &PyValue) -> Result<Vec<String>, ParseFailure> {
    match value {
        PyValue::List(items) => Ok(items.iter().map(PyValue::py_str).collect()),
        PyValue::Dict(settlements) => {
            let mut streets = Vec::new();
            for (settlement, names) in settlements {
                let PyValue::List(names) = names else {
                    return Err(parse_error(
                        "Перелік вулиць населеного пункту має бути масивом",
                    ));
                };
                streets.extend(
                    names
                        .iter()
                        .map(|street| format!("{settlement}, {}", street.py_str())),
                );
            }
            Ok(streets)
        }
        _ => Err(parse_error(
            "DisconSchedule.streets має бути масивом або об’єктом",
        )),
    }
}

/// Single-pass index of all `DisconSchedule.` byte offsets in `html`.
fn discon_schedule_positions(html: &str) -> Vec<usize> {
    const NEEDLE: &str = "DisconSchedule.";
    let mut positions = Vec::new();
    let mut from = 0;
    while let Some(found) = html[from..].find(NEEDLE) {
        let start = from + found;
        positions.push(start);
        from = start + 1;
    }
    positions
}

fn assignments_indexed<'a>(
    html: &'a str,
    positions: &'a [usize],
    name: &'a str,
) -> impl Iterator<Item = usize> + 'a {
    const PREFIX_LEN: usize = "DisconSchedule.".len();
    positions.iter().filter_map(move |&start| {
        let after_dot = start + PREFIX_LEN;
        let tail = html.get(after_dot..)?;
        let rest = tail.strip_prefix(name)?.trim_start_matches(is_space);
        let value = rest.strip_prefix('=')?;
        Some(html.len() - value.trim_start_matches(is_space).len())
    })
}

fn extract_json_indexed(html: &str, positions: &[usize], name: &str) -> Result<PyValue, ParseFailure> {
    let Some(pos) = assignments_indexed(html, positions, name).next() else {
        return Err(parse_error(format!(
            "На сторінці немає DisconSchedule.{name}"
        )));
    };
    match raw_decode(html, pos) {
        Ok((value, _)) => Ok(value),
        Err(DecodeError::Json(exc)) => Err(parse_error(format!(
            "DisconSchedule.{name}: некоректний JSON ({exc})"
        ))),
        Err(DecodeError::Other(err)) => Err(err),
    }
}

fn extract_literal_indexed(html: &str, positions: &[usize], name: &str) -> Result<PyValue, PyError> {
    assignments_indexed(html, positions, name)
        .find_map(|pos| literal(&html[pos..]))
        .unwrap_or(Ok(PyValue::Null))
}

fn extract_messages_indexed(html: &str, positions: &[usize]) -> Result<Vec<PyValue>, PyError> {
    match extract_json_indexed(html, positions, "messages") {
        Err(err) if err.class == "ParseError" => Ok(Vec::new()),
        Err(err) => Err(err),
        Ok(PyValue::Null) => Ok(Vec::new()),
        Ok(value) => Ok(value.into_list().unwrap_or_else(|value| vec![value])),
    }
}

/// `parse(html, *, fetched_at=None, messages=None)`. `messages` comes from the fetcher when it
/// can read the JS context: `DisconSchedule.messages` is not in the HTML.
pub fn parse(
    html: &str,
    fetched_at: Option<jiff::Timestamp>,
    messages: Option<&PyValue>,
) -> Result<Snapshot, ParseFailure> {
    let positions = discon_schedule_positions(html);
    if positions.is_empty() && !html.contains("DisconSchedule") {
        return Err(parse_error("Схоже, це не сторінка відключень ДТЕК"));
    }
    let address_catalog = extract_json_indexed(html, &positions, "streets")?;
    let streets = normalize_streets(&address_catalog)?;
    let preset = extract_json_indexed(html, &positions, "preset")?;
    let fact = extract_json_indexed(html, &positions, "fact")?;
    let (Ok(preset), Ok(fact)) = (preset.into_dict(), fact.into_dict()) else {
        return Err(parse_error(
            "DisconSchedule.preset/fact мають бути об’єктами",
        ));
    };
    let mut flags = IndexMap::new();
    for name in FLAG_FIELDS {
        let value = extract_literal_indexed(html, &positions, name)?;
        if value != PyValue::Null {
            flags.insert(name.to_string(), value);
        }
    }
    let page_messages = extract_messages_indexed(html, &positions)?;
    let messages = if page_messages.is_empty() {
        as_collection(messages)
    } else {
        PyValue::List(page_messages)
    };
    let current_week_day_index = extract_literal_indexed(html, &positions, "currentWeekDayIndex")?;
    let source_update = match fact.get("update") {
        Some(update) if update.truthy() => update.clone(),
        _ => preset.get("updateFact").cloned().unwrap_or(PyValue::Null),
    };
    Ok(Snapshot {
        fetched_at: fetched_at.unwrap_or_else(jiff::Timestamp::now),
        streets,
        preset,
        fact,
        messages,
        flags,
        current_week_day_index,
        source_update,
        address_catalog,
    })
}
