//! The Rust port of `app/yasno_client.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::YasnoClient`] over the [`api::YasnoHttp`] trait (the
//! production layer is [`api::HttpxClient`], built by `YasnoClient::from_settings`), with
//! [`api::MetaStore`] and [`api::Secrets`]. The original exports only classes (the client and
//! its errors), so they stay in Python; the harness exports below drive the original (their
//! Python twin is `record-env/yasno_client_twin.py`, their Rust driver `harness/`).

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/mod.rs"]
mod harness;

/// Harness export: run `steps` on a scripted client (`record-env/yasno_client_twin.py`
/// documents them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&steps)
}

/// Harness export: `_code_challenge(verifier)`.
pub fn code_challenge(verifier: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::text_arg("verifier", &verifier).map(|v| api::code_challenge(v).into())
}

/// Harness export: `{"ok": _token_endpoint(authority)}` or `{"error": "Class: message"}`.
pub fn token_endpoint(authority: serde_json::Value) -> Result<serde_json::Value, String> {
    let authority = harness::text_arg("authority", &authority)?;
    Ok(match api::token_endpoint::<String>(authority) {
        Ok(url) => serde_json::json!({ "ok": url }),
        Err(e) => serde_json::json!({ "error": e.to_text() }),
    })
}

/// Harness export: `_auth_scope(scope)`.
pub fn auth_scope(scope: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::text_arg("scope", &scope).map(|s| api::auth_scope(s).into())
}
