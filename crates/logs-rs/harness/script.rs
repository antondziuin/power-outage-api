//! Rust twin of the harness exports `script` and `logging_plan` (record-env/logs_twin.py has the
//! Python twin and the step formats). Test scaffolding, included by `src/port.rs` with
//! `#[path]`: it drives `api` the way the twin drives app/logs.py.

use super::api::{self, Handler, Logging, ProviderRequest, ProviderRequestLog, RequestError};
use jiff::SignedDuration;
use jiff::civil::{DateTime, date};
use py_value::PyValue;
use py_value::bridge::{from_bridge, to_bridge};
use serde_json::{Map, Value, json};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

const MALFORMED: &str = "ValueError: malformed step";
const STR_FIELDS: [&str; 6] = [
    "source_id",
    "operation",
    "transport",
    "channel",
    "status",
    "target",
];
const OPT_FIELDS: [&str; 7] = [
    "attempt",
    "proxy_protocol",
    "proxy_server",
    "reason",
    "error_code",
    "timestamp",
    "purpose",
];
/// The `datetime` range in microseconds since the epoch: 0001-01-01 .. 9999-12-31T23:59:59.999999.
const MICROS: (i64, i64) = (-62_135_596_800_000_000, 253_402_300_799_999_999);

fn epoch() -> DateTime {
    date(1970, 1, 1).at(0, 0, 0, 0)
}

fn malformed() -> String {
    MALFORMED.to_string()
}

/// A Python `int` that is not a `bool`, within i64.
fn int(value: &Value) -> Option<i64> {
    value.as_i64().filter(|_| !value.is_f64())
}

fn opt_str(value: &Value) -> Option<Option<String>> {
    match value {
        Value::Null => Some(None),
        Value::String(s) => Some(Some(s.clone())),
        _ => None,
    }
}

const OVERFLOW: &str = "OverflowError: int too large to convert to float";

/// `float(value)` of a Python `float` or `int` (not `bool`) in the bindings' encoding.
fn number(value: &Value) -> Result<f64, String> {
    match &from_bridge(value).map_err(|_| malformed())? {
        PyValue::Float(x) => Ok(*x),
        PyValue::Int(py_value::PyInt::Small(i)) => Ok(*i as f64),
        PyValue::Int(py_value::PyInt::Big(text)) => match text.parse::<f64>() {
            Ok(x) if x.is_finite() => Ok(x),
            _ => Err(OVERFLOW.to_string()),
        },
        _ => Err(malformed()),
    }
}

fn exception(spec: &Value) -> Result<RequestError, String> {
    let spec = spec.as_object().ok_or_else(malformed)?;
    if spec
        .keys()
        .any(|k| !["exception", "message", "error_code"].contains(&k.as_str()))
    {
        return Err(malformed());
    }
    let (Some(Value::String(name)), Some(Value::String(message))) =
        (spec.get("exception"), spec.get("message"))
    else {
        return Err(malformed());
    };
    let error_code =
        opt_str(spec.get("error_code").unwrap_or(&Value::Null)).ok_or_else(malformed)?;
    if name.contains('\0') {
        return Err(malformed());
    }
    Ok(RequestError::Exception {
        name: name.clone(),
        message: message.clone(),
        error_code,
    })
}

fn request(kwargs: &Value) -> Result<ProviderRequest, String> {
    let kwargs = kwargs.as_object().ok_or_else(malformed)?;
    let text = |key: &str| match kwargs.get(key) {
        Some(Value::String(s)) => Ok(s.as_str()),
        _ => Err(malformed()),
    };
    let mut request =
        ProviderRequest::new(text("source_id")?, text("operation")?, text("transport")?);
    for (key, value) in kwargs {
        let key = key.as_str();
        if STR_FIELDS.contains(&key) {
            let value = value.as_str().ok_or_else(malformed)?.to_string();
            match key {
                "channel" => request.channel = value,
                "status" => request.status = value,
                "target" => request.target = value,
                _ => {}
            }
        } else if OPT_FIELDS.contains(&key) {
            let value = opt_str(value).ok_or_else(malformed)?;
            *match key {
                "attempt" => &mut request.attempt,
                "proxy_protocol" => &mut request.proxy_protocol,
                "proxy_server" => &mut request.proxy_server,
                "reason" => &mut request.reason,
                "error_code" => &mut request.error_code,
                "timestamp" => &mut request.timestamp,
                _ => &mut request.purpose,
            } = value;
        } else if key == "duration_ms" {
            request.duration_ms = match value {
                Value::Null => None,
                v => Some(number(v)?),
            };
        } else if key == "error" {
            request.error = match value {
                Value::Null => None,
                Value::String(s) => Some(RequestError::Text(s.clone())),
                v => Some(exception(v)?),
            };
        } else {
            return Err(malformed());
        }
    }
    Ok(request)
}

fn error(class: &str) -> Value {
    json!({ "error": class })
}

struct Run {
    clock: Arc<Mutex<DateTime>>,
    log: ProviderRequestLog,
    purpose: Option<String>,
}

/// A log whose clock is the script's.
fn new_log(
    clock: &Arc<Mutex<DateTime>>,
    maxlen: Option<i64>,
) -> Result<ProviderRequestLog, api::NegativeMaxlen> {
    let clock = clock.clone();
    let now = move || *clock.lock().unwrap_or_else(PoisonError::into_inner);
    ProviderRequestLog::with_clock(maxlen, Arc::new(now))
}

const DEFAULT_MAXLEN: Option<i64> = Some(api::MAX_PROVIDER_LOGS as i64);

impl Run {
    fn new_log(&self, maxlen: Option<i64>) -> Result<ProviderRequestLog, api::NegativeMaxlen> {
        new_log(&self.clock, maxlen)
    }

    fn query(&self, kwargs: &Value) -> Result<Value, String> {
        let kwargs = kwargs.as_object().ok_or_else(malformed)?;
        let mut texts: [Option<String>; 4] = Default::default();
        let mut limit = PyValue::Int(py_value::PyInt::Small(200));
        let mut fallback: Option<Vec<api::Item>> = None;
        for (key, value) in kwargs {
            let slot = ["source_id", "channel", "status", "operation"]
                .iter()
                .position(|k| k == key);
            if let Some(slot) = slot {
                texts[slot] = opt_str(value).ok_or_else(malformed)?;
            } else if key == "limit" {
                limit = match from_bridge(value) {
                    Ok(v @ (PyValue::Int(_) | PyValue::Float(_) | PyValue::Str(_))) => v,
                    _ => return Err(malformed()),
                };
            } else if key == "fallback_entries" {
                fallback = match value {
                    Value::Null => None,
                    Value::Array(items) => Some(
                        items
                            .iter()
                            .map(|item| {
                                let item = from_bridge(item).map_err(|_| malformed())?;
                                item.into_dict().map_err(|_| malformed())
                            })
                            .collect::<Result<_, _>>()?,
                    ),
                    _ => return Err(malformed()),
                };
            } else {
                return Err(malformed());
            }
        }
        let query = api::Query {
            source_id: texts[0].as_deref(),
            channel: texts[1].as_deref(),
            status: texts[2].as_deref(),
            operation: texts[3].as_deref(),
            fallback_entries: fallback.as_deref(),
        };
        let filtered = match self.log.query(&query) {
            Ok(filtered) => filtered,
            Err(e) => return Ok(error(e.class)),
        };
        let limit = match limit.py_int() {
            Ok(limit) => limit.saturating_i64(),
            Err(e) => return Ok(error(e.class)),
        };
        let result = filtered.capped(limit);
        let logs: Vec<Value> = result
            .logs
            .iter()
            .map(|item| to_bridge(&PyValue::Dict(item.clone())))
            .collect();
        Ok(json!({
            "count": result.count,
            "total_matching": result.total_matching,
            "summary": serde_json::to_value(result.summary).unwrap_or_default(),
            "logs": logs,
        }))
    }

    fn step(&mut self, step: &Value) -> Result<Value, String> {
        let step = step.as_array().ok_or_else(malformed)?;
        let (Some(Value::String(op)), args) = (step.first(), step.get(1..).unwrap_or_default())
        else {
            return Err(malformed());
        };
        match (op.as_str(), args) {
            ("new", []) => self.log = self.new_log(DEFAULT_MAXLEN).map_err(|e| e.to_string())?,
            ("new", [Value::Null]) => self.log = self.new_log(None).map_err(|e| e.to_string())?,
            ("new", [n]) => match self.new_log(Some(int(n).ok_or_else(malformed)?)) {
                Ok(log) => self.log = log,
                Err(_) => return Ok(error("ValueError")),
            },
            ("now", [us]) => {
                let us = int(us).ok_or_else(malformed)?;
                if !(MICROS.0..=MICROS.1).contains(&us) {
                    return Ok(error("OverflowError"));
                }
                let at = epoch()
                    .checked_add(SignedDuration::from_micros(us))
                    .map_err(|_| malformed())?;
                *self.clock.lock().unwrap_or_else(PoisonError::into_inner) = at;
            }
            ("purpose", [p]) => self.purpose = opt_str(p).ok_or_else(malformed)?,
            ("record", [kwargs]) => {
                let request = match request(kwargs) {
                    Err(e) if e == OVERFLOW => return Ok(error("OverflowError")),
                    request => request?,
                };
                let entry = self.log.record(request, self.purpose.as_deref());
                return Ok(to_bridge(&PyValue::Dict(entry.to_item())));
            }
            ("clear", [source, Value::Bool(reset)]) => {
                let source = opt_str(source).ok_or_else(malformed)?;
                return Ok(json!(self.log.clear(source.as_deref(), *reset)));
            }
            ("query", [kwargs]) => return self.query(kwargs),
            _ => return Err(malformed()),
        }
        Ok(Value::Null)
    }
}

/// The harness export `script(steps)`.
pub fn script(steps: &Value) -> Result<Value, String> {
    let steps = steps.as_array().ok_or_else(malformed)?;
    let clock = Arc::new(Mutex::new(epoch()));
    let mut run = Run {
        log: new_log(&clock, DEFAULT_MAXLEN).map_err(|e| e.to_string())?,
        clock,
        purpose: None,
    };
    steps
        .iter()
        .map(|step| run.step(step))
        .collect::<Result<Vec<_>, _>>()
        .map(Value::Array)
}

/// `PurePath(text)` has no anchor and no `..`, and the text no NUL.
fn relative_ok(text: &str) -> bool {
    !text.contains('\0')
        && Path::new(text)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// `os.path.relpath(path, sandbox)` with `/` separators.
fn relative(path: &Path, sandbox: &Path) -> String {
    let rest = path.strip_prefix(sandbox).unwrap_or(path);
    let parts: Vec<String> = rest
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn describe(handler: &Handler, sandbox: &Path) -> Value {
    let mut out = Map::new();
    out.insert("level".into(), json!(handler.level()));
    let format = (!matches!(handler, Handler::Shared(_))).then_some(api::FORMAT);
    out.insert("format".into(), json!(format));
    let fields = match handler {
        Handler::Console => json!({"kind": "console", "stream": "stderr"}),
        Handler::RotatingFile {
            path,
            max_bytes,
            backups,
        } => json!({
            "kind": "file", "path": relative(path, sandbox), "max_bytes": max_bytes,
            "backups": backups, "encoding": "utf-8", "delay": true,
        }),
        Handler::Shared(shared) => json!({
            "kind": "shared", "path": relative(&shared.path, sandbox),
            "max_bytes": shared.max_bytes, "backups": shared.backups,
        }),
    };
    out.extend(fields.as_object().cloned().unwrap_or_default());
    Value::Object(out)
}

enum Call<'a> {
    Touch(&'a str),
    Configure([&'a str; 3], i64, i64),
}

fn call(value: &Value) -> Result<Call<'_>, String> {
    match value.as_array().map(Vec::as_slice) {
        Some([Value::String(touch), Value::String(path)])
            if touch == "touch" && !path.is_empty() && relative_ok(path) =>
        {
            Ok(Call::Touch(path))
        }
        Some(
            [
                Value::String(level),
                Value::String(file),
                Value::String(shared),
                max,
                backups,
            ],
        ) => {
            if !relative_ok(file) || !relative_ok(shared) {
                return Err(malformed());
            }
            let (max, backups) = (
                int(max).ok_or_else(malformed)?,
                int(backups).ok_or_else(malformed)?,
            );
            Ok(Call::Configure([level, file, shared], max, backups))
        }
        _ => Err(malformed()),
    }
}

/// The harness export `logging_plan(calls, uvicorn_propagate)`, in a fresh sandbox folder.
pub fn logging_plan(calls: &Value, uvicorn_propagate: bool) -> Result<Value, String> {
    static RUNS: AtomicU64 = AtomicU64::new(0);
    let calls: Vec<Call<'_>> = calls
        .as_array()
        .ok_or_else(malformed)?
        .iter()
        .map(call)
        .collect::<Result<_, _>>()?;
    let run = RUNS.fetch_add(1, Ordering::Relaxed);
    let sandbox = std::env::temp_dir().join(format!("logs-rs-{}-{run}", std::process::id()));
    std::fs::create_dir_all(&sandbox).map_err(|e| format!("OSError: {e}"))?;
    let mut logging = Logging::new(uvicorn_propagate);
    let mut out = Vec::new();
    for call in calls {
        let Call::Configure([level, file, shared], max_bytes, backups) = call else {
            if let Call::Touch(path) = call {
                let path = sandbox.join(path);
                let made = path.parent().map_or(Ok(()), std::fs::create_dir_all);
                made.and_then(|()| std::fs::File::create(&path).map(drop))
                    .map_err(|e| format!("OSError: {e}"))?;
            }
            out.push(Value::Null);
            continue;
        };
        let in_sandbox = |p: &str| sandbox.join(p).to_string_lossy().into_owned();
        let file = if file.is_empty() {
            String::new()
        } else {
            in_sandbox(file)
        };
        let shared = if py_text::strip(shared).is_empty() {
            shared.to_string()
        } else {
            in_sandbox(shared)
        };
        let result = logging.configure(level, &file, &shared, max_bytes, backups);
        let handlers = |list: &[Arc<Handler>]| -> Vec<Value> {
            list.iter().map(|h| describe(h, &sandbox)).collect()
        };
        out.push(json!({
            "error": result.err().map(|e| e.class),
            "root_level": logging.root_level,
            "root": handlers(&logging.root),
            "uvicorn": handlers(&logging.uvicorn),
            "httpx": logging.level_of("httpx"),
            "httpcore": logging.level_of("httpcore"),
        }));
    }
    let _ = std::fs::remove_dir_all(&sandbox);
    Ok(Value::Array(out))
}
