//! The Rust port of `adapters.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: the trait [`api::ProviderAdapter`] (the original's
//! `ProviderAdapter` protocol, with what the poller reads by `getattr`), [`api::DtekAdapter`],
//! the trait for mykolaiv-rs's and oe-outage-rs's adapters, and the registry
//! ([`api::Registry`], the process-wide [`api::register_adapter`] and [`api::get_adapter`]).
//! The top-level functions are the wrappers the Python bindings are generated from: the bridged
//! `get_adapter` and the harness export `script` (Python twin `record-env/adapters_twin.py`,
//! Rust driver `harness/`), which drives `register_adapter`, the adapters' `build_fetcher` and
//! `parse` on plain data, since factories, Settings, FetchResult and Snapshot objects cannot
//! cross the bindings.

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/mod.rs"]
mod harness;
mod pinned;

/// Port of `get_adapter` (`adapters.py:44`): the adapter as the recorder shows an instance,
/// `{"$object": class, "attrs": vars(adapter)}`.
pub fn get_adapter(name: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::get_adapter(&name)
}

/// Harness export: `script(steps)` over a registry of the built-in adapters
/// (record-env/adapters_twin.py documents the steps), the parsers' clock pinned while
/// rust-anything records and diffs.
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&steps, harness::now())
}

/// [`script`] with the clock as an argument (tests/cases.rs passes the recording's pinned one).
pub use harness::script as clocked_script;
