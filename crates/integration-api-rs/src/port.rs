//! The Rust port of the service integration routes of `integration_api.py`
//! (`create_integration_router`, app/integration_api.py:159-477, without the bot and bootstrap
//! routers it includes), of `grouped_integration_api.py` (`create_grouped_integration_router`)
//! and of the admin integration routes of `service_auth.py` (`create_integration_admin_router`;
//! routes plan slice R6).
//!
//! The Rust API is [`api`]: the routers' source checks and one function per endpoint over
//! service-auth-rs's `ServiceAuth`, address-service-rs's `AddressService` and integration-db-rs's
//! `IntegrationStore`, which rust/app's core mode calls after it has routed and validated the
//! request and solved `identity`. The routers, the route class, the middleware and the request
//! models stay in Python (`rust-anything.json`); the bridged function is the harness export
//! [`script`], which drives the API through a case of steps as its Python twin
//! `record-env/integration_api_twin.py` drives the original's endpoint functions and
//! dependencies.

#![forbid(unsafe_code)]

pub mod api;

// The harness driver is test scaffolding, like tests/: it lives outside src/ so that src/ holds
// only the port (rust/notes/unit-playbook.md, section 5).
#[path = "../harness/script.rs"]
mod script;

/// Harness export: runs a case of `record-env/integration_api_twin.py` against [`api`].
pub fn script(case: serde_json::Value) -> Result<serde_json::Value, String> {
    script::run(&case)
}
