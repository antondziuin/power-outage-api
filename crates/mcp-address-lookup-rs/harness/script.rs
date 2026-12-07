//! The harness exports (`src/port.rs`): the Rust twins of `record-env/mcp_address_lookup_twin.py`,
//! which documents the database specs, the steps and the options. Test scaffolding, like
//! `tests/`: it lives outside `src/` and is included with `#[path]`.

use super::api::{self, Error, Limits, Lookup, text};
use indexmap::IndexMap;
use jiff::Timestamp;
use mcp_data_rs::port::api::{McpReader, QuerySlot, query_slot};
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyInt, PyValue};
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use sources_rs::port::api::Source;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

type Out = Result<Value, String>;

fn type_error(message: impl std::fmt::Display) -> String {
    format!("TypeError: {message}")
}

/// The pinned clock of the recording as an instant.
pub fn at(seconds: f64) -> Timestamp {
    Timestamp::from_microsecond((seconds * 1e6).round() as i64).unwrap_or(Timestamp::UNIX_EPOCH)
}

/// A plain dict argument (not a marker of the bindings).
fn dict(value: &Value) -> Option<&Map<String, Value>> {
    value
        .as_object()
        .filter(|m| !(m.len() == 1 && m.keys().all(|k| k.starts_with('$'))))
}

fn py(value: &Value) -> Result<PyValue, String> {
    from_bridge(value).map_err(|_| type_error("arguments must be JSON data"))
}

fn int64(value: &Value) -> Option<i64> {
    match from_bridge(value).ok()? {
        PyValue::Int(PyInt::Small(i)) => Some(i),
        _ => None,
    }
}

/// The module limits an option dict patches (`_limits`).
fn limits(options: &Map<String, Value>) -> Result<Limits, String> {
    let mut limits = Limits::default();
    let Some(given) = options.get("limits") else {
        return Ok(limits);
    };
    let Some(given) = dict(given) else {
        return Err(type_error("limits must be a dict"));
    };
    let wrong = || type_error("limits must map module limits to their ranges");
    for (name, value) in given {
        if name == "MAX_SCAN_SECONDS" {
            limits.scan_seconds = match from_bridge(value).map_err(|_| wrong())? {
                PyValue::Int(PyInt::Small(i)) => i as f64,
                PyValue::Float(x) if x.is_finite() => x,
                _ => return Err(wrong()),
            };
            continue;
        }
        let n = int64(value).ok_or_else(wrong)?;
        let field = match name.as_str() {
            "MAX_RESULT_BYTES" if n >= 1 => &mut limits.result_bytes,
            _ if n < 0 => return Err(wrong()),
            "MAX_SCAN_ROWS" => &mut limits.scan_rows,
            "MAX_SCAN_BYTES" => &mut limits.scan_bytes,
            "MAX_STREET_CANDIDATES" => &mut limits.street_candidates,
            "MAX_SUGGESTED_STREETS" => &mut limits.suggested_streets,
            "MAX_STATE_FEEDS" => &mut limits.state_feeds,
            "MAX_PUBLIC_STATE_BYTES" => &mut limits.public_state_bytes,
            _ => return Err(wrong()),
        };
        *field = n;
    }
    Ok(limits)
}

/// `sqlite3.connect(path, timeout=0).executescript(sql)`; `false` for a `sqlite3.Error`.
fn execute(path: &Path, sql: &str) -> bool {
    let run = || -> rusqlite::Result<()> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::ZERO)?;
        // Python's sqlite3 leaves foreign keys off; the bundled SQLite turns them on.
        conn.execute_batch("PRAGMA foreign_keys=OFF")?;
        conn.execute_batch(sql)
    };
    !sql.contains('\0') && run().is_ok()
}

/// The temporary folder of one script, removed when the script ends.
struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn folder() -> Result<Folder, String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::SeqCst);
    let name = format!("mcp-address-lookup-twin-{}-{id}", std::process::id());
    let path = std::env::temp_dir().join(name);
    std::fs::create_dir_all(&path).map_err(|e| format!("OSError: {e}"))?;
    Ok(Folder(path))
}

/// The reader's paths for a database spec.
fn build(path: &Path, spec: &Value) -> Result<Vec<(String, PathBuf)>, String> {
    let power = || vec![("power".to_string(), path.to_path_buf())];
    let failed = |_| type_error("database setup failed");
    match spec {
        Value::Null => return Ok(power()),
        Value::String(sql) if execute(path, sql) => return Ok(power()),
        Value::String(_) => return Err(type_error("database setup failed")),
        _ => {}
    }
    let kind = dict(spec)
        .filter(|m| m.len() == 1)
        .and_then(|m| m.iter().next());
    match kind {
        Some((kind, Value::String(text))) if kind == "text" => {
            std::fs::write(path, text).map_err(failed)?;
            Ok(power())
        }
        Some((kind, Value::Bool(true))) if kind == "dir" => {
            std::fs::create_dir(path).map_err(failed)?;
            Ok(power())
        }
        Some((kind, Value::Bool(true))) if kind == "absent" => Ok(Vec::new()),
        _ => Err(type_error(
            "database is SQL text, null, or one of text, dir, absent",
        )),
    }
}

const OPS: [(&str, usize); 6] = [
    ("search", 4),
    ("resolve", 4),
    ("preview", 3),
    ("sql", 2),
    ("hold", 1),
    ("release", 1),
];

fn strings(value: &Value) -> Option<Vec<String>> {
    let items = value.as_array()?;
    items.iter().map(|v| v.as_str().map(String::from)).collect()
}

/// `_check(step)`: the shape of a step, before anything runs.
fn check(step: &Value) -> Result<(), String> {
    let malformed =
        || type_error("a step is a list that starts with a known name and has its arguments");
    let step = step.as_array().ok_or_else(malformed)?;
    let op = step.first().and_then(Value::as_str).ok_or_else(malformed)?;
    if OPS.iter().find(|(n, _)| *n == op).map(|(_, n)| *n) != Some(step.len()) {
        return Err(malformed());
    }
    let known: &[&str] = match op {
        "search" => &["settlement", "limit", "source_names", "limits"],
        "resolve" => &["limit", "limits"],
        "preview" => &["limits"],
        _ => &[],
    };
    if !known.is_empty() {
        let options = step
            .last()
            .and_then(dict)
            .filter(|o| o.keys().all(|k| known.contains(&k.as_str())));
        let options = options
            .ok_or_else(|| type_error(format!("{op} options must be a dict of known options")))?;
        limits(options)?;
    }
    match op {
        "search" => {
            strings(&step[1]).ok_or_else(|| type_error("source_ids must be a list of str"))?;
            let names = step[3].get("source_names").unwrap_or(&Value::Null);
            let fine =
                names.is_null() || dict(names).is_some_and(|n| n.values().all(Value::is_string));
            if !fine {
                return Err(type_error("source_names must map str to str"));
            }
        }
        "resolve" => {
            let fields = ["id", "name", "provider", "region"];
            let source = |v: &Value| {
                dict(v).is_some_and(|m| {
                    m.len() == 4
                        && fields
                            .iter()
                            .all(|f| m.get(*f).is_some_and(Value::is_string))
                })
            };
            if !step[1]
                .as_array()
                .is_some_and(|items| items.iter().all(source))
            {
                return Err(type_error(
                    "sources must be a list of {id, name, provider, region} str dicts",
                ));
            }
        }
        "preview" if step[1].as_array().is_none_or(|a| a.len() != 4) => {
            return Err(type_error("preview takes a list of four values"));
        }
        "sql" if !step[1].is_string() => return Err(type_error("sql needs SQL text")),
        _ => {}
    }
    Ok(())
}

/// A lookup's observed result: `{"result": ...}` or `{"error": ...}` (with the reason and
/// `result()` of an `AddressLookupUnavailable`).
fn observed(result: Result<PyValue, Error>) -> Value {
    match result {
        Ok(value) => json!({ "result": to_bridge(&value) }),
        Err(e) => match e.result() {
            Some(fallback) => {
                json!({ "error": e.to_string(), "reason": e.reason, "fallback": to_bridge(&fallback) })
            }
            None => json!({ "error": e.to_string() }),
        },
    }
}

fn source(value: &Value) -> Source {
    let field = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    Source {
        id: field("id"),
        name: field("name"),
        provider: field("provider"),
        region: field("region"),
        url: String::new(),
        adapter: "dtek".into(),
        enabled: true,
        poll_interval: None,
        fetcher: None,
    }
}

fn run(reader: &McpReader, path: &Path, step: &[Value], now: Timestamp) -> Out {
    let options = |v: &Value| dict(v).cloned().unwrap_or_default();
    let option =
        |o: &Map<String, Value>, name: &str, default: PyValue| o.get(name).map_or(Ok(default), py);
    Ok(match step {
        [_, ids, query, opts] if step[0] == "search" => {
            let o = options(opts);
            let lookup = Lookup {
                limits: limits(&o)?,
                subscriptions_only: o
                    .get("subscriptions_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            };
            let ids = strings(ids).unwrap_or_default();
            let names: Option<IndexMap<String, String>> = (o.get("source_names").and_then(dict))
                .map(|n| {
                    n.iter()
                        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
                        .collect()
                });
            let (settlement, limit) = (
                option(&o, "settlement", PyValue::Null)?,
                option(&o, "limit", PyValue::Int(PyInt::Small(5)))?,
            );
            observed(lookup.search_cached_addresses(
                reader,
                &ids,
                &py(query)?,
                &settlement,
                &limit,
                names.as_ref(),
                now,
            ))
        }
        [_, sources, query, opts] if step[0] == "resolve" => {
            let o = options(opts);
            let lookup = Lookup {
                limits: limits(&o)?,
                subscriptions_only: o
                    .get("subscriptions_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            };
            let sources: Vec<Source> = sources
                .as_array()
                .map(|a| a.iter().map(source).collect())
                .unwrap_or_default();
            let limit = option(&o, "limit", PyValue::Int(PyInt::Small(5)))?;
            observed(lookup.resolve_cached_location(reader, &sources, &py(query)?, &limit, now))
        }
        [_, address, opts] if step[0] == "preview" => {
            let lookup = Lookup {
                limits: limits(&options(opts))?,
                ..Lookup::default()
            };
            let parts = address
                .as_array()
                .map(|a| a.iter().map(py).collect::<Result<Vec<_>, _>>())
                .unwrap_or(Ok(Vec::new()))?;
            let [a, b, c, d] = parts.as_slice() else {
                return Err(type_error("preview takes a list of four values"));
            };
            observed(lookup.cached_address_preview(reader, [a, b, c, d], now))
        }
        [_, sql] => {
            let sql = sql.as_str().unwrap_or("");
            if !path.is_file() {
                return Err(type_error("sql needs a database file"));
            }
            if !execute(path, sql) {
                return Err(type_error("sql failed"));
            }
            Value::Null
        }
        _ => return Err(type_error("malformed step")),
    })
}

/// Harness export `script(database, steps)`.
pub fn script(database: &Value, steps: &Value, now: Timestamp) -> Out {
    let Value::Array(steps) = steps else {
        return Err(type_error("steps must be a list"));
    };
    steps.iter().try_for_each(check)?;
    let folder = folder()?;
    let path = folder.0.join("power.db");
    let reader = McpReader::new(build(&path, database)?);
    let mut held: Vec<QuerySlot> = Vec::new();
    let mut out = Vec::new();
    for step in steps.iter().filter_map(Value::as_array) {
        out.push(match step[0].as_str() {
            Some("hold") => {
                let slot = query_slot().ok();
                let taken = slot.is_some();
                held.extend(slot);
                Value::Bool(taken)
            }
            Some("release") => {
                held.pop()
                    .ok_or_else(|| type_error("release without a held slot"))?;
                Value::Null
            }
            _ => run(&reader, &path, step, now)?,
        });
    }
    drop(held);
    Ok(Value::Array(out))
}

/// `_str(value, name)`.
fn text_arg<'v>(value: &'v Value, name: &str) -> Result<&'v str, String> {
    value
        .as_str()
        .ok_or_else(|| type_error(format!("{name} must be a str")))
}

fn errors(e: Error) -> String {
    e.to_string()
}

/// The bridged export `normalized_building(value)`.
pub fn normalized_building(value: &Value) -> Out {
    match value.as_str() {
        Some(text) => Ok(Value::String(api::normalized_building(text))),
        None => {
            let shown = match value {
                Value::Null => "None",
                other => py_args::type_name(other),
            };
            Err(format!(
                "TypeError: normalize() argument 2 must be str, not {shown}"
            ))
        }
    }
}

pub fn words(value: &Value) -> Out {
    Ok(json!(api::words(text_arg(value, "value")?)))
}

pub fn clean_query(value: &Value) -> Out {
    let (cleaned, sources) = text::clean_query(text_arg(value, "value")?);
    Ok(json!([cleaned, sources]))
}

pub fn house(value: &Value) -> Out {
    let found = text::HOUSE.search(text_arg(value, "value")?);
    Ok(found.map_or(Value::Null, |m| {
        json!([m.name("house"), m.start(), m.end()])
    }))
}

pub fn settlement(value: &Value) -> Out {
    Ok(json!(text::settlement(text_arg(value, "value")?)))
}

pub fn street(value: &Value) -> Out {
    let (names, types) = text::street(text_arg(value, "value")?);
    Ok(json!([names, types]))
}

pub fn partial_street(query_name: &Value, street: &Value) -> Out {
    let words =
        strings(query_name).ok_or_else(|| type_error("query_name must be a list of str"))?;
    Ok(Value::Bool(text::partial_street(
        &words,
        text_arg(street, "street")?,
    )))
}

pub fn house_rank(wanted: &Value, building: &Value) -> Out {
    let (wanted, building) = (text_arg(wanted, "wanted")?, text_arg(building, "building")?);
    let rank = text::house_rank(wanted, building).map_err(errors)?;
    Ok(rank.map_or(Value::Null, |(tier, distance, ratio)| {
        json!([tier, distance, to_bridge(&PyValue::Float(ratio))])
    }))
}

pub fn building_order(building: &Value) -> Out {
    let (number, normalized, original) =
        text::building_order(text_arg(building, "building")?).map_err(errors)?;
    let number = match number {
        text::Number::Int(n) => n.to_string(),
        text::Number::Inf => "inf".to_string(),
    };
    Ok(json!([number, normalized, original]))
}

pub fn public_state(state: &Value, key: &Value) -> Out {
    let key = strings(key)
        .filter(|k| k.len() == 4)
        .ok_or_else(|| type_error("key must be a list of four str"))?;
    let state = from_bridge(state).map_err(|_| type_error("state must be JSON data"))?;
    let key = [key[0].as_str(), &key[1], &key[2], &key[3]];
    let result = api::public_state(&state, key, &Limits::default()).map_err(errors)?;
    Ok(result.map_or(Value::Null, |d| to_bridge(&PyValue::Dict(d))))
}

pub fn ratio(a: &Value, b: &Value) -> Out {
    let ratio = text::ratio(text_arg(a, "a")?, text_arg(b, "b")?);
    Ok(to_bridge(&PyValue::Float(ratio)))
}
