//! The Rust port of `logs.py`.
//!
//! The typed API is [`api`]. The top-level functions are the Python bindings: `classify_error`
//! is the original's export; the others are harness exports (rust-anything.json) whose Python
//! twins in `record-env/logs_twin.py` drive the exports that cannot cross the bindings:
//! `infer_source_id` (`*urls`), exception objects, `ProviderRequestLog` (a class with a clock and
//! a ContextVar) and `configure_logging` (process-wide logging handlers). The drivers of `script`
//! and `logging_plan` are in `harness/script.rs`, outside `src/`, like a test.

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;

use py_value::bridge::{repr, truthy};
use serde_json::{Value, json};

/// Port of `classify_error` (`logs.py:70`). A value that is neither None, a `str` nor an
/// exception is classified as the original does it: by `type(exc).__name__` and `str(exc)`.
pub fn classify_error(exc: serde_json::Value) -> Result<serde_json::Value, String> {
    let error = match &exc {
        Value::Null => None,
        Value::String(text) => Some(api::RequestError::Text(text.clone())),
        other => Some(api::RequestError::Exception {
            name: py_args::type_name(other).to_string(),
            message: repr(other),
            error_code: None,
        }),
    };
    let (code, text) = api::classify_error(error.as_ref());
    Ok(json!({ "$tuple": [code, text] }))
}

/// Harness export: `infer_source_id(*urls, fallback=fallback)` (`logs.py:45`).
pub fn infer_source(
    urls: serde_json::Value,
    fallback: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let urls = py_args::PyArg::of(&urls).items().map_err(|_| {
        format!(
            "TypeError: app.logs.infer_source_id() argument after * must be an iterable, not {}",
            py_args::type_name(&urls)
        )
    })?;
    let texts: Vec<&str> = urls.iter().filter_map(Value::as_str).collect();
    if let Some(source) = api::known_source(texts.iter().copied()) {
        return Ok(json!(source));
    }
    if truthy(&fallback) {
        return Ok(fallback);
    }
    let host = api::first_host(texts.iter().copied());
    Ok(json!(
        host.unwrap_or_else(|| api::DEFAULT_SOURCE.to_string())
    ))
}

/// Harness export: `classify_error` of an exception of class `name` made with the one argument
/// `message`, with an `error_code` attribute when one is given.
pub fn classify_exception(
    name: String,
    message: String,
    error_code: Option<String>,
) -> Result<serde_json::Value, String> {
    if name.contains('\0') {
        return Err("ValueError: type name must not contain null characters".to_string());
    }
    let error = api::RequestError::Exception {
        name,
        message,
        error_code,
    };
    let (code, text) = api::classify_error(Some(&error));
    Ok(json!({ "$tuple": [code, text] }))
}

/// Harness export: a `ProviderRequestLog` driven by steps (`logs.py:114`).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&steps)
}

/// Harness export: the line `logging.Formatter(FORMAT)` writes (`logs.py:17`), in this
/// machine's time zone as `time.localtime` applies it (`api::crt_zone` on Windows).
pub fn format_record(
    created_ns: i64,
    level: i64,
    name: String,
    message: String,
    exc_text: Option<String>,
    stack_info: Option<String>,
) -> Result<String, String> {
    let record = api::LogRecord {
        created_ns,
        level,
        name: &name,
        message: &message,
        exc_text: exc_text.as_deref(),
        stack_info: stack_info.as_deref(),
    };
    let system = jiff::tz::TimeZone::system();
    let zone = if cfg!(windows) {
        api::crt_zone(&system, jiff::Timestamp::now())
    } else {
        system
    };
    api::format_record(&record, &zone).map_err(|e| e.to_string())
}

/// Harness export: the handlers and levels `configure_logging` (`logs.py:281`) leaves after
/// each call.
pub fn logging_plan(
    calls: serde_json::Value,
    uvicorn_propagate: bool,
) -> Result<serde_json::Value, String> {
    harness::logging_plan(&calls, uvicorn_propagate)
}
