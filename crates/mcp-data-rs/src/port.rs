//! Rust port of `app/mcp_data.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]. The only export of the original, the class `McpReader`, opens
//! SQLite files by path and cannot cross the bindings, so the bindings are harness exports
//! (record-env/mcp_data_twin.py has their Python twins): `script` drives `McpReader` over
//! databases built from SQL text (its driver is harness/script.rs, outside `src/`), and
//! `quote`, `secret`, `integer` and `authorize` expose the module's pure helpers.
#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;

/// Harness export: build `databases` in a fresh folder, run `steps` against `McpReader`.
pub fn script(
    databases: serde_json::Value,
    steps: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::script(&databases, &steps)
}

/// Harness export of `_quote`.
pub fn quote(identifier: serde_json::Value) -> Result<String, String> {
    harness::quote(identifier)
}

/// Harness export of `_secret`.
pub fn secret(column: serde_json::Value) -> Result<bool, String> {
    harness::secret(column)
}

/// Harness export of `_integer`.
pub fn integer(
    value: serde_json::Value,
    name: serde_json::Value,
    minimum: serde_json::Value,
    maximum: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::integer(value, name, minimum, maximum)
}

/// Harness export of the callback `McpReader._authorizer(schema, views)` returns, with the
/// schema given as table name to column names.
pub fn authorize(
    columns: serde_json::Value,
    views: serde_json::Value,
    action: serde_json::Value,
    first: serde_json::Value,
    second: serde_json::Value,
    db_name: serde_json::Value,
    trigger: serde_json::Value,
) -> Result<i64, String> {
    harness::authorize([columns, views, action, first, second, db_name, trigger])
}
