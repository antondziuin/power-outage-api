//! The Rust port of `bot_api.py:94-321` (rust/notes/unit-playbook.md, ADR-026): `BotStore`,
//! `read_catalog`, `_decode_catalog`, `telegram_compat` and `bot_errors`.
//!
//! The typed Rust API is [`api`]. Everything the original exports takes a `sqlite3`
//! connection, a source object, a request or a pydantic model, or is a class or a context
//! manager, so it stays in Python (`js_only` in rust-anything.json). The top-level functions are
//! the harness exports of the seam `original/bot_store_seam.py`: `script` drives `BotStore` over
//! a real address service, `compat_case` runs `telegram_compat` on rows the tests of
//! tests/test_bot_api.py stored, and `decode_catalog` is `_decode_catalog` with its frozensets as
//! sorted lists. Their Rust bodies are in `harness/`.

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/mod.rs"]
mod harness;
mod pinned;

pub use harness::clocked;

fn now() -> jiff::Timestamp {
    clocked::at(pinned::now_secs())
}

/// Harness export: `script(case)`, the steps of `BotStore` on a fresh database
/// (original/bot_store_seam.py documents the case).
pub fn script(case: serde_json::Value) -> Result<serde_json::Value, String> {
    clocked::script(&case, now())
}

/// Harness export: `compat_case(case)`, `telegram_compat` on the rows of one call.
pub fn compat_case(case: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::compat::run(&case)
}

/// Harness export: `decode_catalog(data, kyiv)`, `_decode_catalog` with sorted lists.
pub fn decode_catalog(
    data: serde_json::Value,
    kyiv: serde_json::Value,
) -> Result<Option<serde_json::Value>, String> {
    harness::decode_catalog(&data, &kyiv)
}
