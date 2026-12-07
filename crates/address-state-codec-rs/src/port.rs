//! The Rust port of `address_state_codec.py`.
//!
//! The Rust API is [`api`]. The top-level functions are the plain wrappers the Python bindings in
//! `lib.rs` are generated from (every top-level `pub fn` here becomes a Python function). They
//! take a stored value as the bindings pass it (`str`, `{"$bytes": [...]}`, `None`, anything
//! else) and return what the original returns.
//!
//! Kept in Python (`rust-anything.json`, `js_only`) and ported in [`api`], proved by
//! `tests/api.rs` on fixtures from the original: `enabled` and `replace_equivalent` (they take a
//! `sqlite3.Connection`) and `pack` (its zlib bytes differ from CPython's, ADR-012).

#![forbid(unsafe_code)]

pub mod api;

use api::Stored;
use py_value::bridge::{deeper_than, to_bridge};
use serde_json::Value;

/// Nesting the bindings hand back to Python: their conversion recurses once per level, and the
/// recorder records `RecursionError` for deeper results (rust/notes/unit-playbook.md).
const MAX_BRIDGE_DEPTH: usize = 1000;

/// Runs `f` on the stored value a Python argument stands for (`{"$bytes": [...]}` is `bytes`).
fn with_stored<T>(value: &Value, f: impl FnOnce(Stored<'_>) -> T) -> T {
    let one_key = value.as_object().is_some_and(|map| map.len() == 1);
    let bytes: Option<Vec<u8>> = (value.get("$bytes").and_then(Value::as_array))
        .filter(|_| one_key)
        .map(|items| {
            items
                .iter()
                .filter_map(|b| u8::try_from(b.as_u64()?).ok())
                .collect()
        });
    f(match (value, &bytes) {
        (Value::Null, _) => Stored::Null,
        (Value::String(text), _) => Stored::Text(text),
        (_, Some(bytes)) => Stored::Bytes(bytes),
        _ => Stored::Other,
    })
}

/// Port of `text` (`address_state_codec.py:30`).
pub fn text(value: serde_json::Value) -> Result<Option<String>, String> {
    with_stored(&value, |stored| {
        api::text(stored).map(|t| t.map(|t| t.into_owned()))
    })
    .map_err(|e| format!("{}: {e}", e.class()))
}

/// Port of `state` (`address_state_codec.py:34`).
pub fn state(value: serde_json::Value) -> Result<Option<serde_json::Value>, String> {
    match with_stored(&value, api::state).map_err(|e| e.to_string())? {
        Some(state) if deeper_than(&state, MAX_BRIDGE_DEPTH) => {
            Err("RecursionError: maximum recursion depth exceeded".to_string())
        }
        state => Ok(state.as_ref().map(to_bridge)),
    }
}
