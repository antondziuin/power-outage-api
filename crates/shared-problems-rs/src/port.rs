//! The Rust port of `shared_problems.py`.
//!
//! The Rust API is [`api`] (GLOSSARY: `SharedProblems`). The top-level function is the plain
//! wrapper the Python binding in `lib.rs` is generated from: every top-level `pub fn` here becomes
//! a Python function, so typed functions stay inside [`api`].
//!
//! Kept in Python by the bridge (`rust-anything.json`, `js_only`): `format_problem` (it takes a
//! `logging.LogRecord`) and the `SharedProblemsHandler` class. Their ports are
//! [`api::format_problem`] and [`api::SharedProblems`], proved by `tests/api.rs` against what the
//! original wrote (`tests/fixtures/cpython.json`, `make_fixtures.py`).

#![forbid(unsafe_code)]

pub mod api;

use serde_json::Value;

/// The `str` items of a JSON list, as a set comprehension over the original's argument sees
/// them (other items are skipped there).
fn strings(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .filter_map(Value::as_str)
        .map(String::from)
        .collect()
}

/// Port of `redact` (`shared_problems.py:45`): `secret_values` is any iterable, as in the
/// original; `None` (the bindings' default) is the original's default `()`.
pub fn redact(text: String, secret_values: Option<serde_json::Value>) -> Result<String, String> {
    let not_iterable = |kind: &str| Err(format!("TypeError: '{kind}' object is not iterable"));
    let secrets = match &secret_values.unwrap_or(Value::Null) {
        Value::Null => Vec::new(),
        Value::Bool(_) => return not_iterable("bool"),
        Value::Number(n) => return not_iterable(if n.is_f64() { "float" } else { "int" }),
        Value::String(text) => text.chars().map(String::from).collect(),
        Value::Array(items) => strings(items),
        Value::Object(o) => match o.iter().next() {
            Some((k, Value::Array(items))) if o.len() == 1 && (k == "$tuple" || k == "$set") => {
                strings(items)
            }
            Some((k, _)) if o.len() == 1 && k == "$int" => return not_iterable("int"),
            Some((k, _)) if o.len() == 1 && (k == "$float" || k == "$num") => {
                return not_iterable("float");
            }
            Some((k, _)) if o.len() == 1 && k.starts_with('$') => Vec::new(),
            _ => o.keys().cloned().collect(),
        },
    };
    Ok(api::redact(&text, &secrets))
}
