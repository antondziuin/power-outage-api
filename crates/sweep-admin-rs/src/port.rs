//! The Rust port of the street sweep admin routes of `admin_sweep_api.py`
//! (`create_admin_street_sweep_router`, app/admin_sweep_api.py:241-338; routes plan slice R3).
//!
//! The Rust API is [`api`]: one function per endpoint over address-service-rs's
//! `ServiceSweeps` (the street sweep and the Kyiv group sweep), which rust/app's core mode calls
//! after it has routed and validated the request, and the routes' response models
//! ([`api::models`]). The router, its route class and the models stay in Python
//! (`rust-anything.json`); the bridged function is the harness export [`script`], which drives
//! the API through a case of steps as its Python twin `record-env/sweep_admin_twin.py` drives the
//! original's endpoint functions.

#![forbid(unsafe_code)]

pub mod api;

// The harness driver is test scaffolding, like tests/: it lives outside src/ so that src/ holds
// only the port (rust/notes/unit-playbook.md, section 5).
#[path = "../harness/script.rs"]
mod script;

/// Harness export: runs a case of `record-env/sweep_admin_twin.py` against [`api`].
pub fn script(case: serde_json::Value) -> Result<serde_json::Value, String> {
    script::run(&case)
}
