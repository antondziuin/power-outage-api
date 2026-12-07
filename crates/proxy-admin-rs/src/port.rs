//! The Rust port of the proxy admin routes of `proxy.py` (`create_proxy_router`,
//! app/proxy.py:1554-1741; routes plan slice R2).
//!
//! The Rust API is [`api`]: one function per endpoint over service-rs's `SourceService`, its
//! proxy pool and a provider request log, which rust/app's core mode calls after it has routed
//! and validated the request. The router and its route class stay in Python
//! (`rust-anything.json`); the bridged function is the harness export [`script`], which drives
//! the API through a case of steps as its Python twin `record-env/proxy_admin_twin.py` drives
//! the original's endpoint functions.

#![forbid(unsafe_code)]

pub mod api;

// The harness driver is test scaffolding, like tests/: it lives outside src/ so that src/ holds
// only the port (rust/notes/unit-playbook.md, section 5).
#[path = "../harness/script.rs"]
mod script;

/// Harness export: runs a case of `record-env/proxy_admin_twin.py` against [`api`].
pub fn script(case: serde_json::Value) -> Result<serde_json::Value, String> {
    script::run(&case)
}
