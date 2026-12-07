//! The Rust port of `journal_codec.py`.
//!
//! The Rust API is [`api`] (GLOSSARY: `JournalCodec`); CPython's `json` comes from the shared
//! support crate `py-json` (rust/py-json). The top-level functions are the plain wrappers the
//! Python bindings in `lib.rs` are generated from: every top-level `pub fn` here becomes a
//! Python function, so typed functions stay inside [`api`]. They take and return JSON values the way the
//! bindings pass Python objects (`{"$bytes": [...]}` for `bytes`) and reproduce what the
//! original does with any argument the recorded cases give it.
//!
//! Kept in Python by the bridge (`rust-anything.json`, `js_only`): `decode` (takes a callable),
//! `encode` and `mean_encoded_size` (ADR-012: compressed bytes may differ), `codec_status`
//! (takes a `sqlite3.Connection`), and the exception classes. Their ports are in [`api`],
//! proved by `tests/api.rs`.

#![forbid(unsafe_code)]

pub mod api;

use serde_json::{Value, json};

/// `Err("Class: message")` for the bindings (`lib.rs` `error`, `src/exceptions.rs`).
fn raise(class: &str, message: impl std::fmt::Display) -> String {
    format!("{class}: {message}")
}

/// A Python argument as `value[i]` sees it: bytes, a sequence, or something else.
enum Indexable {
    Ints(Vec<Value>),
    Str(usize),
    Dict(usize),
    Set(usize),
    NoLen(&'static str),
}

fn indexable(value: &Value) -> Indexable {
    match value {
        Value::Array(items) => Indexable::Ints(items.clone()),
        Value::String(s) => Indexable::Str(s.chars().count()),
        Value::Object(o) if o.len() == 1 => match o.iter().next() {
            Some((k, Value::Array(items))) if k == "$bytes" || k == "$tuple" => {
                Indexable::Ints(items.clone())
            }
            Some((k, Value::Array(items))) if k == "$set" => Indexable::Set(items.len()),
            Some((k, Value::Array(items))) if k == "$dict" => Indexable::Dict(items.len()),
            Some((k, _)) if k == "$int" => Indexable::NoLen("int"),
            Some((k, _)) if k == "$float" || k == "$num" => Indexable::NoLen("float"),
            _ => Indexable::Dict(1),
        },
        Value::Object(o) => Indexable::Dict(o.len()),
        Value::Null => Indexable::NoLen("NoneType"),
        Value::Bool(_) => Indexable::NoLen("bool"),
        Value::Number(n) if n.is_f64() => Indexable::NoLen("float"),
        Value::Number(_) => Indexable::NoLen("int"),
    }
}

/// A sequence item used as an `int` (Python's `bool` is one).
fn int_item(items: &[Value], i: usize) -> Result<i128, String> {
    match items.get(i) {
        Some(Value::Bool(b)) => Ok(i128::from(*b)),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(i128::from)
            .ok_or_else(|| raise("TypeError", "unsupported operand type(s)")),
        _ => Err(raise("TypeError", "unsupported operand type(s)")),
    }
}

/// Port of `dictionary_id` (`journal_codec.py:47`): the wrapper over [`api::dictionary_id`]
/// for any value Python's indexing accepts (bytes, and lists or tuples of ints).
pub fn dictionary_id(value: serde_json::Value) -> Result<Option<i64>, String> {
    let not_zlib = || raise("UndecodableValue", api::UndecodableValue::NotZlib);
    let items = match indexable(&value) {
        Indexable::Ints(items) => items,
        Indexable::Str(n) | Indexable::Dict(n) | Indexable::Set(n) if n < 2 => {
            return Err(not_zlib());
        }
        Indexable::Dict(_) => return Err(raise("KeyError", 0)),
        Indexable::Str(_) | Indexable::Set(_) => {
            return Err(raise("TypeError", "unsupported operand type(s)"));
        }
        Indexable::NoLen(name) => {
            return Err(raise(
                "TypeError",
                format!("object of type '{name}' has no len()"),
            ));
        }
    };
    if items.len() < 2 {
        return Err(not_zlib());
    }
    // Python evaluates `value[1]` only once the first byte passed.
    let cmf = int_item(&items, 0)?;
    if cmf & 0x0F != 8 || cmf >> 4 > 7 {
        return Err(not_zlib());
    }
    let flg = int_item(&items, 1)?;
    if ((cmf << 8) | flg).rem_euclid(31) != 0 {
        return Err(not_zlib());
    }
    if flg & 0x20 == 0 {
        return Ok(None);
    }
    if items.len() < 6 {
        return Err(raise(
            "UndecodableValue",
            api::UndecodableValue::TruncatedHeader,
        ));
    }
    let mut key: i64 = 0;
    for i in 2..6 {
        let byte = u8::try_from(int_item(&items, i)?)
            .map_err(|_| raise("ValueError", "bytes must be in range(0, 256)"))?;
        key = (key << 8) | i64::from(byte);
    }
    Ok(Some(key))
}

/// Port of `blank_house_identity` (`journal_codec.py:102`).
pub fn blank_house_identity(payload_text: String) -> Result<String, String> {
    api::blank_house_identity(&payload_text).map_err(|e| e.to_string())
}

/// Port of `build_dictionary` (`journal_codec.py:121`); returns `bytes`.
///
/// `budget` defaults to `ZDICT_MAX` in the source.
pub fn build_dictionary(
    payload_texts: Vec<String>,
    budget: Option<i64>,
) -> Result<serde_json::Value, String> {
    let budget = budget.unwrap_or(api::ZDICT_MAX as i64);
    let zdict = api::build_dictionary(&payload_texts, budget).map_err(|e| e.to_string())?;
    Ok(json!({ "$bytes": zdict }))
}

/// Port of `rebuild_due` (`journal_codec.py:158`).
pub fn rebuild_due(
    has_dictionary: bool,
    events: i64,
    recent_mean: Option<f64>,
    sample_bytes: f64,
    age_seconds: f64,
) -> Result<bool, String> {
    Ok(api::rebuild_due(
        has_dictionary,
        events,
        recent_mean,
        sample_bytes,
        age_seconds,
    ))
}
