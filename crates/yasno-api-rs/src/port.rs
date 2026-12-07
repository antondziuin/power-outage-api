//! The Rust port of the YASNO routes of `yasno_api.py` (`create_yasno_router`,
//! app/yasno_api.py:71-266; routes plan slice R9).
//!
//! The Rust API is [`api`]: one function per endpoint over a [`api::Yasno`] service (the state's
//! `YasnoService` of yasno-service-rs in rust/app's core mode), `_api_errors`, the browser callback's redirect and the push stream on
//! core-runtime's SSE helper. The router, the route class and the request models stay in Python
//! (`rust-anything.json`); the bridged function is the harness export [`script`], which drives
//! the API through a case of steps as its Python twin `record-env/yasno_api_twin.py` drives the
//! original's endpoint functions.

#![forbid(unsafe_code)]

pub mod api;

// The harness driver is test scaffolding, like tests/: it lives outside src/ so that src/ holds
// only the port (rust/notes/unit-playbook.md, section 5).
#[path = "../harness/script.rs"]
mod script;

/// Harness export: runs a case of `record-env/yasno_api_twin.py` against [`api`].
pub fn script(case: serde_json::Value) -> Result<serde_json::Value, String> {
    script::run(&case)
}
