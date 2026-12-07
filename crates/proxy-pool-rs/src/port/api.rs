//! The typed Rust API of the port of `app/proxy_pool.py` (GLOSSARY names). Depend with
//! `proxy-pool-rs = { path = "../proxy-pool-rs", features = ["port-only"] }`.

mod candidates;
mod pool;

pub use candidates::{
    DISCOVERY_SOURCES, Entry, Num, POOL_CHECK_CONCURRENCY, POOL_CONNECT_TIMEOUT,
    POOL_MAX_CANDIDATES_PER_SCAN, POOL_MAX_MANUAL, POOL_MAX_STORED, POOL_READ_TIMEOUT,
    POOL_SCAN_INTERVAL, ScoreArgs, UA_PROXY_POOL_SCHEMA, compute_proxy_score,
    parse_discovery_payload, parse_proxy_candidate, proxy_address, public_entry, round1,
    safe_proxy_error,
};
pub use pool::{
    ActivePool, ConfigTimeouts, Exclude, HealthCheck, HealthChecker, HttpFetcher, ImportCandidate,
    ImportResult, Job, PoolEnv, PoolOptions, PoolStatus, SleepFn, ToThread, UkrainianProxyPool,
    UsageError, alive_count_text, ensure_pool_schema, get_active_proxy_pool, set_active_proxy_pool,
};
