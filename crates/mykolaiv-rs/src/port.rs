//! The Rust port of `app/mykolaiv.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::MykolaivAdapter`] (`parse` to a scraper `Snapshot`,
//! `build_fetcher`), [`api::MykolaivFetcher`] (the five endpoints over proxy-rs clients, with the
//! configured proxy and the UA pool as fallbacks) and the module's helpers ([`api::id`],
//! [`api::datetime`], [`api::minute`], [`api::rows`]). Both exports of the original are classes,
//! so they stay in Python; the harness exports below drive them on plain data (their Python twin
//! is `record-env/mykolaiv_twin.py`, their Rust driver `harness/`). tests/api.rs proves the
//! fetcher against fake servers on 127.0.0.1 (tests/fixtures, written by make_fixtures.py from
//! the original).

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/mod.rs"]
mod harness;
mod pinned;

/// The clock: rust-anything's pinned clock while it records and diffs, else the system clock.
fn now() -> jiff::Timestamp {
    jiff::Timestamp::from_millisecond(pinned::now_ms() as i64)
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
}

/// Harness export: the module's constants, the adapter's attributes and its fetcher's.
pub fn constants() -> Result<serde_json::Value, String> {
    Ok(harness::constants())
}

/// Harness export: `MykolaivAdapter().parse(FetchResult(html))`, the Snapshot's fields with
/// `fetched_at` as `isoformat()`.
pub fn parse(html: String) -> Result<serde_json::Value, String> {
    clocked::parse(&html, now())
}

/// Harness export: `_id(value)`.
pub fn id_text(value: serde_json::Value) -> Result<String, String> {
    harness::id_text(&value)
}

/// Harness export: `_datetime(value)` as `[isoformat(), "zone" | "utc" | "fixed"]` (which
/// `tzinfo` object it carries).
pub fn datetime_text(value: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::datetime_text(&value)
}

/// Harness export: `_minute(value)`.
pub fn minute_of(value: serde_json::Value) -> Result<i64, String> {
    harness::minute_of(&value)
}

/// The wrappers that read the clock, with the clock as an argument (tests/cases.rs passes the
/// recording's pinned one).
pub mod clocked {
    /// [`super::parse`] at `now`.
    pub fn parse(html: &str, now: jiff::Timestamp) -> Result<serde_json::Value, String> {
        super::harness::parse(html, now)
    }
}
