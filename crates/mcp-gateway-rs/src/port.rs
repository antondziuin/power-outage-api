//! The Rust port of the read-only MCP endpoint of `mcp_server.py` (`McpGateway._handle`,
//! app/mcp_server.py:95-272) and of the MCP admin routes of `mcp_auth.py`
//! (`create_mcp_admin_router`, app/mcp_auth.py:246-296; routes plan slice R8).
//!
//! The Rust API is [`api`]: the gateway's admission, transport and JSON-RPC steps over
//! mcp-store-rs's `McpStore` and the MCP readers (mcp-data-rs, mcp-assistant-rs), and in
//! [`api::admin`] one function per admin endpoint, which rust/app's core mode calls after it has
//! routed the request (and read and validated the admin bodies). The middleware, the router and
//! the request models stay in Python (`rust-anything.json`); the bridged function is the harness
//! export [`script`], which drives the API through a case of steps as its Python twin
//! `record-env/mcp_gateway_twin.py` drives the original's `McpGateway` and admin endpoints.

#![forbid(unsafe_code)]

pub mod api;

// The harness driver is test scaffolding, like tests/: it lives outside src/ so that src/ holds
// only the port (rust/notes/unit-playbook.md, section 5).
#[path = "../harness/script.rs"]
mod script;

/// Harness export: runs a case of `record-env/mcp_gateway_twin.py` against [`api`].
pub fn script(case: serde_json::Value) -> Result<serde_json::Value, String> {
    script::run(&case)
}
