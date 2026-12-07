//! The Rust port of `mqtt_push.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`] ([`api::MqttService`], the [`api::Transport`] trait) and
//! [`transport`] ([`transport::BrokerTransport`], the broker connection over rumqttc). The
//! original's exports are classes and stay in Python (`rust-anything.json`). The one binding is
//! the harness export `script`, which drives [`api::MqttService`] with a fake broker as
//! `record-env/mqtt_push_twin.py` drives `MQTTService`; its driver is `harness/script.rs`,
//! outside `src/`, on top of client-db-rs's script.

#![forbid(unsafe_code)]

pub mod api;
#[doc(hidden)]
#[path = "../harness/script.rs"]
pub mod harness;
mod pinned;
pub mod transport;

/// Harness export: run `steps` on fresh databases (`record-env/mqtt_push_twin.py` documents
/// them), the address view's clock pinned as rust-anything pins the original's.
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&steps, harness::at(pinned::now_secs()))
}
