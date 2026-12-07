//! The Rust port of the address subscription routes of `address_api.py`
//! (`create_address_router`, app/address_api.py:110-294; routes plan slice R4).
//!
//! The Rust API is [`api`]: the router's `source_id` dependency and one function per endpoint
//! over address-service-rs's `AddressService` (its catalogues, street cache, subscriptions and
//! polls), which rust/app's core mode calls after it has routed and validated the request. The
//! router and the request models stay in Python (`rust-anything.json`); the bridged function is
//! the harness export [`script`], which drives the API through a case of steps as its Python
//! twin `record-env/address_api_twin.py` drives the original's endpoint functions.

#![forbid(unsafe_code)]

pub mod api;

// The harness driver is test scaffolding, like tests/: it lives outside src/ so that src/ holds
// only the port (rust/notes/unit-playbook.md, section 5).
#[path = "../harness/script.rs"]
mod script;

/// Harness export: runs a case of `record-env/address_api_twin.py` against [`api`].
pub fn script(case: serde_json::Value) -> Result<serde_json::Value, String> {
    script::run(&case)
}
