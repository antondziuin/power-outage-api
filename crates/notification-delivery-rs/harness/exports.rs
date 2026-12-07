//! The plain harness exports (`message`, `positive_seconds`, `bot_url`) over any value the
//! bindings carry (the recorder's encoding: `$tuple`, `$bytes`, `$dict`, `$int`, ...), as
//! `record-env/notification_delivery_twin.py` calls `_message`, `_positive_seconds` and
//! `_TelegramTransport`. Test scaffolding, like `tests/`: outside `src/`, included with `#[path]`.

use super::api;
use py_args::PyArg;
use py_value::bridge::{repr, truthy};
use py_value::{PyInt, PyValue};
use serde_json::Value;

/// An omitted argument (`{"$undefined": true}`) is `None`, as the driver hands the original.
fn arg(value: &Value) -> &Value {
    match value.as_object() {
        Some(map) if map.len() == 1 && map.contains_key("$undefined") => &Value::Null,
        _ => value,
    }
}

/// `dict.get(key)` of a dict argument (string keys, or `$dict` pairs whose key is that str).
fn get<'a>(notice: PyArg<'a>, key: &str) -> Option<&'a Value> {
    match notice {
        PyArg::Dict(map) => map.get(key),
        PyArg::Pairs(pairs) => pairs.iter().rev().find_map(|pair| match pair.as_array() {
            Some(kv) if kv.len() == 2 && kv[0].as_str() == Some(key) => Some(&kv[1]),
            _ => None,
        }),
        _ => None,
    }
}

/// `_message(notice)`.
pub fn message(notice: &Value) -> Result<Value, String> {
    let notice = PyArg::of(arg(notice));
    if !matches!(notice, PyArg::Dict(_) | PyArg::Pairs(_)) {
        let kind = notice.type_name();
        return Err(format!(
            "AttributeError: '{kind}' object has no attribute 'get'"
        ));
    }
    let field = |key: &str| {
        get(notice, key).map(|v| {
            let text = v.as_str().map_or_else(|| repr(v), str::to_string);
            (truthy(v), text)
        })
    };
    let text = api::message_with(field).map_err(|e| e.to_string())?;
    Ok(Value::String(text))
}

/// `float(value)` of bytes: ASCII only, ASCII whitespace stripped (`Py_ISSPACE`).
fn bytes_seconds(items: &[Value]) -> Option<f64> {
    let bytes: Vec<u8> = items
        .iter()
        .map(|b| b.as_u64().and_then(|b| u8::try_from(b).ok()))
        .collect::<Option<_>>()?;
    let text = std::str::from_utf8(&bytes).ok().filter(|t| t.is_ascii())?;
    let text = text.trim_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    if text.starts_with(|c: char| ('\x1c'..='\x1f').contains(&c))
        || text.ends_with(|c: char| ('\x1c'..='\x1f').contains(&c))
    {
        return None;
    }
    api::positive_seconds(&PyValue::Str(text.to_string()))
}

/// `_positive_seconds(value)`: a float or `None`.
pub fn positive_seconds(value: &Value) -> Result<Value, String> {
    let value = arg(value);
    let seconds = match (value, PyArg::of(value)) {
        (Value::Bool(_), _) => None,
        (Value::Number(n), _) => match n.as_i64() {
            Some(i) => api::positive_seconds(&PyValue::Int(PyInt::Small(i))),
            None => n
                .as_f64()
                .and_then(|x| api::positive_seconds(&PyValue::Float(x))),
        },
        (Value::String(text), _) => api::positive_seconds(&PyValue::Str(text.clone())),
        (_, PyArg::Seq("bytes", items)) => bytes_seconds(items),
        // `$int` past i64 (past 7 days, or below 0) and `$num` markers (NaN, infinities, -0.0):
        // none is a positive finite count of seconds; other types are refused.
        _ => None,
    };
    Ok(seconds.map_or(Value::Null, |x| serde_json::json!(x)))
}

/// `str(_TelegramTransport(token, transport=...)._url)`: `primary_bot_token(token)` (a str, or
/// the str items of a list or tuple; any other value has none), then the credential check.
pub fn bot_url(token: &Value) -> Result<String, String> {
    let items: Vec<&str> = match PyArg::of(arg(token)) {
        PyArg::Str(text) => vec![text],
        PyArg::Seq("list" | "tuple", items) => items.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    let primary = telegram_auth_rs::port::api::primary_bot_token(items);
    api::bot_url(&primary).map_err(|e| e.to_string())
}
