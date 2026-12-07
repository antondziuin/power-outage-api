//! Rust drivers of the bindings and harness exports (record-env/regional_address_twin.py is the
//! Python twin and documents them). Arguments arrive in the bindings' JSON encoding.

use indexmap::IndexMap;
use py_value::PyValue;
use py_value::bridge::{from_bridge, repr, to_bridge, truthy};
use serde_json::{Value, json};

use crate::port::api::{self, CatalogBuilder, Error, House, HouseCollector};

mod client;
pub use client::client_script;

fn text(e: Error) -> String {
    e.to_text()
}

fn malformed(what: &str) -> String {
    format!("TypeError: malformed {what}")
}

/// `str(value)` of an argument.
fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => repr(other),
    }
}

/// A one-key object whose key starts with `$`: a marker of the bindings.
fn marker(value: &Value) -> Option<&str> {
    match value {
        Value::Object(map) if map.len() == 1 => map
            .keys()
            .next()
            .filter(|k| k.starts_with('$'))
            .map(String::as_str),
        _ => None,
    }
}

/// A value JSON gives (the twin's `plain`), as a `PyValue`.
fn plain(value: &Value) -> Option<PyValue> {
    fn ok(value: &Value) -> bool {
        match value {
            Value::Array(items) => items.iter().all(ok),
            Value::Object(map) => match marker(value) {
                Some("$int" | "$float" | "$num") => true,
                _ => map.iter().all(|(k, v)| !k.starts_with('$') && ok(v)),
            },
            _ => true,
        }
    }
    if ok(value) {
        from_bridge(value).ok()
    } else {
        None
    }
}

fn bytes_of(value: &Value) -> Option<Vec<u8>> {
    match value {
        Value::Object(map) if marker(value) == Some("$bytes") => map["$bytes"]
            .as_array()?
            .iter()
            .map(|b| b.as_u64().and_then(|b| u8::try_from(b).ok()))
            .collect(),
        _ => None,
    }
}

pub fn clean(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        other => api::text::clean_text(&py_str(other)),
    }
}

pub fn gpv_code(queue: &Value, subqueue: Option<&Value>) -> Option<String> {
    let sub = subqueue
        .filter(|v| !v.is_null() && marker(v) != Some("$undefined"))
        .map(clean);
    api::gpv_code(&clean(queue), sub.as_deref())
}

pub fn split_houses(value: &Value, separators: &str) -> Result<Vec<String>, String> {
    let text = if truthy(value) {
        py_str(value)
    } else {
        String::new()
    };
    api::split_houses(&text, separators).map_err(self::text)
}

/// `hydra_members(value)` on any argument: a dict's `hydra:member` (else `member`), which must
/// be a list of dicts.
pub fn hydra_members(value: &Value) -> Result<Vec<Value>, String> {
    let is_dict = |v: &Value| matches!(v, Value::Object(_)) && marker(v).is_none();
    let value = match value {
        Value::Object(map) if is_dict(value) => map
            .get("hydra:member")
            .or_else(|| map.get("member"))
            .unwrap_or(&Value::Null),
        other => other,
    };
    match value {
        Value::Array(items) if items.iter().all(is_dict) => Ok(items.clone()),
        _ => Err(text(api::catalog_error(
            "Постачальник повернув некоректний перелік",
        ))),
    }
}

pub fn select_options(text_: &str, name: &str) -> Result<Vec<Value>, String> {
    let options = api::select_options(text_, name).map_err(text)?;
    Ok(options
        .into_iter()
        .map(|(v, l)| json!({"$tuple": [v, l]}))
        .collect())
}

pub fn xlsx_rows(content: &Value) -> Result<Vec<Vec<String>>, String> {
    let bytes = match (content, bytes_of(content)) {
        (_, Some(bytes)) => bytes,
        (Value::Null, _) => Vec::new(),
        (other, None) => {
            return Err(format!(
                "TypeError: a bytes-like object is required, not '{}'",
                py_args::type_name(other)
            ));
        }
    };
    api::xlsx_rows(&bytes).map_err(text)
}

pub fn unsupported_reason(source: &Value) -> Result<String, String> {
    let region = match source {
        Value::Object(map) if map.contains_key("$object") => {
            map.get("attrs").and_then(|a| a.get("region"))
        }
        _ => None,
    };
    let region = region.map(|r| from_bridge(r).unwrap_or(PyValue::Null));
    unsupported_reason_of(Some(
        region.as_ref().unwrap_or(&PyValue::Str(String::new())),
    ))
    .map(str::to_string)
    .map_err(text)
}

fn outcome(result: Result<PyValue, Error>) -> Value {
    match result {
        Ok(value) => json!({"ok": to_bridge(&value)}),
        Err(e) => json!({"error": e.to_text()}),
    }
}

fn ops_of(ops: &Value) -> Result<Vec<(String, Vec<PyValue>)>, String> {
    let ops = ops.as_array().ok_or_else(|| malformed("ops"))?;
    ops.iter()
        .map(|op| {
            let items = op
                .as_array()
                .filter(|a| !a.is_empty())
                .ok_or_else(|| malformed("op"))?;
            let values: Vec<PyValue> = items
                .iter()
                .map(plain)
                .collect::<Option<_>>()
                .ok_or_else(|| malformed("op"))?;
            match &values[0] {
                PyValue::Str(name) => Ok((name.clone(), values[1..].to_vec())),
                _ => Err(malformed("op")),
            }
        })
        .collect()
}

pub fn catalog_script(ops: &Value) -> Result<Value, String> {
    let ops = ops_of(ops)?;
    let mut builder = CatalogBuilder::new();
    let mut out = Vec::new();
    let empty = PyValue::Str(String::new());
    for (name, args) in ops {
        out.push(match (name.as_str(), args.len()) {
            ("settlement", 2 | 3) => {
                builder.settlement(
                    &args[0],
                    Some(&args[1]),
                    Some(args.get(2).unwrap_or(&empty)),
                );
                json!({"ok": null})
            }
            ("street", 2 | 3) => {
                let name = builder.street(&args[0], Some(&args[1]), args.get(2));
                json!({ "ok": name })
            }
            ("labels", 0) => outcome(Ok(PyValue::Dict(
                builder
                    .labels()
                    .into_iter()
                    .map(|(k, v)| (k, PyValue::Str(v)))
                    .collect(),
            ))),
            ("build", 0) => outcome(builder.build()),
            _ => return Err(malformed("op")),
        });
    }
    Ok(Value::Array(out))
}

fn dict_arg(value: &PyValue) -> Option<&IndexMap<String, PyValue>> {
    match value {
        PyValue::Dict(map) => Some(map),
        _ => None,
    }
}

pub fn collect_script(ops: &Value) -> Result<Value, String> {
    let ops = ops_of(ops)?;
    let mut collector = HouseCollector::new();
    let mut out = Vec::new();
    let code_of = |v: &PyValue| match v {
        PyValue::Null => Some(None),
        PyValue::Str(s) => Some(Some(s.clone())),
        _ => None,
    };
    for (name, args) in ops {
        match (name.as_str(), args.len()) {
            ("add", 2..=4) => {
                let code = code_of(&args[1]);
                let queues = args.get(3).filter(|q| !matches!(q, PyValue::Null));
                if code.is_none() || queues.is_some_and(|q| dict_arg(q).is_none()) {
                    return Err(malformed("add"));
                }
                let note = args.get(2);
                collector.add(
                    House::Value(Some(&args[0])),
                    code.flatten().as_deref(),
                    note,
                    queues.and_then(dict_arg),
                );
                out.push(json!({"ok": null}));
            }
            ("add_scope", 1..=2) => {
                let code = code_of(&args[0]).ok_or_else(|| malformed("add_scope"))?;
                collector.add(House::Street, code.as_deref(), args.get(1), None);
                out.push(json!({"ok": null}));
            }
            ("fail", 2) => {
                let PyValue::Str(error) = &args[1] else {
                    return Err(malformed("op"));
                };
                collector.fail(House::Value(Some(&args[0])), error);
                out.push(json!({"ok": null}));
            }
            ("raw", 1 | 2) => {
                let PyValue::Str(provider) = &args[0] else {
                    return Err(malformed("op"));
                };
                let requested = match args.get(1) {
                    None | Some(PyValue::Null) => None,
                    Some(PyValue::List(items)) => Some(
                        items
                            .iter()
                            .map(|i| match i {
                                PyValue::Str(s) => Some(s.clone()),
                                _ => None,
                            })
                            .collect::<Option<Vec<_>>>()
                            .ok_or_else(|| malformed("raw"))?,
                    ),
                    _ => return Err(malformed("raw")),
                };
                out.push(outcome(Ok(collector.raw(provider, requested.as_deref()))));
            }
            _ => return Err(malformed("op")),
        }
    }
    out.push(json!({"data": to_bridge(&PyValue::Dict(collector.data))}));
    Ok(Value::Array(out))
}

fn identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_')
}

pub fn source_info(attrs: &Value) -> Result<Value, String> {
    let Some(Ok(attrs)) = plain(attrs).map(PyValue::into_dict) else {
        return Err(malformed("attrs"));
    };
    if !attrs.keys().all(|k| identifier(k)) {
        return Err(malformed("attrs"));
    }
    let class = client_class_of(attrs.get("adapter"), attrs.get("region")).map_err(text)?;
    let reason = unsupported_reason_of(Some(
        attrs.get("region").unwrap_or(&PyValue::Str(String::new())),
    ))
    .map_err(text)?;
    Ok(json!({"client": class.map(api::Provider::class_name), "unsupported_reason": reason}))
}

pub fn iri_id(value: &Value) -> Result<Option<String>, String> {
    Ok(api::iri_id(
        &plain(value).ok_or_else(|| malformed("value"))?,
    ))
}

fn dict_list(value: &Value, what: &str) -> Result<Vec<PyValue>, String> {
    match plain(value).map(PyValue::into_list) {
        Some(Ok(items)) if items.iter().all(|i| dict_arg(i).is_some()) => Ok(items),
        _ => Err(malformed(what)),
    }
}

pub fn hydra_catalog(cities: &Value, streets: &Value) -> Result<Value, String> {
    let cities = dict_list(cities, "cities")?;
    let streets = dict_list(streets, "streets")?;
    api::hydra_catalog(&cities, &streets)
        .map(|v| to_bridge(&v))
        .map_err(text)
}

pub fn hydra_rows(rows: &Value) -> Result<Value, String> {
    let rows = dict_list(rows, "rows")?;
    let mut collector = HouseCollector::new();
    api::hydra_rows(&mut collector, &rows).map_err(text)?;
    Ok(to_bridge(&PyValue::Dict(collector.data)))
}

pub fn csv_rows(content: &Value) -> Result<Value, String> {
    let bytes = bytes_of(content).ok_or_else(|| malformed("content"))?;
    let rows = api::sheets::utf8_sig(&bytes)
        .and_then(|t| api::csv_rows(&t))
        .map_err(text)?;
    Ok(json!(rows))
}

fn table_rows_value(rows: Vec<api::TableRow>) -> Value {
    Value::Array(
        rows.into_iter()
            .map(|(key, name, qualifier, street, houses, code, note)| {
                json!([key, name, qualifier, street, houses, code, note])
            })
            .collect(),
    )
}

pub fn parse_sheet(content: &Value, link: &Value) -> Result<Value, String> {
    let (Some(bytes), Value::String(link)) = (bytes_of(content), link) else {
        return Err(malformed("arguments"));
    };
    api::parse_sheet(&bytes, link)
        .map(table_rows_value)
        .map_err(text)
}

fn strings(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|c| c.as_str().map(str::to_string))
        .collect()
}

pub fn parse_sheets(sheets: &Value) -> Result<Value, String> {
    let sheets: Vec<Vec<Vec<String>>> = sheets
        .as_array()
        .and_then(|sheets| {
            sheets
                .iter()
                .map(|rows| rows.as_array()?.iter().map(strings).collect())
                .collect()
        })
        .ok_or_else(|| malformed("sheets"))?;
    api::parse_sheets(&sheets)
        .map(table_rows_value)
        .map_err(text)
}

pub fn build_table(rows: &Value) -> Result<Value, String> {
    let row = |row: &Value| -> Option<api::TableRow> {
        let row = row.as_array().filter(|r| r.len() == 7)?;
        let opt = |v: &Value| match v {
            Value::Null => Some(None),
            Value::String(s) => Some(Some(s.clone())),
            _ => None,
        };
        Some((
            row[0].as_str()?.into(),
            row[1].as_str()?.into(),
            row[2].as_str()?.into(),
            row[3].as_str()?.into(),
            strings(&row[4])?,
            opt(&row[5])?,
            opt(&row[6])?,
        ))
    };
    let rows: Vec<api::TableRow> = rows
        .as_array()
        .and_then(|rows| rows.iter().map(row).collect())
        .ok_or_else(|| malformed("rows"))?;
    let (catalog, houses) = api::build_table(&rows).map_err(text)?;
    let houses: Vec<Value> = houses
        .into_iter()
        .map(|((label, street), c)| json!([label, street, to_bridge(&PyValue::Dict(c.data))]))
        .collect();
    Ok(json!([to_bridge(&catalog), houses]))
}

/// A region as `dict.get` sees it: a `str`, another hashable value (no key matches), or the
/// `TypeError` of a list or dict.
fn region_key(region: Option<&PyValue>) -> Result<Option<&str>, Error> {
    match region {
        Some(PyValue::Str(s)) => Ok(Some(s)),
        Some(v @ (PyValue::List(_) | PyValue::Dict(_))) => Err(Error::new(
            "TypeError",
            format!("unhashable type: '{}'", v.type_name()),
        )),
        _ => Ok(None),
    }
}

/// `client_class(source)` of `getattr(source, "adapter", "dtek")` and `getattr(source,
/// "region", "")` as Python values (`None`: the attribute is missing).
pub fn client_class_of(
    adapter: Option<&PyValue>,
    region: Option<&PyValue>,
) -> Result<Option<api::Provider>, Error> {
    if adapter.is_none_or(|a| matches!(a, PyValue::Str(s) if s == "dtek")) {
        return Ok(None);
    }
    Ok(
        region_key(Some(region.unwrap_or(&PyValue::Str(String::new()))))?
            .and_then(api::Provider::of_region),
    )
}

/// `unsupported_reason(source)` of `getattr(source, "region", "")`.
pub fn unsupported_reason_of(region: Option<&PyValue>) -> Result<&'static str, Error> {
    Ok(region_key(region)?.map_or(api::UNSUPPORTED_DEFAULT, api::unsupported_reason))
}

/// The ISO text of `datetime.isoformat()` of an aware UTC datetime.
pub fn isoformat_utc(at: jiff::Timestamp) -> String {
    let dt = at.to_zoned(jiff::tz::TimeZone::UTC).datetime();
    let micros = dt.subsec_nanosecond() / 1000;
    let base = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    );
    if micros == 0 {
        format!("{base}+00:00")
    } else {
        format!("{base}.{micros:06}+00:00")
    }
}
