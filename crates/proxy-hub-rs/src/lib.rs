#![forbid(unsafe_code)]

pub mod bridge;
pub mod client;
pub mod config;
pub mod mobile;
pub mod store;
pub mod transport;

pub use bridge::{LoopbackProxyBridge, UpstreamRoute};
pub use client::{
    AcquireParams, CheckResult, ProxyHubClient, ProxyHubError, ProxyHubMetrics, ProxyHubStats,
    ProxyLease, SampleProxyInfo, UsageReport, redact_secret,
};
pub use config::{
    DEFAULT_ANONYMITY, DEFAULT_COUNTRIES, DEFAULT_MAX_RETRIES, DEFAULT_PROTOCOLS,
    DEFAULT_PROXYHUB_URL, DEFAULT_STICKY_TTL_SECS, DEFAULT_TIMEOUT_MS, ProxyHubConfig,
    ProxyHubMode, normalize_protocol,
};
pub use store::{PROXYHUB_SCHEMA, load_proxyhub_settings, save_proxyhub_settings};
pub use transport::ProxyHubFallbackTransport;
