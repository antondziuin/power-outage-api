//! The Rust port of `app/fetchers.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: the module's constants, [`api::FetchResult`], the
//! [`api::Fetcher`] trait, [`api::HttpFetcher`] (over proxy-rs, http-client-rs and
//! proxy-pool-rs), [`api::BrowserPool`] and [`api::BrowserFetcher`] (over the own CDP client of
//! ADR-010, support crate cdp), [`api::FallbackFetcher`], [`api::build_fetcher`] with the browser
//! side behind [`api::BrowserSide`] ([`api::Browsers`]), [`api::deadline`] / [`api::bounded`],
//! and the user-agent and rebrowser-patches helpers. Three functions of the original are bridged
//! as they are; the rest take Settings objects, awaitables, exceptions or classes, so they stay
//! in Python and the harness exports below drive them on plain data (their Python twin is
//! `record-env/fetchers_twin.py`, their Rust driver `harness/`). tests/api.rs proves the HTTP
//! fetcher and tests/browser.rs the browser side against fake servers on 127.0.0.1 (fixtures
//! written by make_fixtures.py and make_browser_fixtures.py from the original).

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/mod.rs"]
mod harness;

/// Port of `sanitize_user_agent` (`fetchers.py:47`).
pub fn sanitize_user_agent(agent: serde_json::Value) -> Result<String, String> {
    harness::sanitize_user_agent(&agent)
}

/// Port of `default_user_agent` (`fetchers.py:54`): no value the bindings carry has a `version`
/// attribute, so this is always [`api::USER_AGENT`] (see `default_user_agent_for`).
pub fn default_user_agent(browser: Option<serde_json::Value>) -> Result<String, String> {
    let _ = browser;
    Ok(api::default_user_agent(None))
}

/// Port of `browser_connection_failed` (`fetchers.py:85`) on any value: its type name and
/// `str()`. The parameter is `exc` (the original's `error` clashes with the generated
/// bindings' `error` helper); the recorded calls pass it by position.
pub fn browser_connection_failed(exc: Option<serde_json::Value>) -> Result<bool, String> {
    Ok(harness::connection_failed_of(exc.as_ref()))
}

/// Harness export: the module's constants, the error classes' MRO, the fetchers' names and
/// `FetchResult`'s fields.
pub fn constants() -> Result<serde_json::Value, String> {
    Ok(harness::constants())
}

/// Harness export: `default_user_agent(SimpleNamespace(version=version))`.
pub fn default_user_agent_for(version: serde_json::Value) -> Result<String, String> {
    Ok(api::default_user_agent(version.as_str()))
}

/// Harness export: `browser_connection_failed(<exception of class name with message>)`.
pub fn connection_failed(
    name: serde_json::Value,
    message: serde_json::Value,
) -> Result<bool, String> {
    harness::connection_failed(&name, &message)
}

/// Harness export: `operation_timeout(SimpleNamespace(browser_timeout=value))`.
pub fn operation_timeout_of(value: serde_json::Value) -> Result<f64, String> {
    harness::operation_timeout_of(&value)
}

/// Harness export: the two rebrowser-patches variables after `configure_rebrowser_env()`.
pub fn rebrowser_env(env: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::rebrowser_env(&env)
}

/// Harness export: `deadline(<operation>, timeout, FetchError("expired"))`, observed.
pub fn deadline_run(
    kind: serde_json::Value,
    timeout: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::deadline_run(&kind, &timeout, None)
}

/// Harness export: `bounded(<operation>, timeout, what)`, observed.
pub fn bounded_run(
    kind: serde_json::Value,
    timeout: serde_json::Value,
    what: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::deadline_run(&kind, &timeout, Some(&what))
}

/// Harness export: the `BrowserTimeout` that `bounded(..., timeout, what)` hands to `deadline`.
pub fn bounded_error(
    timeout: serde_json::Value,
    what: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::bounded_error(&timeout, &what)
}

/// Harness export: `FallbackFetcher(<stub>, <stub>)`: fetch, then aclose, observed.
pub fn fallback_run(
    primary: serde_json::Value,
    secondary: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::fallback_run(&primary, &secondary)
}

/// Harness export: `build_fetcher(SimpleNamespace(**attrs))`, described.
pub fn build_fetcher_kind(attrs: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::build_fetcher_kind(&attrs)
}
