//! The Rust twins of the harness exports (record-env/fetchers_twin.py documents them) and the
//! argument handling of the bridged functions: Python's dynamic typing on the bindings' JSON
//! encoding.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use crate::port::api::{
    self, BROWSER_HEADERS, BoxFuture, BrowserSide, CLOSE_TIMEOUT, DRIVER_START_TIMEOUT, FetchEnv,
    FetchResult, Fetcher, HTTP_RETRY_DELAY, MESSAGES_JS, NAVIGATION_QUEUE_WAIT,
    NO_IMPLICIT_PROXY_BYPASS, ProxyError, READY_JS, REBROWSER_DEFAULT_ENV, SCHEDULE_URL, Settings,
    USER_AGENT,
};
use py_value::bridge::{from_bridge, repr, to_bridge, truthy};

const KINDS: [&str; 4] = ["value", "raise", "timeout_error", "hang"];

fn malformed(what: &str) -> String {
    format!("TypeError: malformed {what}")
}

/// The single key of a bindings marker (`{"$tuple": [...]}`), if `value` is one.
fn marker(value: &Value) -> Option<&str> {
    let map = value.as_object()?;
    let key = map.keys().next()?;
    (map.len() == 1 && key.starts_with('$')).then_some(key.as_str())
}

/// `type(value).__name__`.
fn type_name(value: &Value) -> &'static str {
    py_args::type_name(value)
}

/// `str(value)`.
fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => repr(other),
    }
}

/// A number as Python turns it into a float: `Ok(None)` for a value that is not a number,
/// `OverflowError` for an int too large.
fn as_float(value: &Value) -> Result<Option<f64>, String> {
    let overflow = || "OverflowError: int too large to convert to float".to_string();
    Ok(match value {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => match n.as_i64() {
            Some(i) if !n.is_f64() => Some(i as f64),
            _ if !n.is_f64() => Some(n.to_string().parse::<f64>().map_err(|_| overflow())?),
            _ => n.as_f64(),
        },
        Value::Object(map) => match (marker(value), map.values().next()) {
            (Some("$int"), Some(Value::String(text))) => {
                let x: f64 = text.parse().map_err(|_| overflow())?;
                if x.is_infinite() {
                    return Err(overflow());
                }
                Some(x)
            }
            (Some("$float"), Some(Value::String(text))) => text.parse().ok(),
            (Some("$num"), Some(n)) => Some(match n.as_str() {
                Some("Infinity") => f64::INFINITY,
                Some("-Infinity") => f64::NEG_INFINITY,
                Some("-0") => -0.0,
                _ => f64::NAN,
            }),
            _ => None,
        },
        _ => None,
    })
}

/// `sanitize_user_agent(agent)` on any value.
pub fn sanitize_user_agent(agent: &Value) -> Result<String, String> {
    if !truthy(agent) {
        return Ok(String::new());
    }
    match agent {
        Value::String(s) => Ok(api::sanitize_user_agent(Some(s))),
        _ if marker(agent) == Some("$bytes") => {
            Err("TypeError: a bytes-like object is required, not 'str'".into())
        }
        _ => Err(format!(
            "AttributeError: '{}' object has no attribute 'replace'",
            type_name(agent)
        )),
    }
}

/// `browser_connection_failed(value)` for a value the bindings pass.
pub fn connection_failed_of(error: Option<&Value>) -> bool {
    match error {
        None | Some(Value::Null) => false,
        Some(v) if marker(v) == Some("$undefined") => false,
        Some(v) => api::browser_connection_failed(Some(&ProxyError::new(type_name(v), py_str(v)))),
    }
}

/// `connection_failed(name, message)`.
pub fn connection_failed(name: &Value, message: &Value) -> Result<bool, String> {
    match (name, message) {
        (Value::Null, _) => Ok(api::browser_connection_failed(None)),
        (Value::String(name), Value::String(message)) if !name.contains('\0') => Ok(
            api::browser_connection_failed(Some(&ProxyError::new(name, message.as_str()))),
        ),
        _ => Err(malformed("error")),
    }
}

/// The message of the `TypeError` `value + 15.0` raises for a value that is not a number.
fn add_error(value: &Value) -> String {
    let name = type_name(value);
    match name {
        "str" | "list" | "tuple" => {
            format!("TypeError: can only concatenate {name} (not \"float\") to {name}")
        }
        "bytes" => "TypeError: can't concat float to bytes".into(),
        _ => format!("TypeError: unsupported operand type(s) for +: '{name}' and 'float'"),
    }
}

/// `operation_timeout(SimpleNamespace(browser_timeout=value))`.
pub fn operation_timeout_of(value: &Value) -> Result<f64, String> {
    let browser_timeout = as_float(value)?.ok_or_else(|| add_error(value))?;
    let settings = Settings {
        browser_timeout,
        ..default_settings()
    };
    Ok(api::operation_timeout(&settings))
}

fn default_settings() -> Settings {
    let vars: std::collections::BTreeMap<String, String> = Default::default();
    // INFALLIBLE: the defaults of every variable parse.
    Settings::from_vars(&vars, std::path::Path::new(".")).expect("default settings")
}

/// `rebrowser_env(env)`.
pub fn rebrowser_env(env: &Value) -> Result<Value, String> {
    let keys: Vec<&str> = REBROWSER_DEFAULT_ENV.iter().map(|(k, _)| *k).collect();
    let map = env.as_object().ok_or_else(|| malformed("env"))?;
    let valid = map
        .iter()
        .all(|(k, v)| keys.contains(&k.as_str()) && v.as_str().is_some_and(|v| !v.contains('\0')));
    if !valid {
        return Err(malformed("env"));
    }
    let after = api::rebrowser_env_with(|key| map.get(key)?.as_str().map(String::from));
    Ok(Value::Object(
        after
            .into_iter()
            .map(|(k, v)| (k.to_string(), json!(v)))
            .collect(),
    ))
}

/// `f"{timeout:.0f}"`, with the errors `format` raises for other values.
fn format_timeout(timeout: &Value) -> Result<String, String> {
    if let Value::String(_) = timeout {
        return Err("ValueError: Unknown format code 'f' for object of type 'str'".into());
    }
    match as_float(timeout)? {
        Some(x) => Ok(api::format_0f(x)),
        None => Err(format!(
            "TypeError: unsupported format string passed to {}.__format__",
            type_name(timeout)
        )),
    }
}

/// `bounded_error(timeout, what)`.
pub fn bounded_error(timeout: &Value, what: &Value) -> Result<Value, String> {
    let text = format_timeout(timeout)?;
    let message = format!("Браузер не відповів за {text} с ({})", py_str(what));
    Ok(json!({"class": "BrowserTimeout", "message": message}))
}

/// The error side of a harness operation under `deadline`.
enum Failure {
    Own(ProxyError),
    Expired(ProxyError),
}

/// Sets its flag when it is dropped before the operation finished: the operation was cancelled.
struct Cancelled {
    flag: Arc<AtomicBool>,
    finished: bool,
}

impl Drop for Cancelled {
    fn drop(&mut self) {
        if !self.finished {
            self.flag.store(true, Ordering::SeqCst);
        }
    }
}

async fn operation(kind: &str, flag: Arc<AtomicBool>) -> Result<&'static str, Failure> {
    let mut guard = Cancelled {
        flag,
        finished: false,
    };
    let result = match kind {
        "value" => Ok("done"),
        "raise" => Err(Failure::Own(ProxyError::new("ValueError", "boom"))),
        "timeout_error" => Err(Failure::Own(ProxyError::new(
            "TimeoutError",
            "site timeout",
        ))),
        _ => std::future::pending().await,
    };
    guard.finished = true;
    result
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))
}

/// `deadline_run(kind, timeout)`, and `bounded_run(kind, timeout, what)` when `what` is given.
pub fn deadline_run(kind: &Value, timeout: &Value, what: Option<&Value>) -> Result<Value, String> {
    let kind = kind
        .as_str()
        .filter(|k| KINDS.contains(k))
        .ok_or_else(|| malformed("kind"))?;
    let number = matches!(timeout, Value::Bool(_) | Value::Number(_))
        || matches!(marker(timeout), Some("$int" | "$float" | "$num"));
    if kind == "hang" {
        let small = number && as_float(timeout).ok().flatten().is_some_and(|t| t <= 0.2);
        // A huge negative int is small too: the OverflowError comes later, from the deadline.
        let negative_big = marker(timeout) == Some("$int")
            && timeout["$int"].as_str().is_some_and(|t| t.starts_with('-'));
        if !small && !negative_big {
            return Err(malformed("hang"));
        }
    }
    let expired = match what {
        // bounded() formats its error inside the run: a format error is the run's error, and
        // the operation is never awaited.
        Some(what) => match format_timeout(timeout) {
            Ok(text) => api::browser_timeout(format!(
                "Браузер не відповів за {text} с ({})",
                py_str(what)
            )),
            Err(e) => return Ok(json!({"error": e, "cancelled": false})),
        },
        None => api::fetch_error("expired"),
    };
    let flag = Arc::new(AtomicBool::new(false));
    let out = match timeout {
        Value::Null => Ok(None),
        _ => match as_float(timeout) {
            Ok(Some(t)) => Ok(Some(t)),
            Ok(None) => Err(ProxyError::new(
                "TypeError",
                format!(
                    "unsupported operand type(s) for +: 'float' and '{}'",
                    type_name(timeout)
                ),
            )),
            Err(e) => Err(ProxyError::new(
                "OverflowError",
                e.split_once(": ").map_or(e.as_str(), |p| p.1),
            )),
        },
    };
    let result = match out {
        Err(e) => Err(Failure::Own(e)),
        Ok(limit) => {
            let rt = runtime()?;
            let op = operation(kind, flag.clone());
            rt.block_on(api::deadline(
                op,
                limit.unwrap_or(f64::INFINITY),
                Failure::Expired(expired),
            ))
        }
    };
    let mut out = match result {
        Ok(value) => json!({"ok": value}),
        Err(Failure::Own(e)) => json!({"error": e.to_text(), "same": false}),
        Err(Failure::Expired(e)) => json!({"error": e.to_text(), "same": true}),
    };
    if what.is_some()
        && let Some(map) = out.as_object_mut()
    {
        map.remove("same");
    }
    out["cancelled"] = json!(flag.load(Ordering::SeqCst));
    Ok(out)
}

/// A stub fetcher of `fallback_run`.
struct Stub {
    name: String,
    result: Result<FetchResult, ProxyError>,
    calls: Mutex<usize>,
    closed: AtomicBool,
}

fn stub(spec: &Value) -> Result<Stub, String> {
    let map = spec.as_object().ok_or_else(|| malformed("stub"))?;
    let name = map
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed("stub"))?;
    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let result = match keys.as_slice() {
        ["error", "name"] => {
            let error = map["error"].as_array().filter(|e| e.len() == 2);
            let parts = error.and_then(|e| Some((e[0].as_str()?, e[1].as_str()?)));
            let (class, message) = parts
                .filter(|(class, _)| ascii_identifier(class))
                .ok_or_else(|| malformed("stub"))?;
            Err(ProxyError::new(class, message))
        }
        ["html", "messages", "name"] => {
            let html = map["html"].as_str().ok_or_else(|| malformed("stub"))?;
            let messages = from_bridge(&map["messages"])
                .ok()
                .filter(|m| !py_value::bridge::deeper_than(m, 51))
                .ok_or_else(|| malformed("stub"))?;
            Ok(FetchResult {
                html: html.to_string(),
                messages,
            })
        }
        _ => return Err(malformed("stub")),
    };
    Ok(Stub {
        name: name.to_string(),
        result,
        calls: Mutex::new(0),
        closed: AtomicBool::new(false),
    })
}

fn ascii_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

impl Fetcher for Stub {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn fetch<'a>(&'a self, _url: &'a str) -> BoxFuture<'a, Result<FetchResult, ProxyError>> {
        *self.calls.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        let result = self.result.clone();
        Box::pin(async move { result })
    }

    fn aclose(&self) -> BoxFuture<'_, ()> {
        self.closed.store(true, Ordering::SeqCst);
        Box::pin(async {})
    }
}

/// `fallback_run(primary, secondary)`.
pub fn fallback_run(primary: &Value, secondary: &Value) -> Result<Value, String> {
    let stubs = [Arc::new(stub(primary)?), Arc::new(stub(secondary)?)];
    let lines: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sink = lines.clone();
    let log = Arc::new(move |level: &str, message: String| {
        sink.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(json!([level, message]));
    });
    let fetcher = api::FallbackFetcher::with_log(stubs[0].clone(), stubs[1].clone(), log);
    let rt = runtime()?;
    let outcome = rt.block_on(async {
        let outcome = match fetcher.fetch("https://example.test/ua/shutdowns").await {
            Ok(r) => json!({"html": r.html, "messages": to_bridge(&r.messages)}),
            Err(e) => json!({"error": e.to_text()}),
        };
        fetcher.aclose().await;
        outcome
    });
    let calls: Vec<usize> = stubs
        .iter()
        .map(|s| *s.calls.lock().unwrap_or_else(|e| e.into_inner()))
        .collect();
    let closed: Vec<bool> = stubs
        .iter()
        .map(|s| s.closed.load(Ordering::SeqCst))
        .collect();
    let log: Vec<Value> = lines.lock().unwrap_or_else(|e| e.into_inner()).clone();
    Ok(
        json!({"name": fetcher.name(), "outcome": outcome, "calls": calls, "closed": closed, "log": log}),
    )
}

/// The browser side of `build_fetcher_kind`: a fetcher named `browser` that keeps its
/// `park_idle`.
#[derive(Default)]
struct Browsers(Mutex<Option<bool>>);

struct BrowserStub;

impl Fetcher for BrowserStub {
    fn name(&self) -> String {
        "browser".into()
    }

    fn fetch<'a>(&'a self, _url: &'a str) -> BoxFuture<'a, Result<FetchResult, ProxyError>> {
        Box::pin(async { Err(api::fetch_error("no browser in the harness")) })
    }

    fn aclose(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

impl BrowserSide for Browsers {
    fn browser_fetcher(&self, _settings: Arc<Settings>, park_idle: bool) -> Arc<dyn Fetcher> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(park_idle);
        Arc::new(BrowserStub)
    }
}

/// `build_fetcher_kind(attrs)`.
pub fn build_fetcher_kind(attrs: &Value) -> Result<Value, String> {
    let map = attrs
        .as_object()
        .filter(|m| m.keys().all(|k| k == "fetcher" || k == "browser_park_idle"))
        .ok_or_else(|| malformed("settings"))?;
    let fetcher = match map.get("fetcher") {
        None => {
            return Err(
                "AttributeError: 'types.SimpleNamespace' object has no attribute 'fetcher'".into(),
            );
        }
        Some(Value::String(s)) => s.clone(),
        // bytes.strip().lower() is never equal to a str: the fallback.
        Some(v) if marker(v) == Some("$bytes") => "auto".into(),
        Some(v) => {
            return Err(format!(
                "AttributeError: '{}' object has no attribute 'strip'",
                type_name(v)
            ));
        }
    };
    let settings = Settings {
        fetcher,
        browser_park_idle: map.get("browser_park_idle").is_none_or(truthy),
        ..default_settings()
    };
    let browsers = Browsers::default();
    let built = api::build_fetcher(Arc::new(settings), &browsers, FetchEnv::default());
    let park_idle = *browsers.0.lock().unwrap_or_else(|e| e.into_inner());
    let browser = json!({"type": "BrowserFetcher", "name": "browser", "park_idle": park_idle});
    let http = json!({"type": "HttpFetcher", "name": "http"});
    Ok(match built.name().as_str() {
        "http" => http,
        "browser" => browser,
        name => {
            json!({"type": "FallbackFetcher", "name": name, "primary": browser, "secondary": http})
        }
    })
}

/// `constants()`.
pub fn constants() -> Value {
    let headers: Map<String, Value> = BROWSER_HEADERS
        .iter()
        .map(|(k, v)| (k.to_string(), json!(v)))
        .collect();
    let rebrowser: Map<String, Value> = REBROWSER_DEFAULT_ENV
        .iter()
        .map(|(k, v)| (k.to_string(), json!(v)))
        .collect();
    let mro = ["RuntimeError", "Exception", "BaseException", "object"];
    let fetch_mro: Vec<&str> = ["FetchError"].iter().chain(&mro).copied().collect();
    let timeout_mro: Vec<&str> = ["BrowserTimeout"]
        .iter()
        .chain(&fetch_mro)
        .copied()
        .collect();
    json!({
        "USER_AGENT": USER_AGENT,
        "HTTP_RETRY_DELAY": HTTP_RETRY_DELAY,
        "NO_IMPLICIT_PROXY_BYPASS": NO_IMPLICIT_PROXY_BYPASS,
        "CLOSE_TIMEOUT": CLOSE_TIMEOUT,
        "DRIVER_START_TIMEOUT": DRIVER_START_TIMEOUT,
        "NAVIGATION_QUEUE_WAIT": NAVIGATION_QUEUE_WAIT,
        "BROWSER_HEADERS": headers,
        "READY_JS": READY_JS,
        "MESSAGES_JS": MESSAGES_JS,
        "REBROWSER_DEFAULT_ENV": rebrowser,
        "SCHEDULE_URL": SCHEDULE_URL,
        "FetchError": fetch_mro,
        "BrowserTimeout": timeout_mro,
        "FetchResult": ["html", "messages"],
        "names": [api::HttpFetcher::NAME, "browser"],
    })
}
