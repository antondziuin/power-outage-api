//! The harness exports (`src/port.rs`): the Rust twins of `record-env/mcp_assistant_twin.py`,
//! which documents the database specs and the steps, and the wrapper of `verify_context`. Test
//! scaffolding, like `tests/`: it lives outside `src/` and is included with `#[path]`.

use super::api::{self, AssistantPrincipal, McpAssistantReader};
use jiff::Timestamp;
use mcp_address_lookup_rs::port::api::Error;
use mcp_data_rs::port::api::{McpReader, QuerySlot, query_slot};
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyInt, PyValue};
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use sources_rs::port::api::Source;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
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

/// `_number`: a 64-bit `int` or a finite `float`.
fn number(value: &Value) -> Option<f64> {
    match from_bridge(value).ok()? {
        PyValue::Int(PyInt::Small(i)) => Some(i as f64),
        PyValue::Float(x) if x.is_finite() => Some(x),
        _ => None,
    }
}

/// The bridged export `verify_context(token, encoded, signature, now=now)` with the original's
/// errors for arguments of other types; `clock` is `time.time()`.
pub fn verify_context(
    token: &Value,
    encoded: &Value,
    signature: &Value,
    now: Option<&Value>,
    clock: f64,
) -> Out {
    let (Some(encoded), Some(signature)) = (encoded.as_str(), signature.as_str()) else {
        return Err("ValueError: Signed assistant identity is required".into());
    };
    api::unbase64(signature).map_err(|e| e.to_string())?;
    let Some(token) = token.as_str() else {
        let kind = match token {
            Value::Null => "NoneType",
            other => py_args::type_name(other),
        };
        return Err(format!(
            "AttributeError: '{kind}' object has no attribute 'encode'"
        ));
    };
    let claims = api::verify_claims(token, encoded, signature).map_err(|e| e.to_string())?;
    let now = match now {
        None | Some(Value::Null) => clock,
        Some(value) => match from_bridge(value) {
            Ok(PyValue::Int(ref i)) => i.to_string().parse().unwrap_or(f64::INFINITY),
            Ok(PyValue::Float(x)) => x,
            Ok(PyValue::Bool(b)) => f64::from(u8::from(b)),
            _ => {
                let kind = py_args::type_name(value);
                let message = match kind {
                    "str" | "list" | "tuple" => {
                        format!("can only concatenate {kind} (not \"int\") to {kind}")
                    }
                    "bytes" => "can't concat int to bytes".to_string(),
                    _ => format!("unsupported operand type(s) for +: '{kind}' and 'int'"),
                };
                return Err(type_error(message));
            }
        },
    };
    if !claims.fresh(now) {
        return Err("ValueError: Invalid or expired assistant identity".into());
    }
    Ok(principal_value(&claims.principal))
}

/// An `AssistantPrincipal` as the recorder writes a result object.
fn principal_value(principal: &AssistantPrincipal) -> Value {
    json!({"$object": "AssistantPrincipal", "attrs": {"telegram_id": principal.telegram_id, "role": principal.role}})
}

/// Harness export `tools()`.
pub fn tools() -> Out {
    let tools = [
        api::assistant_tools(),
        api::admin_overview_tool(),
        api::admin_building_stats_tool(),
    ];
    Ok(Value::Array(tools.iter().map(to_bridge).collect()))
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
    let path = std::env::temp_dir().join(format!("mcp-assistant-twin-{}-{id}", std::process::id()));
    std::fs::create_dir_all(&path).map_err(|e| format!("OSError: {e}"))?;
    Ok(Folder(path))
}

/// The power database of a spec, `None` for a reader without it.
fn build(path: &Path, spec: &Value) -> Result<Option<PathBuf>, String> {
    let failed = |_| type_error("database setup failed");
    match spec {
        Value::Null => return Ok(Some(path.to_path_buf())),
        Value::String(sql) if execute(path, sql) => return Ok(Some(path.to_path_buf())),
        Value::String(_) => return Err(type_error("database setup failed")),
        _ => {}
    }
    match dict(spec)
        .filter(|m| m.len() == 1)
        .and_then(|m| m.iter().next())
    {
        Some((kind, Value::String(text))) if kind == "text" => {
            std::fs::write(path, text).map_err(failed)?;
            Ok(Some(path.to_path_buf()))
        }
        Some((kind, Value::Bool(true))) if kind == "dir" => {
            std::fs::create_dir(path).map_err(failed)?;
            Ok(Some(path.to_path_buf()))
        }
        Some((kind, Value::Bool(true))) if kind == "absent" => Ok(None),
        _ => Err(type_error(
            "database is SQL text, null, or one of text, dir, absent",
        )),
    }
}

const OPS: [(&str, usize); 6] = [
    ("call", 6),
    ("active", 3),
    ("log", 3),
    ("sql", 2),
    ("hold", 1),
    ("release", 1),
];

fn principal(value: &Value) -> Result<AssistantPrincipal, String> {
    let wrong = || type_error("a principal is [telegram_id, role]");
    let [id, role] = value.as_array().map(Vec::as_slice).ok_or_else(wrong)? else {
        return Err(wrong());
    };
    let telegram_id = match from_bridge(id) {
        Ok(PyValue::Int(PyInt::Small(i))) => i,
        _ => return Err(wrong()),
    };
    let role = role.as_str().ok_or_else(wrong)?.to_string();
    Ok(AssistantPrincipal { telegram_id, role })
}

fn sources(value: &Value) -> Result<Option<Vec<Source>>, String> {
    let wrong =
        || type_error("sources are null or a list of {id, name, provider, region, url, enabled}");
    if value.is_null() {
        return Ok(None);
    }
    let items = value.as_array().ok_or_else(wrong)?;
    let mut out = Vec::new();
    for item in items {
        let item = dict(item).filter(|m| m.len() == 6).ok_or_else(wrong)?;
        let text = |name: &str| {
            item.get(name)
                .and_then(Value::as_str)
                .map(String::from)
                .ok_or_else(wrong)
        };
        let enabled = item
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or_else(wrong)?;
        out.push(Source {
            id: text("id")?,
            name: text("name")?,
            provider: text("provider")?,
            region: text("region")?,
            url: text("url")?,
            adapter: "dtek".into(),
            enabled,
            poll_interval: None,
            fetcher: None,
        });
    }
    Ok(Some(out))
}

fn check(step: &Value) -> Result<(), String> {
    let malformed =
        || type_error("a step is a list that starts with a known name and has its arguments");
    let step = step.as_array().ok_or_else(malformed)?;
    let op = step.first().and_then(Value::as_str).ok_or_else(malformed)?;
    if OPS.iter().find(|(n, _)| *n == op).map(|(_, n)| *n) != Some(step.len()) {
        return Err(malformed());
    }
    if op == "call" || op == "active" {
        principal(&step[1])?;
        sources(&step[2])?;
    }
    if op == "call" {
        let fine = dict(&step[5]).is_some_and(|o| {
            o.keys().all(|k| k == "clock") && o.get("clock").is_none_or(|c| number(c).is_some())
        });
        if !fine {
            return Err(type_error("call options are {clock: number}"));
        }
    }
    if op == "log" && number(&step[2]).is_none() {
        return Err(type_error("log takes a value and a number"));
    }
    if op == "sql" && !step[1].is_string() {
        return Err(type_error("sql needs SQL text"));
    }
    Ok(())
}

/// A tool's observed result.
fn observed(result: Result<PyValue, Error>) -> Map<String, Value> {
    let value = match result {
        Ok(value) => json!({ "result": to_bridge(&value) }),
        Err(e) => match e.result() {
            Some(fallback) => {
                json!({ "error": e.to_string(), "reason": e.reason, "fallback": to_bridge(&fallback) })
            }
            None => json!({ "error": e.to_string() }),
        },
    };
    value.as_object().cloned().unwrap_or_default()
}

/// A reader whose monotonic clock is frozen at `clock` and whose log is collected.
fn assistant<'r>(
    reader: &'r McpReader,
    step: &[Value],
    clock: f64,
    logs: &Arc<Mutex<Vec<String>>>,
) -> Result<McpAssistantReader<'r>, String> {
    let mut assistant = McpAssistantReader::new(reader, principal(&step[1])?, sources(&step[2])?);
    assistant.monotonic = Arc::new(move || clock);
    let sink = Arc::clone(logs);
    assistant.log = Arc::new(move |m| {
        sink.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(m.to_string())
    });
    Ok(assistant)
}

fn with_logs(mut out: Map<String, Value>, logs: &Arc<Mutex<Vec<String>>>) -> Value {
    let logs = std::mem::take(&mut *logs.lock().unwrap_or_else(PoisonError::into_inner));
    if !logs.is_empty() {
        out.insert("logs".into(), json!(logs));
    }
    Value::Object(out)
}

/// Harness export `script(database, steps)`.
pub fn script(database: &Value, steps: &Value, now: Timestamp) -> Out {
    let Value::Array(steps) = steps else {
        return Err(type_error("steps must be a list"));
    };
    steps.iter().try_for_each(check)?;
    let folder = folder()?;
    let path = folder.0.join("power.db");
    api::reset_stats_log();
    let mut paths = vec![
        ("kd".to_string(), folder.0.join("kd.db")),
        ("yasno".to_string(), folder.0.join("yasno.db")),
    ];
    if let Some(power) = build(&path, database)? {
        paths.push(("power".to_string(), power));
    }
    let reader = McpReader::new(paths);
    let (mut held, mut out): (Vec<QuerySlot>, Vec<Value>) = (Vec::new(), Vec::new());
    let logs = Arc::new(Mutex::new(Vec::new()));
    for step in steps.iter().filter_map(Value::as_array) {
        out.push(match step[0].as_str().unwrap_or("") {
            "call" => {
                let clock = step[5].get("clock").and_then(number).unwrap_or(100.0);
                let assistant = assistant(&reader, step, clock, &logs)?;
                let arguments =
                    from_bridge(&step[4]).map_err(|_| type_error("arguments must be JSON data"))?;
                let name =
                    from_bridge(&step[3]).map_err(|_| type_error("name must be JSON data"))?;
                with_logs(observed(assistant.call(&name, &arguments, now)), &logs)
            }
            "active" => {
                let assistant = assistant(&reader, step, 100.0, &logs)?;
                Value::Object(observed(assistant.assert_active().map(|()| PyValue::Null)))
            }
            "log" => {
                let clock = number(&step[2]).unwrap_or_default();
                let value =
                    from_bridge(&step[1]).map_err(|_| type_error("value must be JSON data"))?;
                json!(
                    api::log_building_stats_failure(&value, clock)
                        .into_iter()
                        .collect::<Vec<_>>()
                )
            }
            "sql" => {
                if !path.is_file() || !execute(&path, step[1].as_str().unwrap_or("")) {
                    return Err(type_error(if path.is_file() {
                        "sql failed"
                    } else {
                        "sql needs a database file"
                    }));
                }
                Value::Null
            }
            "hold" => {
                let slot = query_slot().ok();
                let taken = slot.is_some();
                held.extend(slot);
                Value::Bool(taken)
            }
            _ => {
                held.pop()
                    .ok_or_else(|| type_error("release without a held slot"))?;
                Value::Null
            }
        });
    }
    drop(held);
    api::reset_stats_log();
    Ok(Value::Array(out))
}
