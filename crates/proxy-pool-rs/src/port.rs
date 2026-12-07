//! The Rust port of `app/proxy_pool.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: the candidate parsers, [`api::compute_proxy_score`] and
//! [`api::UkrainianProxyPool`] (discovery, health checks, ranking, the `ua_proxy_pool` table, the
//! background loop) over proxy-rs's health check and HTTP client. The module functions are
//! bridged as they are; the pool stays in Python and is driven by the harness export
//! `pool_script` (its Python twin is `record-env/proxy_pool_twin.py`, its Rust driver
//! `harness/script.rs`). The default discovery fetch is proved by tests/api.rs against fake
//! servers on 127.0.0.1 (tests/fixtures, written by make_fixtures.py from the original).

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/mod.rs"]
mod harness;

/// Port of `compute_proxy_score` (`proxy_pool.py:128`).
pub fn compute_proxy_score(
    alive: bool,
    latency_ms: Option<f64>,
    ok_count: i64,
    fail_count: i64,
    dtek_ok_count: i64,
    dtek_fail_count: i64,
    consecutive_failures: i64,
    protocol: String,
    country: String,
) -> Result<f64, String> {
    let n = |i: i64| api::Num::Int(i128::from(i));
    Ok(api::compute_proxy_score(&api::ScoreArgs {
        alive,
        latency_ms,
        ok_count: n(ok_count),
        fail_count: n(fail_count),
        dtek_ok_count: n(dtek_ok_count),
        dtek_fail_count: n(dtek_fail_count),
        consecutive_failures: n(consecutive_failures),
        protocol,
        country: Some(country),
    }))
}

/// Port of `parse_proxy_candidate` (`proxy_pool.py:181`).
pub fn parse_proxy_candidate(
    raw_host: String,
    raw_port: serde_json::Value,
    raw_protocol: String,
    source: String,
    country: String,
    allow_private: bool,
) -> Result<Option<serde_json::Value>, String> {
    harness::parse_proxy_candidate(
        &raw_host,
        &raw_port,
        &raw_protocol,
        &source,
        &country,
        allow_private,
    )
}

/// Port of `parse_discovery_payload` (`proxy_pool.py:229`).
pub fn parse_discovery_payload(
    source_name: String,
    fmt: String,
    text: String,
) -> Result<Vec<serde_json::Value>, String> {
    harness::parse_discovery_payload(&source_name, &fmt, &text)
}

/// Port of `alive_count_text` (`proxy_pool.py:954`).
pub fn alive_count_text(count: i64) -> Result<String, String> {
    Ok(api::alive_count_text(count))
}

/// Harness export: a `UkrainianProxyPool` script (record-env/proxy_pool_twin.py).
pub fn pool_script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::pool_script(&steps)
}
