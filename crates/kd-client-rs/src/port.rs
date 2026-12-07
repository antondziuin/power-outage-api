//! The Rust port of `app/kd_client.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::KdClient`] over the [`api::KdHttp`] trait,
//! [`api::device_map`], [`api::build_tls_context`]. `device_map` is bridged as is. The class
//! `KdClient` (an async session over an httpx client) and `build_tls_context` (an
//! `ssl.SSLContext`) stay in Python: the harness export `script` drives [`api::KdClient`] as
//! `record-env/kd_client_twin.py` drives the original class (its driver is harness/script.rs,
//! outside `src/`), and tests/api.rs proves `build_tls_context` against
//! tests/fixtures/cpython.json.

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;

/// Port of `device_map` (`kd_client.py:56`): `DEVICE_PROFILE`, `uuid` and a truthy `fcm_token`,
/// whatever their types (the original stores them as given).
pub fn device_map(
    fcm_token: serde_json::Value,
    uuid: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let mut out = serde_json::Map::new();
    for (key, value) in api::DEVICE_PROFILE {
        out.insert(key.into(), value.into());
    }
    out.insert("uuid".into(), uuid);
    if py_value::bridge::truthy(&fcm_token) {
        out.insert("fcm_token".into(), fcm_token);
    }
    Ok(serde_json::Value::Object(out))
}

/// Harness export: run `steps` on a scripted client (`record-env/kd_client_twin.py` documents
/// them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&steps)
}
