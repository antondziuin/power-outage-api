//! The pydantic request models of the original's routes (rust/notes/p5-routes-plan.md section 4
//! item 4), one module per module of app/, each validated from a `py_value::PyValue` (the body as
//! `json.loads` gives it, or the query dict of `OutageQuery`) as pydantic 2.12 does in Python mode,
//! with `ConfigDict(extra="forbid")`, its field and model validators, and `model_dump`.
//!
//! Every model implements [`pydantic_compat::Model`]: `model_validate` gives the typed model or
//! the `ValidationError` (errors in pydantic's order, the type, loc and msg pydantic gives);
//! `validate_at(value, &[Loc::Key("body".into())])` puts the errors under FastAPI's `body`
//! location; `dump()` gives `model_dump()` with `exclude_unset`, `exclude_none` and `include`.
//! Fields with a default hold the default when unset; `fields_set` is `model_fields_set`.
//!
//! `BootstrapRequest` and `BootstrapOwner` (app/subscription_bootstrap.py) are not repeated here:
//! they live in `subscription_bootstrap_rs::port::api::model`.

#![forbid(unsafe_code)]

pub mod address_api;
pub mod admin;
pub mod admin_sweep_api;
pub mod bot_api;
pub mod client_api;
pub mod integration_api;
pub mod kd_api;
pub mod mcp_auth;
pub mod proxy;
pub mod service_auth;
pub mod yasno_api;

pub use pydantic_compat::{Dump, ErrorDetail, FieldsSet, Given, Loc, Model, ValidationError};

use pydantic_compat::Errors;

/// `str.strip()` with Python's whitespace.
pub(crate) fn strip(text: &str) -> &str {
    py_text::strip(text)
}

/// bot_api's `_safe_text`: no character below U+0020 and no U+007F.
pub(crate) fn safe_text(text: &str) -> bool {
    !text.chars().any(|c| c < ' ' || c == '\u{7f}')
}

/// The outcome of a model validator: its `ValueError` becomes `value_error` at the model's
/// location (and the model fails), as pydantic reports a validator's error.
pub(crate) fn after<T>(e: &mut Errors<'_>, checked: Result<T, &str>) -> Option<T> {
    checked.map_err(|message| e.value_error(message)).ok()
}

/// An int whose bounds keep it inside `i64`.
pub(crate) fn small(int: py_value::PyInt) -> i64 {
    int.saturating_i64()
}
