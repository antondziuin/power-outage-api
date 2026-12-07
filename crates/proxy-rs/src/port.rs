//! The Rust port of the library side of `app/proxy.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::ProxyConfig`], [`api::ProxyError`], the SOCKS4/SOCKS5h
//! packets and network backends, the transports over the [`api::Transport`] trait
//! ([`api::Socks5hTransport`], [`api::Socks4Transport`], [`api::HttpProxyTransport`],
//! [`api::AutoProxyTransport`]), [`api::create_proxy_client`] ([`api::ProxyClient`], httpx's
//! client semantics), [`api::check_proxy_health`], [`api::load_proxy_settings`] and
//! [`api::save_proxy_settings`]. `normalize_proxy_type` and the two packet builders are bridged
//! as is; the classes and network calls stay in Python and are driven by the harness exports
//! below (their Python twin is `record-env/proxy_twin.py`, their Rust driver `harness/`). The
//! transports' bytes on the wire are proved by tests/api.rs against fake proxy servers
//! (tests/fixtures, written by make_fixtures.py from the original).

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/mod.rs"]
mod harness;

/// Port of `normalize_proxy_type` (`proxy.py:173`).
pub fn normalize_proxy_type(value: serde_json::Value) -> Result<String, String> {
    let text = match harness::or_text(&value, "strip") {
        Ok(text) => text,
        // `bytes` strip and lower too, then are in no set of `str`.
        Err(e) if e.starts_with("TypeError") => "?".into(),
        Err(e) => return Err(e),
    };
    api::normalize_proxy_type(&text).map_err(|e| e.to_text())
}

/// Port of `build_socks4_connect_request` (`proxy.py:390`). An omitted `username` is `""`.
pub fn build_socks4_connect_request(
    host: serde_json::Value,
    port: serde_json::Value,
    resolved_ipv4: Option<serde_json::Value>,
    username: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    harness::socks4_packet(&host, &port, resolved_ipv4.as_ref(), username.as_ref())
}

/// Port of `build_socks5h_connect_request` (`proxy.py:685`).
pub fn build_socks5h_connect_request(
    host: serde_json::Value,
    port: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::socks5h_packet(&host, &port)
}

/// Harness export: `ProxyConfig(**fields)` and what its methods give (`texts` go through
/// `redact_text`).
pub fn proxy_config(
    fields: serde_json::Value,
    texts: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::proxy_config(&fields, &texts)
}

/// Harness export: `ProxyConfig.from_settings(SimpleNamespace(**attrs))`, observed.
pub fn config_from_settings(attrs: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::config_from_settings(&attrs)
}

/// Harness export: `load_proxy_settings` / `save_proxy_settings` steps on a fresh database.
pub fn settings_script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::settings_script(&steps)
}

/// Harness export: `_with_default_timeouts(extensions, connect, read, write)`.
pub fn default_timeouts(
    extensions: serde_json::Value,
    connect_timeout: serde_json::Value,
    read_timeout: serde_json::Value,
    write_timeout: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::default_timeouts(
        &extensions,
        [&connect_timeout, &read_timeout, &write_timeout],
    )
}

/// Harness export: `_healthcheck_request_url(url)`.
pub fn healthcheck_request_url(url: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::healthcheck_request_url(&url)
}

/// Harness export: `_extract_ip(httpx.Response(status, headers=headers, content=body))`.
pub fn extract_ip(
    status: serde_json::Value,
    headers: serde_json::Value,
    body: serde_json::Value,
) -> Result<String, String> {
    harness::extract_ip(&status, &headers, &body)
}

/// Harness export: `_is_domain_host(host)`.
pub fn is_domain_host(host: serde_json::Value) -> Result<bool, String> {
    let text = harness::or_text(&host, "strip")?;
    Ok(api::is_domain_host(&text))
}

/// Harness export: an `AutoProxyTransport` whose three protocol transports are scripted.
pub fn auto_script(spec: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::auto_script(&spec)
}

/// Harness export: `create_proxy_client(...)` over a scripted transport, then requests.
pub fn client_script(spec: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::client_script(&spec)
}

/// Harness export: `check_proxy_health(...)` over a scripted transport.
pub fn health_script(spec: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::health_script(&spec)
}
