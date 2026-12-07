//! The harness exports (`src/port.rs`): the Rust twins of `record-env/mcp_building_stats_twin.py`,
//! which documents the database specs, the steps and the options. Test scaffolding, like
//! `tests/`: it lives outside `src/` and is included with `#[path]`.

use super::api::{self, Hook, Limits, Probes, ReportSlot, Scan, Seconds};
use mcp_data_rs::port::api::{McpReader, QUERY_SECONDS, QuerySlot, query_slot};
use py_sqlite_rows::Cell;
use py_value::{PyError, PyInt, PyValue};
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const NOW: &str = "2026-11-23T12:00:00+00:00";
const CLOCK: f64 = 100.0;
const LIMITS: [&str; 7] = [
    "MAX_SCAN_SECONDS",
    "MAX_SINGLE_SOURCE_SCAN_SECONDS",
    "MAX_SCAN_BYTES",
    "MAX_SCAN_RESPONSES",
    "MAX_SCAN_BUILDINGS",
    "MAX_GROUPS",
    "MAX_PENDING_BYTES",
];
const OPTIONS: [&str; 8] = [
    "single_source",
    "diagnostics",
    "limits",
    "query_seconds",
    "now",
    "clock",
    "tick",
    "after_first_parse",
];
const OPS: [(&str, usize); 4] = [("stats", 3), ("sql", 2), ("hold", 2), ("release", 2)];

fn type_error(message: impl std::fmt::Display) -> String {
    format!("TypeError: {message}")
}

/// A Python argument as the bindings pass it; `None` for a value outside JSON (tuple, bytes, ...).
fn py(value: &Value) -> Option<PyValue> {
    py_value::bridge::from_bridge(value).ok()
}

/// A plain dict argument (not a marker of the bindings).
fn dict(value: &Value) -> Option<&Map<String, Value>> {
    value
        .as_object()
        .filter(|m| !(m.len() == 1 && m.keys().all(|k| k.starts_with('$'))))
}

/// `_int64`: an `int` (not a `bool`) in the 64-bit range.
fn int64(value: &Value) -> Option<i64> {
    match py(value)? {
        PyValue::Int(PyInt::Small(i)) => Some(i),
        _ => None,
    }
}

/// `_seconds`: a 64-bit `int` or a finite `float`.
fn seconds(value: &Value) -> Option<Seconds> {
    match py(value)? {
        PyValue::Int(PyInt::Small(i)) => Some(Seconds::Int(i)),
        PyValue::Float(x) if x.is_finite() => Some(Seconds::Float(x)),
        _ => None,
    }
}

/// `sqlite3.connect(path, timeout=0).executescript(sql)`; `Err(None)` is a `sqlite3.Error`,
/// `Err(Some(..))` the `ValueError` of a script holding a NUL character.
fn execute(path: &Path, sql: &str) -> Result<(), Option<PyError>> {
    if sql.contains('\0') {
        return Err(Some(PyError::new("ValueError", "embedded null character")));
    }
    let conn = Connection::open(path).map_err(|_| None)?;
    conn.busy_timeout(Duration::ZERO).map_err(|_| None)?;
    conn.execute_batch(sql).map_err(|_| None)
}

/// The exception a script raises for a failed `execute`.
fn failure(error: Option<PyError>, message: &str) -> String {
    error.map_or_else(|| type_error(message), |e| e.to_string())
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
    let name = format!(
        "mcp-building-stats-twin-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    );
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
        Value::String(sql) => {
            execute(path, sql).map_err(|e| failure(e, "database setup failed"))?;
            return Ok(power());
        }
        _ => {}
    }
    match dict(spec)
        .filter(|m| m.len() == 1)
        .and_then(|m| m.iter().next())
    {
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

/// Slots a script holds, released when it ends.
#[derive(Default)]
struct Held {
    report: Vec<ReportSlot>,
    query: Vec<QuerySlot>,
}

pub fn script(database: &Value, steps: &Value) -> Result<Value, String> {
    let Value::Array(steps) = steps else {
        return Err(type_error("steps must be a list"));
    };
    for step in steps {
        let Some((Value::String(op), args)) = step.as_array().and_then(|s| s.split_first()) else {
            return Err(type_error("a step is a list that starts with its name"));
        };
        if OPS.iter().find(|(name, _)| name == op).map(|(_, n)| *n) != Some(args.len() + 1) {
            return Err(type_error(format!("malformed step {}", py_text::repr(op))));
        }
        if (op == "hold" || op == "release")
            && !matches!(args[0].as_str(), Some("report" | "query"))
        {
            return Err(type_error("hold and release take report or query"));
        }
    }
    let folder = folder()?;
    let path = folder.0.join("power.db");
    let mut reader = McpReader::new(build(&path, database)?);
    let mut held = Held::default();
    let mut out = Vec::new();
    for step in steps.iter().filter_map(Value::as_array) {
        let result = match (step[0].as_str(), &step[1..]) {
            (Some("stats"), [ids, options]) => stats(&mut reader, &path, ids, options)?,
            (Some("sql"), [sql]) => {
                let Some(sql) = sql.as_str().filter(|_| path.is_file()) else {
                    return Err(type_error("sql needs SQL text and a database file"));
                };
                execute(&path, sql).map_err(|e| failure(e, "sql failed"))?;
                Value::Null
            }
            (Some("hold"), [kind]) if kind == "report" => {
                let slot = api::report_slot();
                let taken = slot.is_some();
                held.report.extend(slot);
                Value::Bool(taken)
            }
            (Some("hold"), _) => {
                let slot = query_slot().ok();
                let taken = slot.is_some();
                held.query.extend(slot);
                Value::Bool(taken)
            }
            (_, [kind]) => {
                let released = match kind == "report" {
                    true => held.report.pop().is_some(),
                    false => held.query.pop().is_some(),
                };
                if !released {
                    return Err(type_error("release without a held slot"));
                }
                Value::Null
            }
            _ => return Err(type_error("malformed step")),
        };
        out.push(result);
    }
    Ok(Value::Array(out))
}

/// The options of a `stats` step, checked as `_options` checks them.
struct Options {
    limits: Limits,
    now: py_datetime::Naive,
}

fn options(options: &Value) -> Result<Options, String> {
    let known = dict(options).filter(|m| m.keys().all(|k| OPTIONS.contains(&k.as_str())));
    let options =
        known.ok_or_else(|| type_error("stats options must be a dict of known options"))?;
    let bad_limits = || {
        type_error("limits must map module limits to 64-bit ints (or finite floats for seconds)")
    };
    let empty = Map::new();
    let limits = match options.get("limits") {
        None => &empty,
        Some(value) => dict(value).ok_or_else(bad_limits)?,
    };
    let mut patched = Limits::default();
    for (name, value) in limits {
        let int = || int64(value).ok_or_else(bad_limits);
        let secs = || seconds(value).ok_or_else(bad_limits);
        match name.as_str() {
            "MAX_SCAN_SECONDS" => patched.scan_seconds = secs()?,
            "MAX_SINGLE_SOURCE_SCAN_SECONDS" => patched.single_source_seconds = secs()?,
            "MAX_SCAN_BYTES" => patched.bytes = int()?,
            "MAX_SCAN_RESPONSES" => patched.responses = int()?,
            "MAX_SCAN_BUILDINGS" => patched.buildings = int()?,
            "MAX_GROUPS" => patched.groups = int()?,
            "MAX_PENDING_BYTES" => patched.pending_bytes = int()?,
            _ => return Err(bad_limits()),
        }
    }
    debug_assert!(limits.keys().all(|k| LIMITS.contains(&k.as_str())));
    for name in ["query_seconds", "clock", "tick"] {
        if options.get(name).is_some_and(|v| seconds(v).is_none()) {
            return Err(type_error(format!("{name} must be a finite number")));
        }
    }
    let now = options.get("now").map_or(Some(NOW), Value::as_str);
    let writer = options
        .get("after_first_parse")
        .map_or(Some(""), Value::as_str);
    let (Some(now), Some(_)) = (now, writer) else {
        return Err(type_error("now and after_first_parse must be str"));
    };
    if !options.get("diagnostics").is_none_or(Value::is_boolean) {
        return Err(type_error("diagnostics must be a bool"));
    }
    let invalid = || {
        format!(
            "ValueError: Invalid isoformat string: {}",
            py_text::repr(now)
        )
    };
    let (local, offset) = py_datetime::fromisoformat(now).ok_or_else(invalid)?;
    let offset = offset.ok_or_else(|| type_error("now must have an offset"))?;
    Ok(Options {
        limits: patched,
        now: py_datetime::Naive(local.0 - offset),
    })
}

fn float(options: &Value, name: &str, default: f64) -> f64 {
    options
        .get(name)
        .and_then(seconds)
        .map_or(default, Seconds::as_f64)
}

fn stats(reader: &mut McpReader, path: &Path, ids: &Value, raw: &Value) -> Result<Value, String> {
    let ids: Option<Vec<String>> = ids.as_array().and_then(|items| {
        items
            .iter()
            .map(|i| i.as_str().map(str::to_string))
            .collect()
    });
    let ids = ids.ok_or_else(|| type_error("source_ids must be a list of str"))?;
    let Options { limits, now } = options(raw)?;
    let clock = Arc::new(Mutex::new(float(raw, "clock", CLOCK)));
    let tick = float(raw, "tick", 0.0);
    let read = Arc::clone(&clock);
    let moved = Arc::clone(&clock);
    let before_source: Hook = Box::new(move || {
        *moved.lock().unwrap_or_else(PoisonError::into_inner) += tick;
        Ok(())
    });
    // None: the writer has not run; Some(true): its SQL failed.
    let failed: Arc<Mutex<Option<bool>>> = Arc::default();
    let after_parse = raw["after_first_parse"].as_str().map(|sql| {
        let (sql, path, failed) = (sql.to_string(), path.to_path_buf(), Arc::clone(&failed));
        Box::new(move || {
            let mut state = failed.lock().unwrap_or_else(PoisonError::into_inner);
            if state.is_some() {
                return Ok(());
            }
            *state = Some(false);
            match execute(&path, &sql) {
                Err(Some(error)) => Err(error),
                Err(None) => {
                    *state = Some(true);
                    Ok(())
                }
                Ok(()) => Ok(()),
            }
        }) as Hook
    });
    let probes = Probes {
        monotonic: Arc::new(move || *read.lock().unwrap_or_else(PoisonError::into_inner)),
        now: Box::new(move || now),
        before_source: Some(before_source),
        after_parse,
    };
    reader.query_seconds = float(raw, "query_seconds", QUERY_SECONDS);
    let want = raw["diagnostics"].as_bool().unwrap_or(true);
    let mut found = Vec::new();
    let mut collect =
        |d: &api::Diagnostics| found.push(serde_json::to_value(d).unwrap_or_default());
    let single = raw["single_source"] == Value::Bool(true);
    let scan = Scan { limits, probes };
    let result =
        scan.cached_building_stats(reader, &ids, single, want.then_some(&mut collect as _));
    let mut out = match result {
        Ok(sources) => json!({ "result": serde_json::to_value(sources).unwrap_or_default() }),
        Err(error) => json!({ "error": error.to_string() }),
    };
    if *failed.lock().unwrap_or_else(PoisonError::into_inner) == Some(true) {
        return Err(type_error("after_first_parse SQL failed"));
    }
    if want {
        out["diagnostics"] = Value::Array(found);
    }
    Ok(out)
}

/// `_instant(value).isoformat()`, or `None`.
pub fn instant(value: &Value) -> Value {
    let at = match py(value).map(PyValue::into_str) {
        Some(Ok(text)) => api::instant(&Cell::Text(text)),
        _ => None,
    };
    at.map_or(Value::Null, |at| Value::String(api::iso(at)))
}

fn entry(value: &Value) -> Result<api::Dict, String> {
    let entry = dict(value).and_then(|_| py(value)?.into_dict().ok());
    entry.ok_or_else(|| type_error("entry must be a dict"))
}

/// `_groups(entry)` as `[sorted codes, partial]`.
pub fn groups(value: &Value) -> Result<Value, String> {
    let (codes, partial) = api::groups(&entry(value)?).map_err(|e| e.to_string())?;
    Ok(json!([codes, partial]))
}

/// `_deferred_groups(entry)` as ASCII text, or `None`.
pub fn deferred_groups(value: &Value) -> Result<Value, String> {
    let compact = api::deferred_groups(&entry(value)?);
    Ok(compact.map_or(Value::Null, |(codes, partial)| {
        Value::String(api::compact(&codes, partial))
    }))
}
