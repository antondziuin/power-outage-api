//! The Rust port of `app/http_client.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::required_provider_proxy`],
//! [`api::provider_http_options`] ([`api::ProviderHttpOptions`], whose `transport` is the one
//! httpx would send through) and [`api::prepare_ssl_context`] ([`api::SslContext`]). The three
//! functions of the original take a Settings object and return httpx and ssl objects, so they
//! stay in Python; the harness exports below drive them on plain data (their Python twin is
//! `record-env/http_client_twin.py`, their Rust driver `harness/`). tests/api.rs proves the
//! clients they configure against fake servers on 127.0.0.1 (tests/fixtures, written by
//! make_fixtures.py from the original).

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/mod.rs"]
mod harness;

/// Harness export: `required_provider_proxy(SimpleNamespace(**attrs))`, the ProxyConfig's
/// fields or `None`.
pub fn required_proxy(attrs: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::required_proxy(&attrs)
}

/// Harness export: `provider_http_options(SimpleNamespace(**attrs), transport=...,
/// trust_env=...)`, an `httpx.Proxy` shown as `{"url", "auth", "headers"}`.
pub fn http_options(
    attrs: serde_json::Value,
    transport: Option<serde_json::Value>,
    trust_env: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    harness::http_options(&attrs, transport.as_ref(), trust_env.as_ref())
}

/// Harness export: `prepare_ssl_context(verify=..., cert=..., trust_env=...)` on the fixture
/// files, observed.
pub fn ssl_context(spec: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::ssl_context(&spec)
}
