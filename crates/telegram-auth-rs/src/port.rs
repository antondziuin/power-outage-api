//! The Rust port of `telegram_auth.py`.
//!
//! The Rust API is [`api`]. The top-level functions are the plain wrappers the Python bindings in
//! `lib.rs` are generated from: every top-level `pub fn` here becomes a Python function, so typed
//! functions stay inside [`api`]. They take the original's arguments as the bindings pass them
//! (any Python value as JSON: `{"$tuple": [...]}` for a tuple) and reproduce what the original
//! does with each.
//!
//! Kept in Python by the bridge (`rust-anything.json`, `js_only`): the exception classes
//! `TelegramAuthError` (a `ValueError`) and `TelegramNotConfigured`; `src/exceptions.rs` defines
//! classes of the same names for the bindings.

#![forbid(unsafe_code)]

pub mod api;

use crate::pynum::Num;
use serde_json::{Value, json};

/// The text items of a `bot_token` argument: a `str`, or the `str` items of a list or tuple.
fn token_items(value: &Value) -> Vec<&str> {
    let items = match value {
        Value::String(text) => return vec![text.as_str()],
        Value::Array(items) => items,
        Value::Object(o) if o.len() == 1 => match o.get("$tuple") {
            Some(Value::Array(items)) => items,
            _ => return Vec::new(),
        },
        _ => return Vec::new(),
    };
    items.iter().filter_map(Value::as_str).collect()
}

/// Port of `parse_bot_tokens` (`telegram_auth.py:45`): a tuple of the tokens.
pub fn parse_bot_tokens(bot_token: serde_json::Value) -> Result<serde_json::Value, String> {
    Ok(json!({"$tuple": api::parse_bot_tokens(token_items(&bot_token))}))
}

/// Port of `primary_bot_token` (`telegram_auth.py:66`).
pub fn primary_bot_token(bot_token: serde_json::Value) -> Result<String, String> {
    Ok(api::primary_bot_token(token_items(&bot_token)))
}

/// The `init_data` argument as the bindings pass it: any Python value, or a `str` that cannot be
/// encoded to UTF-8 because it holds a lone surrogate. A Rust `String` cannot hold one, so the
/// generic conversion would fail with `UnicodeEncodeError`; the original refuses such a `str` as
/// bad data (`telegram_auth.py:84-87`, since commit 2040c19).
pub enum InitData {
    Value(Value),
    Unencodable,
}

impl crate::pyconv::FromPy for InitData {
    fn from_py(obj: &pyo3::Bound<'_, pyo3::PyAny>) -> Result<Self, String> {
        use pyo3::types::{PyAnyMethods, PyString};
        if obj.is_instance_of::<PyString>() && obj.extract::<String>().is_err() {
            return Ok(Self::Unencodable);
        }
        crate::pyconv::from_py(obj).map(Self::Value)
    }
}

/// Port of `validate_init_data` (`telegram_auth.py:71`): the verified user as a dict.
///
/// `now` defaults to `None` (`time.time()`), `max_age` to `300` and `future_skew` to `30`; any
/// int or float works, compared the way Python compares them.
pub fn validate_init_data(
    init_data: crate::port::InitData,
    bot_token: serde_json::Value,
    now: Option<crate::pynum::Num>,
    max_age: Option<crate::pynum::Num>,
    future_skew: Option<crate::pynum::Num>,
) -> Result<serde_json::Value, String> {
    let max_age = max_age.unwrap_or(Num::Int(api::MAX_AGE));
    let future_skew = future_skew.unwrap_or(Num::Int(api::FUTURE_SKEW));
    let tokens = api::parse_bot_tokens(token_items(&bot_token));
    let fail = |e: api::TelegramAuthError| format!("{}: {e}", e.class());
    // Not a `str`, or one that cannot be encoded: bad data once a token is configured.
    let init_data = match &init_data {
        InitData::Value(Value::String(text)) => text.as_str(),
        _ if tokens.is_empty() => return Err(fail(api::TelegramAuthError::NotConfigured)),
        InitData::Value(_) | InitData::Unencodable => {
            return Err(fail(api::TelegramAuthError::Data));
        }
    };
    let now = now.unwrap_or_else(|| {
        let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        Num::Float(since.map_or(0.0, |d| d.as_secs_f64()))
    });
    let fresh = |date: i64| {
        let age = now - Num::Int(date);
        !(age > max_age || age < -future_skew)
    };
    let user = api::validate_init_data_with(init_data, &tokens, fresh).map_err(fail)?;
    serde_json::to_value(user).map_err(|e| format!("TypeError: {e}"))
}
