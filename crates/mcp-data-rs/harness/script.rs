//! The harness export `script` (`src/port.rs`): the Rust twin of `record-env/mcp_data_twin.py`,
//! which documents the databases and the steps. Test scaffolding, like `tests/`: it lives outside
//! `src/` and is included with `#[path]`.

use super::api::{Column, McpReader, QuerySlot, Schema, query_slot};
use py_value::{PyInt, PyValue};
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Strings longer than this many characters come back as `{"$len", "$fnv"}`.
const LONG: usize = 300;
/// Bridge encoding: ints beyond this travel as `{"$int": text}` (the bindings' `_BIG`).
const BIG: i64 = 1 << 53;
const OPS: [(&str, usize); 9] = [
    ("call", 3),
    ("sql", 3),
    ("seconds", 2),
    ("acquire", 1),
    ("release", 1),
    ("files", 1),
    ("snapshot", 2),
    ("unchanged", 2),
    ("race", 5),
];

fn type_error(message: impl std::fmt::Display) -> String {
    format!("TypeError: {message}")
}

/// A one-key object whose key starts with `$`: a marker of the bindings, not a Python `dict`.
pub fn is_marker(map: &Map<String, Value>) -> bool {
    map.len() == 1 && map.keys().all(|k| k.starts_with('$'))
}

/// A Python argument as the bindings pass it.
pub fn from_bridge(value: &Value) -> PyValue {
    match value {
        Value::Null => PyValue::Null,
        Value::Bool(b) => PyValue::Bool(*b),
        Value::Number(n) if n.is_f64() => PyValue::Float(n.as_f64().unwrap_or(f64::NAN)),
        Value::Number(n) => PyValue::Int(
            n.as_i64()
                .map_or_else(|| PyInt::Big(n.to_string()), PyInt::Small),
        ),
        Value::String(s) => PyValue::Str(s.clone()),
        Value::Array(items) => PyValue::List(items.iter().map(from_bridge).collect()),
        Value::Object(map) => match map.iter().next() {
            Some((key, Value::String(text))) if map.len() == 1 && key == "$int" => PyValue::Int(
                text.parse()
                    .map_or_else(|_| PyInt::Big(text.clone()), PyInt::Small),
            ),
            Some((key, Value::String(text))) if map.len() == 1 && key == "$num" => {
                PyValue::Float(match text.as_str() {
                    "Infinity" => f64::INFINITY,
                    "-Infinity" => f64::NEG_INFINITY,
                    "-0" => -0.0,
                    _ => f64::NAN,
                })
            }
            _ => PyValue::Dict(
                map.iter()
                    .map(|(k, v)| (k.clone(), from_bridge(v)))
                    .collect(),
            ),
        },
    }
}

fn fnv64(data: &[u8]) -> String {
    let hash = data.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{hash:016x}")
}

/// A result in the bridge encoding, long strings shrunk as the twin does.
fn to_bridge(value: &PyValue) -> Value {
    match value {
        PyValue::Null => Value::Null,
        PyValue::Bool(b) => Value::Bool(*b),
        PyValue::Int(PyInt::Small(i)) if (-BIG..=BIG).contains(i) => Value::from(*i),
        PyValue::Int(i) => json!({"$int": i.to_string()}),
        PyValue::Float(x) if x.is_nan() => json!({"$num": "NaN"}),
        PyValue::Float(x) if x.is_infinite() => {
            json!({"$num": if *x > 0.0 { "Infinity" } else { "-Infinity" }})
        }
        PyValue::Float(x) if *x == 0.0 && x.is_sign_negative() => json!({"$num": "-0"}),
        PyValue::Float(x) => Value::from(*x),
        PyValue::Str(s) if s.chars().count() > LONG => {
            json!({"$len": s.chars().count(), "$fnv": fnv64(s.as_bytes())})
        }
        PyValue::Str(s) => Value::String(s.clone()),
        PyValue::List(items) => Value::Array(items.iter().map(to_bridge).collect()),
        PyValue::Dict(map) => {
            Value::Object(map.iter().map(|(k, v)| (k.clone(), to_bridge(v))).collect())
        }
    }
}

fn repr(value: &Value) -> String {
    from_bridge(value).repr()
}

/// `sqlite3.connect(path).executescript(sql)`, every row of every statement stepped.
fn execute(path: &Path, sql: &str) -> rusqlite::Result<()> {
    Connection::open(path)?.execute_batch(sql)
}

/// The temporary folder of one script, removed when the script ends.
struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn build(
    folder: &Path,
    index: usize,
    name: &str,
    spec: &Value,
    paths: &HashMap<String, PathBuf>,
) -> Result<PathBuf, String> {
    let path = folder.join(format!("db{index}.db"));
    let failed = |_| type_error(format!("setup of {} failed", py_text::repr(name)));
    let built = match spec {
        Value::Null => Some(path),
        Value::String(sql) => {
            execute(&path, sql).map_err(|e| failed(e.to_string()))?;
            Some(path)
        }
        Value::Object(map) if map.len() == 1 && !is_marker(map) => match map.iter().next() {
            Some((kind, Value::String(other))) if kind == "same" => paths.get(other).cloned(),
            Some((kind, Value::String(text))) if kind == "text" => {
                std::fs::write(&path, text).map_err(|e| failed(e.to_string()))?;
                Some(path)
            }
            Some((kind, Value::Bool(true))) if kind == "dir" => {
                std::fs::create_dir(&path).map_err(|e| failed(e.to_string()))?;
                Some(path)
            }
            _ => None,
        },
        _ => None,
    };
    built.ok_or_else(|| {
        type_error(format!(
            "database {} is null, SQL text or one of same, text, dir",
            py_text::repr(name)
        ))
    })
}

fn outcome(result: Result<PyValue, py_value::PyError>) -> Value {
    match result {
        Ok(value) => to_bridge(&value),
        Err(error) => json!({"error": error.to_string()}),
    }
}

/// `script(databases, steps)`: one result per step.
pub fn script(databases: &Value, steps: &Value) -> Result<Value, String> {
    static RUNS: AtomicU64 = AtomicU64::new(0);
    let Some(databases) = databases.as_object().filter(|m| !is_marker(m)) else {
        return Err(type_error("databases must map names to specs"));
    };
    let Some(steps) = steps.as_array() else {
        return Err(type_error("steps must be a list"));
    };
    let mut parsed = Vec::with_capacity(steps.len());
    for step in steps {
        let Some((Value::String(op), args)) = step.as_array().and_then(|s| s.split_first()) else {
            return Err(type_error("a step is a list that starts with its name"));
        };
        if !OPS.contains(&(op.as_str(), args.len() + 1)) {
            return Err(type_error(format!("malformed step {}", py_text::repr(op))));
        }
        parsed.push((op.as_str(), args));
    }
    let run = RUNS.fetch_add(1, Ordering::SeqCst);
    let folder =
        Folder(std::env::temp_dir().join(format!("mcp-data-twin-{}-{run}", std::process::id())));
    std::fs::create_dir_all(&folder.0).map_err(type_error)?;
    let mut paths = HashMap::new();
    let mut order = Vec::new();
    for (index, (name, spec)) in databases.iter().enumerate() {
        let path = build(&folder.0, index, name, spec, &paths)?;
        paths.insert(name.clone(), path.clone());
        order.push((name.clone(), path));
    }
    let mut reader = McpReader::new(order);
    let path_of = |name: &Value| match name.as_str().and_then(|n| paths.get(n)) {
        Some(path) if path.is_file() => Ok(path.clone()),
        _ => Err(type_error(format!("no database file {}", repr(name)))),
    };
    let (mut held, mut snapshots): (Vec<QuerySlot>, HashMap<String, Vec<u8>>) =
        (Vec::new(), HashMap::new());
    let mut out = Vec::with_capacity(parsed.len());
    for (op, args) in parsed {
        out.push(match op {
            "call" => outcome(reader.call(&from_bridge(&args[0]), &from_bridge(&args[1]))),
            "sql" => {
                let Value::String(sql) = &args[1] else {
                    return Err(type_error("sql needs SQL text"));
                };
                execute(&path_of(&args[0])?, sql)
                    .map_err(|_| type_error(format!("sql on {} failed", repr(&args[0]))))?;
                Value::Null
            }
            "seconds" => {
                reader.query_seconds = match from_bridge(&args[0]) {
                    PyValue::Float(x) => x,
                    PyValue::Int(ref i) => i.to_string().parse().unwrap_or(f64::INFINITY),
                    _ => return Err(type_error("seconds needs a number")),
                };
                Value::Null
            }
            "acquire" => match query_slot().ok() {
                Some(slot) => {
                    held.push(slot);
                    Value::Bool(true)
                }
                None => Value::Bool(false),
            },
            "release" => {
                held.pop()
                    .ok_or_else(|| type_error("release without a held slot"))?;
                Value::Null
            }
            "files" => {
                let entries = std::fs::read_dir(&folder.0).map_err(type_error)?;
                let mut names: Vec<String> = entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                json!(names)
            }
            "snapshot" => {
                let bytes = std::fs::read(path_of(&args[0])?).map_err(type_error)?;
                snapshots.insert(args[0].as_str().unwrap_or_default().to_string(), bytes);
                Value::Null
            }
            "unchanged" => {
                let Some(before) = args[0].as_str().and_then(|n| snapshots.get(n)) else {
                    return Err(type_error(format!("no snapshot of {}", repr(&args[0]))));
                };
                let now = std::fs::read(path_of(&args[0])?).map_err(type_error)?;
                Value::Bool(&now == before)
            }
            _ => {
                // race: another writer changes a database right after the dictionaries load.
                let Value::String(sql) = &args[3] else {
                    return Err(type_error("race needs SQL text"));
                };
                let (target, sql) = (path_of(&args[2])?, sql.clone());
                reader.after_dictionaries = Some(Box::new(move || execute(&target, &sql)));
                let result = outcome(reader.call(&from_bridge(&args[0]), &from_bridge(&args[1])));
                reader.after_dictionaries = None;
                result
            }
        });
    }
    Ok(Value::Array(out))
}

/// Harness export of `_quote`.
pub fn quote(identifier: Value) -> Result<String, String> {
    match identifier {
        Value::String(identifier) => Ok(super::api::quote(&identifier)),
        _ => Err("TypeError: identifier must be a str".into()),
    }
}

/// Harness export of `_secret`.
pub fn secret(column: Value) -> Result<bool, String> {
    match column {
        Value::String(column) => Ok(super::api::secret(&column)),
        _ => Err("TypeError: column must be a str".into()),
    }
}

/// Harness export of `_integer`.
pub fn integer(value: Value, name: Value, minimum: Value, maximum: Value) -> Result<Value, String> {
    let Value::String(name) = name else {
        return Err("TypeError: name must be a str".into());
    };
    let bound = |v: &Value| match from_bridge(v) {
        PyValue::Int(PyInt::Small(i)) => Some(i),
        _ => None,
    };
    let (Some(minimum), Some(maximum)) = (bound(&minimum), bound(&maximum)) else {
        return Err("TypeError: minimum and maximum must be 64-bit ints".into());
    };
    let value = from_bridge(&value);
    super::api::integer(&value, &name, minimum, maximum)
        .map(Value::from)
        .map_err(|e| e.to_string())
}

/// Harness export of the callback `McpReader._authorizer(schema, views)` returns, with the
/// schema given as table name to column names.
pub fn authorize(args: [Value; 7]) -> Result<i64, String> {
    let [columns, views, action, first, second, db_name, trigger] = args;
    let names = |v: &Value| -> Option<Vec<String>> {
        v.as_array()?
            .iter()
            .map(|n| n.as_str().map(String::from))
            .collect()
    };
    let columns: Option<Vec<(String, Vec<String>)>> = columns
        .as_object()
        .filter(|map| !is_marker(map))
        .and_then(|map| {
            map.iter()
                .map(|(t, c)| Some((t.clone(), names(c)?)))
                .collect()
        });
    let Some(columns) = columns else {
        return Err("TypeError: columns must map table names to lists of column names".into());
    };
    let Some(views) = names(&views) else {
        return Err("TypeError: views must be a list of names".into());
    };
    let action = match from_bridge(&action) {
        PyValue::Int(PyInt::Small(a)) => i32::try_from(a).unwrap_or(-1),
        PyValue::Int(PyInt::Big(_)) => -1,
        _ => return Err("TypeError: action must be an int".into()),
    };
    let text = |v: &Value| match v {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err("TypeError: first, second, db_name and trigger must be str or None".to_string()),
    };
    let (first, second, db_name, trigger) = (
        text(&first)?,
        text(&second)?,
        text(&db_name)?,
        text(&trigger)?,
    );
    let column = |name: String| Column {
        name,
        r#type: String::new(),
        nullable: true,
        primary_key: false,
    };
    let schema: Schema = columns
        .into_iter()
        .map(|(t, names)| (t, names.into_iter().map(column).collect()))
        .collect();
    let authorizer = super::api::Authorizer::new(&schema, &views);
    let (first, second) = (first.as_deref(), second.as_deref());
    // SQLITE_OK is 0, SQLITE_DENY 1.
    let allowed = authorizer.allows(
        action,
        first,
        second,
        db_name.as_deref(),
        trigger.as_deref(),
    );
    Ok(i64::from(!allowed))
}
