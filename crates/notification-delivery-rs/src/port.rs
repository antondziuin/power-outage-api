//! The Rust port of `notification_delivery.py` (rust/notes/unit-playbook.md, ADR-026, ADR-014).
//!
//! The typed Rust API is [`api`]: [`api::NotificationDelivery`] (the Telegram and MQTT delivery
//! worker over notifications-rs's store), [`api::TelegramSender`] over the [`api::TelegramHttp`]
//! trait, [`api::TelegramDeliveryError`], `message`, `positive_seconds` and `bot_url`. The
//! original's exports are classes and stay in Python (`rust-anything.json`). The bindings are
//! harness exports: `script` drives the worker and the sender with fakes as
//! `record-env/notification_delivery_twin.py` drives the original (driver: `harness/script.rs`),
//! and `message`, `positive_seconds` and `bot_url` give the module's helpers any argument
//! (`harness/exports.rs`).

#![forbid(unsafe_code)]

pub mod api;
#[doc(hidden)]
#[path = "../harness/exports.rs"]
pub mod exports;
#[doc(hidden)]
#[path = "../harness/script.rs"]
pub mod harness;

/// Harness export: run `steps` on fresh databases (`record-env/notification_delivery_twin.py`
/// documents them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&steps)
}

/// Harness export: `_message(notice)`.
pub fn message(notice: serde_json::Value) -> Result<serde_json::Value, String> {
    exports::message(&notice)
}

/// Harness export: `_positive_seconds(value)`.
pub fn positive_seconds(value: serde_json::Value) -> Result<serde_json::Value, String> {
    exports::positive_seconds(&value)
}

/// Harness export: the URL `_TelegramTransport(token)` sends to, or its `ValueError`.
pub fn bot_url(token: serde_json::Value) -> Result<String, String> {
    exports::bot_url(&token)
}
