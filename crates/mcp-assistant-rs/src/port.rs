//! The Rust port of `mcp_assistant.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: `verify_context`, `McpAssistantReader` over an `McpReader`
//! (its `call` answers every tool), the tool definitions and the statistics failure log, with
//! the clock as a parameter. `verify_context` is bridged; `McpAssistantReader` takes an
//! `McpReader` and Source objects, so it is proved through the harness export `script` (Python
//! twin `record-env/mcp_assistant_twin.py`, Rust driver `harness/script.rs`), and the tool
//! definitions through the harness export `tools`.

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;
mod pinned;

/// The wrappers with the clock as a parameter, for tests/cases.rs (the wrappers read the pinned
/// clock of `diff`).
pub mod clocked {
    pub use super::harness::{at, script, verify_context};
}

/// Port of `verify_context` (`mcp_assistant.py:98`).
///
/// `now` defaults to `None` in the source (`time.time()`).
pub fn verify_context(
    token: serde_json::Value,
    encoded: serde_json::Value,
    signature: serde_json::Value,
    now: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let clock = pinned::now_secs();
    harness::verify_context(&token, &encoded, &signature, now.as_ref(), clock)
}

/// Harness export: build the power `database`, run `steps` against one `McpReader`.
pub fn script(
    database: serde_json::Value,
    steps: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::script(&database, &steps, harness::at(pinned::now_secs()))
}

/// Harness export: `[ASSISTANT_TOOLS, ADMIN_OVERVIEW_TOOL, ADMIN_BUILDING_STATS_TOOL]`.
pub fn tools() -> Result<serde_json::Value, String> {
    harness::tools()
}
