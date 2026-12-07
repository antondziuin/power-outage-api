//! The Rust port of the Kyiv Digital routes of `kd_api.py` (`create_kd_router`,
//! app/kd_api.py:99-233; routes plan slice R9).
//!
//! The Rust API is [`api`]: one function per endpoint over a [`api::Kd`] service (the state's
//! `KdService` of kd-service-rs in rust/app's core mode), `_api_errors` and the push stream on
//! core-runtime's SSE helper. The router, the route class and the request models stay in Python
//! (`rust-anything.json`); the bridged function is the harness export [`script`], which drives
//! the API through a case of steps as its Python twin `record-env/kd_api_twin.py` drives the
//! original's endpoint functions.

#![forbid(unsafe_code)]

pub mod api;

// The harness driver is test scaffolding, like tests/: it lives outside src/ so that src/ holds
// only the port (rust/notes/unit-playbook.md, section 5).
#[path = "../harness/script.rs"]
mod script;

/// Harness export: runs a case of `record-env/kd_api_twin.py` against [`api`].
pub fn script(case: serde_json::Value) -> Result<serde_json::Value, String> {
    script::run(&case)
}
