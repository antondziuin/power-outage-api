//! The Rust port of `backup.py`.
//!
//! The Rust API is [`api`]. Every export of the original stays in Python (pathlib paths, a
//! `Settings` object, asyncio), so the top-level functions are harness exports: their Python
//! twins are in record-env/backup_twin.py, their Rust twins in harness/twin.rs.

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/twin.rs"]
mod twin;

/// Harness export `auto_copies_in` (record-env/backup_twin.py).
pub fn auto_copies_in(
    names: serde_json::Value,
    prefix: serde_json::Value,
) -> Result<serde_json::Value, String> {
    twin::auto_copies_in(&names, &prefix)
}

/// Harness export `backup_sqlite_in` (record-env/backup_twin.py).
pub fn backup_sqlite_in(case: serde_json::Value) -> Result<serde_json::Value, String> {
    twin::backup_sqlite_in(&case)
}

/// Harness export `backup_due_in` (record-env/backup_twin.py).
pub fn backup_due_in(case: serde_json::Value) -> Result<serde_json::Value, String> {
    twin::backup_due_in(&case)
}
