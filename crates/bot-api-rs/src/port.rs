//! The Rust port of the Telegram bot routes of `bot_api.py` (`create_bot_router`,
//! app/bot_api.py:324-552) and of the bootstrap routes of `subscription_bootstrap.py`
//! (`create_bootstrap_router`, app/subscription_bootstrap.py:196-248; routes plan slice R7).
//!
//! The Rust API is [`api`]: one function per endpoint over bot-store-rs's `BotStore`,
//! subscription-bootstrap-rs's `SubscriptionBootstrap`, telegram-changes-rs's long poll and
//! address-service-rs's `AddressService`, which rust/app's core mode calls after it has routed
//! and validated the request and solved `identity`. The routers, the route classes and the
//! request models stay in Python (`rust-anything.json`); the bridged function is the harness
//! export [`script`], which drives the API through a case of steps as its Python twin
//! `record-env/bot_api_twin.py` drives the original's endpoint functions and dependencies.

#![forbid(unsafe_code)]

pub mod api;

// The harness driver is test scaffolding, like tests/: it lives outside src/ so that src/ holds
// only the port (rust/notes/unit-playbook.md, section 5).
#[path = "../harness/script.rs"]
mod script;

/// Harness export: runs a case of `record-env/bot_api_twin.py` against [`api`].
pub fn script(case: serde_json::Value) -> Result<serde_json::Value, String> {
    script::run(&case)
}
