//! The Rust API of `address_model.py`: a provider's building response normalized to the address
//! state (GLOSSARY: `AddressState`), the derived schedule fields refreshed for a view date, and the
//! address events between two states. States are [`PyValue`] dicts in the original's key order.
//! The clock is a parameter (`now`), so callers pass their `Clock` (ADR-020).

use std::borrow::Cow;

use indexmap::IndexMap;
use py_value::{PyError, PyInt, PyValue};
use scraper_rs::port::api::{Snapshot, source_tz};

use py_case::{casefold, lower};
use py_datetime::{Aware, DAY_US, Zone, fromisoformat, strptime, timestamp_parts};
use py_ops::{
    AnyKeyDict, Dict, EMPTY_DICT, NONE, ToPy, dict, get, is_false, is_str, is_true, item, iterate,
    iterate_or, mapping_items, no_attribute, or_dict, py_dict, py_eq, py_eq_item, skip_chars,
    str_or, truthy,
};

/// The original's exception class (a `ValueError`): the response holds no trustworthy data of
/// the requested building.
pub const ADDRESS_UNAVAILABLE: &str = "AddressUnavailable";
pub const EMERGENCY_WITHOUT_SCHEDULE: &str =
    "Екстренні відключення (Аварійне без застосування графіку погодинних відключень)";
const NO_GROUP: &str = "чергу не визначено";
const FLAG_FIELDS: [&str; 6] = [
    "showCurOutageParam",
    "showCurSchedule",
    "showTableSchedule",
    "showTablePlan",
    "showTableFact",
    "showUserGroup",
];

fn unavailable(message: impl Into<String>) -> PyError {
    PyError::new(ADDRESS_UNAVAILABLE, message)
}

/// `_mapping(value, name)`.
pub fn mapping<'a>(value: &'a PyValue, name: &str) -> Result<&'a Dict, PyError> {
    match value {
        PyValue::Dict(map) => Ok(map),
        _ => Err(unavailable(format!("Некоректні дані: {name}"))),
    }
}

/// `value or {}`.
fn or_empty(value: Option<&PyValue>) -> &PyValue {
    value.filter(|v| v.truthy()).unwrap_or(&EMPTY_DICT)
}

/// The `regional_snapshot` argument: a dict (or an object's attributes, which `getattr` reads the
/// same way), a scraper `Snapshot`, or anything else (no attribute the unit reads).
#[derive(Clone, Copy)]
pub enum Regional<'a> {
    None,
    Dict(&'a Dict),
    Snapshot(&'a Snapshot),
    Other,
}

impl<'a> Regional<'a> {
    /// A dict for `Dict`, `Other` for any other value but `None`.
    pub fn of(value: &'a PyValue) -> Self {
        match value {
            PyValue::Null => Regional::None,
            PyValue::Dict(map) => Regional::Dict(map),
            _ => Regional::Other,
        }
    }

    /// `regional.get(name)` of a dict, `getattr(regional, name, None)` otherwise.
    fn attr(&self, name: &str) -> Option<Cow<'a, PyValue>> {
        let map = |m: &IndexMap<String, PyValue>| Cow::Owned(PyValue::Dict(m.clone()));
        match self {
            Regional::Dict(map) => map.get(name).map(Cow::Borrowed),
            Regional::Snapshot(s) => match name {
                "fact" => Some(map(&s.fact)),
                "preset" => Some(map(&s.preset)),
                "flags" => Some(map(&s.flags)),
                "messages" => Some(Cow::Borrowed(&s.messages)),
                _ => None,
            },
            Regional::None | Regional::Other => None,
        }
    }
}

fn kyiv() -> Zone<'static> {
    Zone(source_tz())
}

fn overflow() -> PyError {
    PyError::new("OverflowError", py_datetime::OUT_OF_RANGE)
}

/// `_timestamp(value)`: the provider's time in Kyiv, `None` where it is empty or unreadable.
pub fn timestamp(value: &PyValue) -> Option<Aware> {
    let text = match value {
        PyValue::Int(PyInt::Small(seconds)) => return kyiv().fromtimestamp(*seconds, 0),
        PyValue::Float(x) => {
            return timestamp_parts(*x).and_then(|(s, us)| kyiv().fromtimestamp(s, us));
        }
        PyValue::Str(text) if !text.is_empty() => py_text::strip(text),
        _ => return None,
    };
    let formats = [
        "%H:%M %d.%m.%Y",
        "%d.%m.%Y %H:%M",
        "%H:%M:%S %d.%m.%Y",
        "%d.%m.%Y %H:%M:%S",
    ];
    if let Some(local) = formats.iter().find_map(|format| strptime(text, format)) {
        return Some(kyiv().localize(local));
    }
    // re.match(r"^\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}", text): a date without a time stays unknown.
    let mut chars = text.chars();
    let shaped = "dddd-dd-ddTdd:dd"
        .chars()
        .all(|want| match (want, chars.next()) {
            ('d', Some(c)) => py_text::decimal(c).is_some(),
            ('T', Some(c)) => c == 'T' || c == ' ',
            (want, c) => c == Some(want),
        });
    if !shaped {
        return None;
    }
    match fromisoformat(&text.replace('Z', "+00:00"))? {
        (local, None) => Some(kyiv().localize(local)),
        (local, Some(offset)) => kyiv().astimezone(Aware { local, offset }),
    }
}

/// `_date(ts)`: the Kyiv date of a schedule key, `None` where it is unreadable.
pub fn date_of_key(ts: &str) -> Option<String> {
    match py_text::parse_int(ts).ok()? {
        PyInt::Small(seconds) => Some(kyiv().fromtimestamp(seconds, 0)?.local.date_iso()),
        PyInt::Big(_) => None,
    }
}

/// `_day_label(day, today)`: «Сьогодні», «Завтра», «Учора», «Через N дн.», «N дн. тому».
pub fn day_label(day: Option<&str>, today: &str) -> String {
    let difference = match day.and_then(fromisoformat).zip(fromisoformat(today)) {
        Some(((a, None), (b, None))) => a.0 - b.0,
        Some(((a, Some(x)), (b, Some(y)))) => (a.0 - x) - (b.0 - y),
        _ => return String::new(),
    };
    match difference.div_euclid(DAY_US) {
        0 => "Сьогодні".to_string(),
        1 => "Завтра".to_string(),
        -1 => "Учора".to_string(),
        days if days > 0 => format!("Через {days} дн."),
        days => format!("{} дн. тому", -days),
    }
}

/// `_plain_text(value)`: the text of provider HTML outside `<script>` and `<style>`, its
/// whitespace collapsed; `""` for anything but a `str`.
pub fn plain_text(value: &PyValue) -> Result<String, PyError> {
    struct TextParser(usize, Vec<String>);
    impl py_html::Handler for TextParser {
        fn start(&mut self, tag: &str) {
            self.0 += usize::from(tag == "script" || tag == "style");
        }
        fn end(&mut self, tag: &str) {
            self.0 -= usize::from((tag == "script" || tag == "style") && self.0 > 0);
        }
        fn data(&mut self, text: String) {
            if self.0 == 0 {
                self.1.push(text);
            }
        }
    }
    let PyValue::Str(text) = value else {
        return Ok(String::new());
    };
    let mut parser = TextParser(0, Vec::new());
    py_html::feed(text, &mut parser).map_err(|e| PyError::new("ValueError", e.0))?;
    let joined = parser.1.join(" ");
    Ok(joined
        .split(py_text::is_space)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" "))
}

/// `checked_at` / `at`: a value `_timestamp` reads, or an aware `datetime`.
#[derive(Clone, Copy)]
pub enum At<'a> {
    Value(&'a PyValue),
    Instant(jiff::Timestamp),
}

/// The keyword arguments of `normalize_building`.
pub struct Query<'a> {
    pub regional_snapshot: Regional<'a>,
    pub source_id: Cow<'a, PyValue>,
    pub settlement: Cow<'a, PyValue>,
    pub street: Cow<'a, PyValue>,
    pub checked_at: At<'a>,
}

impl Default for Query<'_> {
    fn default() -> Self {
        let empty = || Cow::Owned(PyValue::Str(String::new()));
        Query {
            regional_snapshot: Regional::None,
            source_id: empty(),
            settlement: empty(),
            street: empty(),
            checked_at: At::Value(&NONE),
        }
    }
}

/// `_schedule_date(at)`: the Kyiv view date, from the clock when `at` is unreadable.
pub fn schedule_date(at: &At, now: jiff::Timestamp) -> Result<String, PyError> {
    let aware = match at {
        At::Value(value) => match timestamp(value) {
            Some(value) => kyiv().astimezone(value).ok_or_else(overflow)?,
            None => kyiv().now(now).ok_or_else(overflow)?,
        },
        At::Instant(instant) => kyiv().now(*instant).ok_or_else(overflow)?,
    };
    Ok(aware.local.date_iso())
}

fn label_of(day: Option<&PyValue>, today: &str) -> String {
    match day {
        Some(PyValue::Str(day)) => day_label(Some(day), today),
        _ => String::new(),
    }
}

/// `_schedule_parts(response, regional_snapshot)`: the `fact` and `preset` sections.
fn schedule_parts<'a>(
    response: &'a Dict,
    regional: &Regional<'a>,
) -> Result<[Cow<'a, Dict>; 2], PyError> {
    let section = |name: &str| -> Result<Cow<'a, Dict>, PyError> {
        if let Some(value) = response.get(name).filter(|v| !matches!(v, PyValue::Null)) {
            return mapping(value, name).map(Cow::Borrowed);
        }
        match regional.attr(name) {
            None | Some(Cow::Borrowed(PyValue::Null)) => Ok(Cow::Owned(Dict::new())),
            Some(Cow::Borrowed(value)) => mapping(value, name).map(Cow::Borrowed),
            Some(Cow::Owned(value)) => Ok(Cow::Owned(mapping(&value, name)?.clone())),
        }
    };
    Ok([section("fact")?, section("preset")?])
}

/// `_group_schedule(group, fact, preset, today=today)`.
pub fn group_schedule(
    group: Option<&str>,
    fact: &Dict,
    preset: &Dict,
    today: &str,
) -> Result<PyValue, PyError> {
    let fact_data = mapping(or_empty(fact.get("data")), "fact.data")?;
    let preset_data = mapping(or_empty(preset.get("data")), "preset.data")?;
    let mut days = Dict::new();
    let label = group.map_or_else(|| "None".to_string(), str::to_string);
    if let Some(group) = group {
        for (ts, by_group) in fact_data {
            let by_group = mapping(by_group, &format!("fact.data.{ts}"))?;
            let Some(hours) = by_group.get(group) else {
                continue;
            };
            let hours = mapping(hours, &format!("fact.data.{ts}.{group}"))?;
            let day = date_of_key(ts);
            let label = day
                .as_deref()
                .map_or_else(String::new, |day| day_label(Some(day), today));
            days.insert(
                ts.clone(),
                py_dict! {"date" => day, "label" => label, "hours" => PyValue::Dict(hours.clone())},
            );
        }
    }
    let weekly = match group {
        Some(group) => preset_data.get(group).unwrap_or(&EMPTY_DICT),
        None => &EMPTY_DICT,
    };
    let weekly = mapping(weekly, &format!("preset.data.{label}"))?;
    for (weekday, hours) in weekly {
        mapping(hours, &format!("preset.data.{label}.{weekday}"))?;
    }
    let time_zone = mapping(or_empty(preset.get("time_zone")), "preset.time_zone")?;
    let time_type = mapping(or_empty(preset.get("time_type")), "preset.time_type")?;
    Ok(py_dict! {
        "days" => PyValue::Dict(days),
        "weekly" => PyValue::Dict(weekly.clone()),
        "time_zone" => PyValue::Dict(time_zone.clone()),
        "time_type" => PyValue::Dict(time_type.clone()),
    })
}

/// `_reported_flag(response, regional_snapshot)`.
fn reported_flag(response: &Dict, regional: &Regional) -> Option<bool> {
    let flags;
    let value = match (
        response.get("showCurOutageParam"),
        response.get("showCurOutage"),
    ) {
        (Some(value), _) | (None, Some(value)) => Some(value),
        (None, None) => {
            flags = regional.attr("flags");
            flags.as_deref().and_then(|f| f.get("showCurOutage"))
        }
    };
    match value {
        Some(PyValue::Bool(b)) => Some(*b),
        _ => None,
    }
}

fn reason(kind: &str, sub_type: &str) -> String {
    match kind {
        "planned" => "планові ремонтні роботи".to_string(),
        _ if !sub_type.is_empty() => sub_type.to_string(),
        _ => "Постачальник не зазначив причину".to_string(),
    }
}

/// `_summary(outage, lines)` of a state this module built.
fn summary(outage: &PyValue, lines: &[PyValue]) -> String {
    let text = |key: &str| outage.get(key).filter(|v| v.truthy()).map(PyValue::py_str);
    let mut out = match outage.get("reported") {
        Some(PyValue::Bool(true)) => {
            let reason = outage
                .get("reason")
                .map_or_else(String::new, PyValue::py_str);
            let mut out = format!(
                "Постачальник повідомляє про відсутність електроенергії. Причина: {reason}."
            );
            if let Some(start) = text("start_text") {
                out += &format!(" Початок: {start}.");
            }
            if let Some(end) = text("end_text") {
                out += &format!(" Орієнтовне відновлення: до {end}.");
            }
            out
        }
        Some(PyValue::Bool(false)) => {
            "Постачальник не повідомляє про поточне відключення за цією адресою.".to_string()
        }
        _ => "Постачальник не надав підтвердженого статусу поточного відключення.".to_string(),
    };
    if lines.is_empty() {
        out += " Черги живлення для будинку не зазначено.";
    } else {
        let parts: Vec<String> = lines
            .iter()
            .map(|line| {
                let label = line.get("label").map_or_else(String::new, PyValue::py_str);
                format!(
                    "{label}: {}",
                    line.get("group_name")
                        .map_or_else(|| NO_GROUP.to_string(), |v| str_or(v, NO_GROUP))
                )
            })
            .collect();
        out += &format!(" {}.", parts.join("; "));
    }
    out
}

/// `_restriction_note(entry, regional_snapshot)`.
fn restriction_note(entry: &Dict, regional: &Regional) -> Result<String, PyError> {
    let messages = regional.attr("messages");
    let messages = messages
        .as_deref()
        .filter(|m| matches!(m, PyValue::Dict(_)));
    if is_true(entry.get("cek")) {
        let note = plain_text(regional.attr("cekText").as_deref().unwrap_or(&NONE))?;
        if !note.is_empty() {
            return Ok(note);
        }
    }
    if is_true(entry.get("voluntarily")) {
        let note = plain_text(
            messages
                .and_then(|m| m.get("under-discon"))
                .unwrap_or(&NONE),
        )?;
        if !note.is_empty() {
            return Ok(note);
        }
    }
    Ok(
        "Постачальник позначив будинок як такий, для якого графік може не застосовуватися."
            .to_string(),
    )
}

fn status(availability: &str, reason: Option<&str>, message: &str) -> PyValue {
    py_dict! {"availability" => availability, "reason" => reason, "message" => message}
}

/// `_published_schedule_status(lines, today)`.
fn published_schedule_status(lines: &[Cow<'_, PyValue>], today: &str) -> Result<PyValue, PyError> {
    let mut unknown = lines.is_empty();
    for line in lines {
        if unknown {
            break;
        }
        unknown = !truthy(get(line, "group")?);
    }
    if unknown {
        return Ok(status(
            "unknown",
            Some("group_not_reported"),
            "Постачальник не підтвердив усі черги живлення будинку; погодинний графік невідомий.",
        ));
    }
    for line in lines {
        let schedule = get(line, "schedule")?.unwrap_or(&EMPTY_DICT);
        let mut current = false;
        for day in or_dict(get(schedule, "days")?, "values")?.values() {
            if is_str(get(day, "date")?, today) && truthy(get(day, "hours")?) {
                current = true;
                break;
            }
        }
        if !current {
            return Ok(status(
                "unavailable",
                Some("schedule_not_published"),
                "Постачальник ще не надав актуального погодинного графіка для всіх підтверджених ліній будинку.",
            ));
        }
    }
    Ok(status(
        "available",
        None,
        "Актуальний погодинний графік доступний для підтверджених ліній будинку.",
    ))
}

/// `current_schedule_state(state, at=at)`: the derived schedule fields refreshed for the view
/// date, observations and history untouched. `None` for `None`.
pub fn current_schedule_state(
    state: &PyValue,
    at: &At,
    now: jiff::Timestamp,
) -> Result<PyValue, PyError> {
    if let PyValue::Null = state {
        return Ok(PyValue::Null);
    }
    let today = schedule_date(at, now)?;
    let lines = get(state, "lines")?;
    let lines = iterate_or(lines)?;
    let mut labels = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let schedule = get(line, "schedule")?.unwrap_or(&EMPTY_DICT);
        for (key, day) in or_dict(get(schedule, "days")?, "values")? {
            labels.push((index, key.clone(), label_of(get(day, "date")?, &today)));
        }
    }
    let status = get(state, "schedule_status")?;
    let refresh = match status {
        Some(PyValue::Dict(status)) => {
            matches!(status.get("reason"), None | Some(PyValue::Null))
                || is_str(status.get("reason"), "schedule_not_published")
                || is_str(status.get("reason"), "group_not_reported")
        }
        _ => false,
    };
    let status = refresh
        .then(|| published_schedule_status(&lines, &today))
        .transpose()?;
    let mut result = state.clone();
    if let PyValue::Dict(result) = &mut result {
        if let Some(PyValue::List(lines)) = result.get_mut("lines") {
            for (index, key, label) in labels {
                let day = lines[index].get_mut_path(&["schedule", "days", &key]);
                if let Some(PyValue::Dict(day)) = day {
                    day.insert("label".to_string(), PyValue::Str(label));
                }
            }
        }
        if let Some(status) = status {
            result.insert("schedule_status".to_string(), status);
        }
    }
    Ok(result)
}

trait PathMut {
    fn get_mut_path(&mut self, path: &[&str]) -> Option<&mut PyValue>;
}

impl PathMut for PyValue {
    fn get_mut_path(&mut self, path: &[&str]) -> Option<&mut PyValue> {
        path.iter().try_fold(self, |value, key| match value {
            PyValue::Dict(map) => map.get_mut(*key),
            _ => None,
        })
    }
}

/// `_schedule_status(entry, response, sub_type, lines, today, regional_snapshot)`.
fn schedule_status(
    entry: &Dict,
    response: &Dict,
    sub_type: &str,
    lines: &[PyValue],
    today: &str,
    regional: &Regional,
) -> Result<PyValue, PyError> {
    let context = lines.iter().any(|line| {
        let schedule = line.get("schedule");
        let values = |key| {
            schedule
                .and_then(|s| s.get(key))
                .and_then(|v| v.get_dict())
                .into_iter()
                .flat_map(|d| d.values())
        };
        values("days").any(|day| truthy(day.get("hours"))) || values("weekly").any(PyValue::truthy)
    });
    let (reason, message) = if is_true(entry.get("cek")) {
        ("other_operator", restriction_note(entry, regional)?)
    } else if is_true(entry.get("voluntarily")) {
        ("voluntary_restriction", restriction_note(entry, regional)?)
    } else if sub_type == EMERGENCY_WITHOUT_SCHEDULE {
        let message = "Постачальник позначив екстрений режим без застосування погодинного графіка. \
            Збережений графік черги є довідковим і не визначає час відключення чи відновлення для будинку.";
        ("emergency_without_hourly_schedule", message.to_string())
    } else if is_false(response.get("showCurSchedule")) {
        let message = "Постачальник вимкнув показ погодинного графіка для цієї адреси; збережені дані черги є довідковими.";
        ("provider_hidden", message.to_string())
    } else {
        return published_schedule_status(
            &lines.iter().map(Cow::Borrowed).collect::<Vec<_>>(),
            today,
        );
    };
    Ok(status(
        if context {
            "context_only"
        } else {
            "unavailable"
        },
        Some(reason),
        &message,
    ))
}

trait AsDict {
    fn get_dict(&self) -> Option<&Dict>;
}

impl AsDict for PyValue {
    fn get_dict(&self) -> Option<&Dict> {
        match self {
            PyValue::Dict(map) => Some(map),
            _ => None,
        }
    }
}

/// `normalize_building(response, building, **query)`: the state of the requested building; a
/// missing building or malformed data is `AddressUnavailable`, never a restoration.
pub fn normalize_building(
    response: &PyValue,
    building: &PyValue,
    query: &Query,
    now: jiff::Timestamp,
) -> Result<PyValue, PyError> {
    let regional = &query.regional_snapshot;
    let response = mapping(response, "відповідь постачальника")?;
    if !is_true(response.get("result")) {
        return Err(unavailable(
            "Постачальник не підтвердив успішне отримання даних адреси",
        ));
    }
    let data = mapping(response.get("data").unwrap_or(&NONE), "перелік будинків")?;
    let building = building.py_str();
    let entry = data
        .get(&building)
        .ok_or_else(|| unavailable("Запитаного будинку немає у відповіді постачальника"))?;
    let entry = mapping(entry, "будинок")?;
    for name in ["sub_type_reason", "sub_type", "start_date", "end_date"] {
        if !entry.contains_key(name) {
            return Err(unavailable(format!(
                "Неповна відповідь для будинку: відсутнє поле {name}"
            )));
        }
    }
    let groups: Vec<&str> = match &entry["sub_type_reason"] {
        PyValue::Str(s) if s.is_empty() => Vec::new(),
        PyValue::List(items) => items
            .iter()
            .map(|g| {
                if let PyValue::Str(g) = g {
                    Some(g.as_str())
                } else {
                    None
                }
            })
            .collect::<Option<_>>()
            .ok_or_else(|| unavailable("Некоректний перелік ліній живлення будинку"))?,
        _ => return Err(unavailable("Некоректний перелік ліній живлення будинку")),
    };
    let (start_text, end_text) = (&entry["start_date"], &entry["end_date"]);
    let time_like =
        |v: &PyValue| matches!(v, PyValue::Str(_) | PyValue::Int(_) | PyValue::Float(_));
    let sub_type = match &entry["sub_type"] {
        PyValue::Str(s) if time_like(start_text) && time_like(end_text) => s.as_str(),
        _ => {
            return Err(unavailable(
                "Некоректна причина або час відключення будинку",
            ));
        }
    };
    let has_outage = !sub_type.is_empty() || start_text.truthy() || end_text.truthy();
    let reported = (reported_flag(response, regional) == Some(true)).then_some(has_outage);
    let mut kind = if reported == Some(false) {
        "none"
    } else {
        "unknown"
    };
    if has_outage {
        let folded = casefold(sub_type);
        if entry.get("type").map_or_else(String::new, PyValue::py_str) == "1" {
            kind = "planned";
        } else if folded.contains("авар") || folded.contains("екстр") {
            kind = "emergency";
        } else if folded.contains("стабілізац") {
            kind = "stabilization";
        }
    }
    let source_update = match response.get("updateTimestamp") {
        None | Some(PyValue::Null) => PyValue::Null,
        Some(value @ PyValue::Str(_)) => value.clone(),
        Some(_) => {
            return Err(unavailable(
                "Некоректний час оновлення інформації постачальника",
            ));
        }
    };
    let reason = match kind {
        "none" => "Постачальник не повідомляє про поточне відключення".to_string(),
        kind => reason(kind, sub_type),
    };
    let iso = |value: &PyValue| timestamp(value).map(|a: Aware| a.iso());
    let outage = py_dict! {
        "reported" => reported.map(PyValue::Bool),
        "kind" => kind,
        "reason" => reason,
        "sub_type" => sub_type,
        "start_at" => iso(start_text),
        "end_at" => iso(end_text),
        "start_text" => start_text.clone(),
        "end_text" => end_text.clone(),
        "source_update" => source_update.clone(),
    };
    let [fact, preset] = schedule_parts(response, regional)?;
    let today = schedule_date(&query.checked_at, now)?;
    let provider = response.get("provider");
    let name = match provider {
        Some(PyValue::Str(p)) if !p.is_empty() => p.as_str(),
        _ => "ДТЕК",
    };
    let mut schedule_source = py_dict! {"kind" => "primary", "name" => name};
    if matches!(response.get("fact"), None | Some(PyValue::Null)) {
        let regional_preset = regional.attr("preset");
        let origin = regional_preset
            .as_deref()
            .and_then(|p| p.get_dict())
            .and_then(|p| p.get("schedule_source"));
        if let Some(origin @ PyValue::Dict(o)) = origin {
            let kind = o.get("kind");
            if is_str(kind, "fallback")
                || (is_str(kind, "primary") && truthy(provider) && truthy(o.get("name")))
            {
                schedule_source = origin.clone();
            }
        }
    }
    let names = mapping(or_empty(preset.get("sch_names")), "preset.sch_names")?;
    let mut lines = Vec::new();
    for (index, group) in groups.iter().enumerate() {
        let index = index + 1;
        let group = Some(py_text::strip(group)).filter(|g| !g.is_empty());
        let mut group_name = group
            .and_then(|g| names.get(g))
            .cloned()
            .unwrap_or(PyValue::Null);
        if let Some(group) = group.filter(|_| !group_name.truthy()) {
            group_name = match group.strip_prefix("GPV") {
                Some(_) => PyValue::Str(format!("Черга {}", skip_chars(group, 3))),
                None => PyValue::Str(group.to_string()),
            };
        }
        lines.push(py_dict! {
            "id" => index.to_string(),
            "label" => format!("Лінія {index}"),
            "group" => group,
            "group_name" => group_name,
            "schedule" => group_schedule(group, &fact, &preset, &today)?,
        });
    }
    let applicable = !(is_true(entry.get("voluntarily"))
        || is_true(entry.get("cek"))
        || sub_type == EMERGENCY_WITHOUT_SCHEDULE
        || is_false(response.get("showCurSchedule")));
    for line in &mut lines {
        if let Some(PyValue::Dict(schedule)) = line.get_mut_path(&["schedule"]) {
            schedule.insert("context_only".to_string(), PyValue::Bool(!applicable));
        }
    }
    let schedule_status = schedule_status(entry, response, sub_type, &lines, &today, regional)?;
    let mut provider_flags = py_dict! {
        "voluntarily" => entry.get("voluntarily").cloned(),
        "cek" => entry.get("cek").cloned(),
    };
    if let PyValue::Dict(flags) = &mut provider_flags {
        for (name, value) in response
            .iter()
            .filter(|(name, _)| FLAG_FIELDS.contains(&name.as_str()))
        {
            flags.insert(name.clone(), value.clone());
        }
    }
    let mut summary = summary(&outage, &lines);
    if is_true(entry.get("voluntarily")) || is_true(entry.get("cek")) {
        summary += &format!(" {}", restriction_note(entry, regional)?);
    } else if !applicable {
        summary += &format!(
            " {}",
            schedule_status
                .get("message")
                .map_or_else(String::new, PyValue::py_str)
        );
    }
    Ok(py_dict! {
        "address_available" => true,
        "building_scope" => if building == "-" { "street" } else { "building" },
        "address" => py_dict! {
            "source_id" => query.source_id.clone().into_owned(),
            "settlement" => query.settlement.clone().into_owned(),
            "street" => query.street.clone().into_owned(),
            "building" => building,
        },
        "source_update" => source_update,
        "outage" => outage,
        "lines" => PyValue::List(lines),
        "summary" => summary,
        "provider_flags" => provider_flags,
        "schedule_applicable" => applicable,
        "schedule_status" => schedule_status,
        "schedule_source" => schedule_source,
    })
}

/// `_line_object(line)`: «лінію 2», the accusative of «Лінія 2».
fn line_object(line: &PyValue) -> Result<String, PyError> {
    let label = get(line, "label")?
        .filter(|v| v.truthy())
        .map_or_else(String::new, PyValue::py_str);
    Ok(match label.strip_prefix("Лінія ") {
        Some(_) => format!("лінію {}", skip_chars(&label, 6)),
        None => lower(&label),
    })
}

/// `_schedule_since(state)`: the earliest fact date of the state.
fn schedule_since(state: &PyValue) -> Result<Option<String>, PyError> {
    let mut since: Option<String> = None;
    for line in iterate_or(get(state, "lines")?)? {
        let schedule = or_dict(get(&line, "schedule")?, "get")?;
        for day in or_dict(schedule.get("days"), "values")?.values() {
            if let Some(PyValue::Str(date)) = get(day, "date")?
                && since.as_ref().is_none_or(|s| date < s)
            {
                since = Some(date.clone());
            }
        }
    }
    Ok(since)
}

/// `_schedule_content(schedule, since)`: the days, weekly pattern and legend that make a change.
fn schedule_content(schedule: &PyValue, since: Option<&str>) -> Result<PyValue, PyError> {
    let mut days = Dict::new();
    for (ts, day) in dict(item(schedule, "days")?, "items")? {
        let keep = match since {
            None => true,
            Some(since) => match get(day, "date")? {
                Some(PyValue::Str(date)) => date.as_str() >= since,
                _ => true,
            },
        };
        if keep {
            days.insert(ts.clone(), item(day, "hours")?.clone());
        }
    }
    Ok(py_dict! {
        "days" => PyValue::Dict(days),
        "weekly" => item(schedule, "weekly")?.clone(),
        "time_zone" => item(schedule, "time_zone")?.clone(),
    })
}

/// `_comparable(state, since)`: the state without volatile and derived fields.
fn comparable(state: &PyValue, since: Option<&str>) -> Result<PyValue, PyError> {
    const SKIPPED: [&str; 5] = [
        "checked_at",
        "summary",
        "source_update",
        "schedule_status",
        "schedule_source",
    ];
    let mut content: Dict = dict(state, "items")?
        .iter()
        .filter(|(k, _)| !SKIPPED.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Some(PyValue::Dict(outage)) = content.get("outage") {
        let outage = outage
            .iter()
            .filter(|(k, _)| *k != "source_update")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        content.insert("outage".to_string(), PyValue::Dict(outage));
    }
    let mut lines = Vec::new();
    for line in iterate_or(get(state, "lines")?)? {
        let mut copy = mapping_items(&line)?.clone();
        copy.insert(
            "schedule".to_string(),
            schedule_content(item(&line, "schedule")?, since)?,
        );
        lines.push(PyValue::Dict(copy));
    }
    content.insert("lines".to_string(), PyValue::List(lines));
    Ok(PyValue::Dict(content))
}

fn information_part(key: &str) -> &str {
    match key {
        "address" => "адреса",
        "address_available" => "наявність будинку в даних",
        "building_scope" => "охоплення даних (будинок чи вся вулиця)",
        "lines" => "дані ліній живлення",
        "outage" => "деталі повідомлення про відключення",
        "provider_flags" => "налаштування показу даних",
        other => other,
    }
}

struct Events(Vec<PyValue>);

impl Events {
    fn add(
        &mut self,
        kind: &str,
        message: String,
        old: PyValue,
        new: PyValue,
        line_id: Option<&PyValue>,
    ) {
        self.0.push(py_dict! {
            "kind" => kind,
            "line_id" => line_id.cloned(),
            "message" => message,
            "old_value" => old,
            "new_value" => new,
        });
    }
}

/// `{line["id"]: line for line in lines}`.
fn lines_by_id<'a>(lines: &'a [Cow<'a, PyValue>]) -> Result<AnyKeyDict<'a>, PyError> {
    let mut by_id = AnyKeyDict::default();
    for line in lines {
        by_id.insert(item(line, "id")?, line)?;
    }
    Ok(by_id)
}

/// `detect_address_events(old_state, new_state)`: the changes the provider really reported,
/// explained in Ukrainian. `old_state` is `None` for the first observation.
pub fn detect_address_events(
    old_state: &PyValue,
    new_state: &PyValue,
) -> Result<Vec<PyValue>, PyError> {
    let mut events = Events(Vec::new());
    if let PyValue::Null = old_state {
        let message = format!(
            "Збережено перший стан адреси. {}",
            item(new_state, "summary")?.py_str()
        );
        let value = py_dict! {"outage" => item(new_state, "outage")?.clone(), "lines" => item(new_state, "lines")?.clone()};
        events.add("baseline", message, PyValue::Null, value, None);
        return Ok(events.0);
    }
    let since = schedule_since(new_state)?;
    let since = since.as_deref();
    let old_items = iterate(item(old_state, "lines")?)?;
    let old_lines = lines_by_id(&old_items)?;
    let new_items = iterate(item(new_state, "lines")?)?;
    let new_lines = lines_by_id(&new_items)?;
    for &(line_id, line) in &old_lines.0 {
        if new_lines.get(line_id).is_none() {
            let message = format!(
                "Постачальник більше не зазначає {} для будинку.",
                line_object(line)?
            );
            events.add(
                "line_removed",
                message,
                line.clone(),
                PyValue::Null,
                Some(line_id),
            );
        }
    }
    for &(line_id, line) in &new_lines.0 {
        let Some(previous) = old_lines.get(line_id) else {
            let object = line_object(line)?;
            let message = format!(
                "Постачальник додав {object}: {}.",
                str_or(item(line, "group_name")?, NO_GROUP)
            );
            events.add(
                "line_added",
                message,
                PyValue::Null,
                line.clone(),
                Some(line_id),
            );
            continue;
        };
        let (old_group, new_group) = (item(previous, "group")?, item(line, "group")?);
        if !py_eq(old_group, new_group) {
            let old_name = str_or(item(previous, "group_name")?, NO_GROUP);
            let new_name = str_or(item(line, "group_name")?, NO_GROUP);
            let label = item(line, "label")?.py_str();
            let message =
                format!("{label}: група відключень змінилася з «{old_name}» на «{new_name}».");
            events.add(
                "group_changed",
                message,
                old_group.clone(),
                new_group.clone(),
                Some(line_id),
            );
        } else if !py_eq(
            &schedule_content(item(previous, "schedule")?, since)?,
            &schedule_content(item(line, "schedule")?, since)?,
        ) {
            let label = match item(line, "label")? {
                PyValue::Str(label) => lower(label),
                other => return Err(no_attribute(other, "lower")),
            };
            let name = str_or(item(line, "group_name")?, NO_GROUP);
            let message = format!("Постачальник змінив графік відключень: {label}, {name}.");
            events.add(
                "schedule_changed",
                message,
                item(previous, "schedule")?.clone(),
                item(line, "schedule")?.clone(),
                Some(line_id),
            );
        }
    }

    let applicable = |state| match get(state, "schedule_applicable") {
        Ok(Some(PyValue::Bool(b))) => Some(*b),
        _ => None,
    };
    if let (Some(old_applicable), Some(new_applicable)) =
        (applicable(old_state), applicable(new_state))
        && old_applicable != new_applicable
    {
        let status = or_dict(get(new_state, "schedule_status")?, "get")?;
        let emergency = is_str(status.get("reason"), "emergency_without_hourly_schedule");
        let message = match (new_applicable, emergency) {
            (false, true) => {
                "Постачальник позначив екстрений режим без застосування погодинного графіка для цієї адреси."
            }
            (false, false) => {
                "Постачальник позначив, що графік відключень може не застосовуватися до цієї адреси."
            }
            (true, _) => {
                "Постачальник знову застосовує погодинний графік відключень до цієї адреси."
            }
        };
        events.add(
            "schedule_applicability_changed",
            message.to_string(),
            old_applicable.to_py(),
            new_applicable.to_py(),
            None,
        );
    }
    outage_events(
        &mut events,
        item(old_state, "outage")?,
        item(new_state, "outage")?,
    )?;

    let (old_content, new_content) = (comparable(old_state, since)?, comparable(new_state, since)?);
    if events.0.is_empty() && !py_eq(&old_content, &new_content) {
        let (old_map, new_map) = (dict(&old_content, "get")?, dict(&new_content, "get")?);
        let mut keys: Vec<&String> = old_map.keys().chain(new_map.keys()).collect();
        keys.sort();
        keys.dedup();
        let changed: Vec<&String> = keys
            .into_iter()
            .filter(|k| {
                !py_eq(
                    old_map.get(*k).unwrap_or(&NONE),
                    new_map.get(*k).unwrap_or(&NONE),
                )
            })
            .collect();
        let parts: Vec<&str> = changed.iter().map(|k| information_part(k)).collect();
        let pick = |map: &Dict| {
            PyValue::Dict(
                changed
                    .iter()
                    .map(|k| ((*k).clone(), map.get(*k).cloned().unwrap_or(PyValue::Null)))
                    .collect(),
            )
        };
        let message = format!(
            "Постачальник оновив інформацію про адресу: {}.",
            parts.join(", ")
        );
        events.add(
            "information_updated",
            message,
            pick(old_map),
            pick(new_map),
            None,
        );
    }
    Ok(events.0)
}

/// The outage part of `detect_address_events`, with its reads in the original's order.
fn outage_events(events: &mut Events, old: &PyValue, new: &PyValue) -> Result<(), PyError> {
    let reported = |outage| item(outage, "reported");
    let is = |value: &PyValue, want: Option<bool>| match want {
        Some(b) => matches!(value, PyValue::Bool(v) if *v == b),
        None => matches!(value, PyValue::Null),
    };
    if is(reported(new)?, Some(true)) && !is(reported(old)?, Some(true)) {
        let reason = || item(new, "reason").map(PyValue::py_str);
        let kind = item(new, "kind")?;
        let message = if is_str(Some(kind), "planned") {
            "Постачальник повідомив про початок планових ремонтних робіт.".to_string()
        } else if is_str(Some(kind), "emergency") {
            format!(
                "Постачальник повідомив про аварійне відключення: {}.",
                reason()?
            )
        } else if is_str(Some(kind), "stabilization") {
            format!(
                "Постачальник повідомив про стабілізаційне відключення: {}.",
                reason()?
            )
        } else {
            format!("Постачальник повідомив про відключення: {}.", reason()?)
        };
        events.add("outage_started", message, old.clone(), new.clone(), None);
    } else if is(reported(new)?, Some(false)) && is(reported(old)?, Some(true)) {
        let message = "Постачальник більше не повідомляє про поточне відключення.".to_string();
        events.add("outage_ended", message, old.clone(), new.clone(), None);
    } else if is(reported(new)?, None) && !is(reported(old)?, None) {
        let message = "Постачальник перестав надавати підтверджений статус поточного відключення."
            .to_string();
        events.add(
            "outage_status_unknown",
            message,
            reported(old)?.clone(),
            PyValue::Null,
            None,
        );
    } else if is(reported(old)?, Some(true)) && is(reported(new)?, Some(true)) {
        const FIELDS: [&str; 3] = ["kind", "reason", "sub_type"];
        let mut changed = false;
        for key in FIELDS {
            if !py_eq(item(old, key)?, item(new, key)?) {
                changed = true;
                break;
            }
        }
        if changed {
            let message = format!(
                "Причина відключення змінилася: {}.",
                item(new, "reason")?.py_str()
            );
            let pick = |outage| -> Result<PyValue, PyError> {
                Ok(PyValue::Dict(
                    FIELDS
                        .iter()
                        .map(|k| Ok((k.to_string(), item(outage, k)?.clone())))
                        .collect::<Result<_, PyError>>()?,
                ))
            };
            let (old_reason, new_reason) = (pick(old)?, pick(new)?);
            events.add(
                "outage_reason_changed",
                message,
                old_reason,
                new_reason,
                None,
            );
        }
        for (at, text, kind, message) in [
            (
                "start_at",
                "start_text",
                "outage_start_time_changed",
                "Постачальник уточнив час початку відключення",
            ),
            (
                "end_at",
                "end_text",
                "restoration_time_changed",
                "Орієнтовний час відновлення електроенергії змінено",
            ),
        ] {
            let (old_at, old_text, new_at, new_text) = (
                item(old, at)?,
                item(old, text)?,
                item(new, at)?,
                item(new, text)?,
            );
            if !py_eq_item(old_at, new_at) || !py_eq_item(old_text, new_text) {
                let message = format!("{message}: {}.", str_or(new_text, "час не зазначено"));
                events.add(kind, message, old_text.clone(), new_text.clone(), None);
            }
        }
    }
    Ok(())
}
