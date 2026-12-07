//! The Rust port of the Telegram client routes of `client_api.py` (`create_client_router`,
//! `create_client_admin_router`, `authenticate_client`, `subscription_view`, app/client_api.py:
//! 72-336) and of the client MQTT routes of `mqtt_api.py` (`create_mqtt_router`; routes plan
//! slice R5).
//!
//! The Rust API is [`api`]: the shared authentication with its limiters, the routers'
//! dependencies and one function per endpoint over client-db-rs's `ClientStore`,
//! address-service-rs's `AddressService` and mqtt-push-rs's `MqttService`, which rust/app's core
//! mode calls after it has routed and validated the request. The routers, the route class, the
//! limiter class and the request models stay in Python (`rust-anything.json`); the bridged
//! function is the harness export [`script`], which drives the API through a case of steps as
//! its Python twin `record-env/client_api_twin.py` drives the original's endpoint functions and
//! dependencies.

#![forbid(unsafe_code)]

pub mod api;

// The harness driver is test scaffolding, like tests/: it lives outside src/ so that src/ holds
// only the port (rust/notes/unit-playbook.md, section 5).
#[path = "../harness/script.rs"]
mod script;

/// Harness export: runs a case of `record-env/client_api_twin.py` against [`api`].
pub fn script(case: serde_json::Value) -> Result<serde_json::Value, String> {
    script::run(&case)
}
