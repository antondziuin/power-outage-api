//! The Rust port of `reference_candidates.py`.
//!
//! The Rust API is [`api`]. The top-level function is the plain wrapper the Python binding in
//! `lib.rs` is generated from: every top-level `pub fn` here becomes a Python function, so typed
//! functions stay inside [`api`]. It takes the arguments as the bindings pass Python objects
//! (JSON values: `{"$tuple": [..]}`, `{"$bytes": [..]}`, `{"$dict": [[k, v], ..]}`, ...) and
//! iterates, measures and indexes them as Python does (support crate `py-args`), in the
//! original's order, so the same argument raises the same exception.
//!
//! Kept in Python by the bridge (`rust-anything.json`, `js_only`): `reference_candidates`, which
//! takes the app's `Database`. Its port is [`api::reference_candidates`], proved by
//! `tests/api.rs` against fixtures from the original.

#![forbid(unsafe_code)]

pub mod api;

use py_args::PyArg;
use serde_json::{Value, json};

/// Port of `reference_candidate_page` (`reference_candidates.py:8`): the wrapper over
/// [`api::reference_candidate_page`] for any arguments; returns `(sql, params)` as a tuple.
pub fn reference_candidate_page(
    table: serde_json::Value,
    sources: serde_json::Value,
    after: serde_json::Value,
    through: serde_json::Value,
    limit: serde_json::Value,
) -> Result<serde_json::Value, String> {
    // Only a `str` equals a table name; anything else is an unknown table.
    let table = table.as_str().unwrap_or_default();
    let sources = PyArg::of(&sources);
    let sources = if table == api::FALLBACK_TABLE {
        sources.items()?
    } else if api::REFERENCE_HINT_TABLES.contains(&table) && sources.py_len()? == 1 {
        vec![sources.index(0)?]
    } else {
        return Err(format!("ValueError: {}", api::UnknownReferenceTable));
    };
    let through = PyArg::of(&through).items()?;
    let after = match after {
        Value::Null => None,
        after => Some(PyArg::of(&after).items()?),
    };
    let (sql, params) =
        api::reference_candidate_page(table, &sources, after.as_deref(), &through, limit)
            .map_err(|e| format!("ValueError: {e}"))?;
    Ok(json!({"$tuple": [sql, {"$tuple": params}]}))
}
