//! The Rust port of the `McpStore` of `app/mcp_auth.py` (rust/notes/unit-playbook.md, ADR-026;
//! slice L2 of rust/notes/p5-routes-plan.md).
//!
//! The typed Rust API is [`api`]: [`api::McpStore`] over db-rs's `Database`. The only binding is
//! the harness export `script`, which drives [`api::McpStore`] as `record-env/mcp_store_twin.py`
//! drives the original class: it is notifications-rs's script with the McpStore added
//! (harness/script.rs, outside `src/`).
#![forbid(unsafe_code)]

pub mod api;
/// The Rust twin of the script's McpStore.
#[doc(hidden)]
#[path = "../harness/script.rs"]
pub mod harness;

/// Harness export: run `steps` on fresh databases (`record-env/mcp_store_twin.py` and
/// notifications-rs's `record-env/notifications_twin.py` document them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    notifications_rs::port::harness::script(&steps, Some(&harness::Mcp))
}
