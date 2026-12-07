//! The Rust port of `app/address_client.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::DtekAddressClient`] over the [`api::AddressFetcher`]
//! trait (fetchers-rs's `BrowserFetcher` implements it, with cdp pages), the page scripts and
//! the module's helpers. The original's only export is the class, which stays in Python; the
//! harness exports below drive the helpers and a scripted client (their Python twin is
//! `record-env/address_client_twin.py`, their Rust driver `harness/`).

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/mod.rs"]
mod harness;

/// Harness export: the page scripts.
pub fn constants() -> Result<serde_json::Value, String> {
    Ok(harness::constants())
}

/// Harness export: `_catalog(streets)`.
pub fn catalog_of(streets: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::catalog_of(&streets)
}

/// Harness export: `_catalog_kind(context)`.
pub fn catalog_kind(context: serde_json::Value) -> Result<String, String> {
    harness::catalog_kind(&context)
}

/// Harness export: `_protection_body(value)`.
pub fn protection_body(value: serde_json::Value) -> Result<bool, String> {
    harness::protection_body(&value)
}

/// Harness export: a `DtekAddressClient` over a scripted fetcher, driven by `spec`.
pub fn script(spec: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&spec)
}
