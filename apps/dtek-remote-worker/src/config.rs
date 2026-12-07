use std::path::Path;

use proxy_hub_rs::{ProxyHubConfig, ProxyHubMode};
use proxy_rs::port::api::ProxyConfig;
use py_net::urlsplit::urlsplit;
use serde::{Deserialize, Serialize};

fn default_worker_id() -> String {
    "remote-worker".to_string()
}

fn default_server_ws_url() -> String {
    "wss://power-api.example.invalid/api/workers/v1/ws".to_string()
}

fn default_heartbeat_secs() -> u64 {
    5
}

fn default_max_browser_slots() -> u32 {
    1
}

fn default_min_mem_available_mb() -> u64 {
    180
}

fn default_soft_mem_available_mb() -> u64 {
    260
}

fn default_max_swap_used_mb() -> u64 {
    64
}

fn default_max_swap_growth_30s_mb() -> u64 {
    24
}

fn default_chromium_recycle_rss_mb() -> u64 {
    420
}

fn default_browser_max_old_space_mb() -> u32 {
    160
}

fn default_browser_address_idle_secs() -> f64 {
    15.0
}

fn default_browser_recycle_secs() -> u64 {
    3_600
}

fn default_browser_idle_shutdown_secs() -> u64 {
    300
}

fn default_browser_state_dir() -> String {
    "/var/lib/dtek-remote-worker/browser".to_string()
}

fn default_true() -> bool {
    true
}

fn default_proxyhub_url() -> String {
    "https://proxy.example.invalid".to_string()
}

fn default_proxyhub_countries() -> Vec<String> {
    vec![
        "UA".into(),
        "PL".into(),
        "DE".into(),
        "NL".into(),
        "CZ".into(),
        "RO".into(),
    ]
}

fn default_proxyhub_protocols() -> Vec<String> {
    vec!["socks5".into(), "http".into(), "https".into()]
}

fn default_proxyhub_timeout_ms() -> u64 {
    12_000
}

fn default_proxyhub_retries() -> usize {
    3
}

fn default_proxyhub_sticky_ttl_secs() -> u64 {
    300
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerConfig {
    #[serde(default = "default_worker_id")]
    pub worker_id: String,
    #[serde(default = "default_server_ws_url")]
    pub server_ws_url: String,
    #[serde(default)]
    pub token: String,
    #[serde(default = "default_heartbeat_secs")]
    pub heartbeat_secs: u64,

    // Egress configuration (Home Proxy primary + ProxyHub fallback)
    #[serde(default)]
    pub home_proxy_url: String,
    #[serde(default = "default_true")]
    pub fail_closed: bool,

    // ProxyHub configuration
    #[serde(default = "default_true")]
    pub proxyhub_enabled: bool,
    #[serde(default = "default_proxyhub_url")]
    pub proxyhub_url: String,
    #[serde(default)]
    pub proxyhub_api_key: String,
    #[serde(default = "default_proxyhub_countries")]
    pub proxyhub_countries: Vec<String>,
    #[serde(default = "default_true")]
    pub proxyhub_allow_any_country: bool,
    #[serde(default = "default_proxyhub_protocols")]
    pub proxyhub_protocols: Vec<String>,
    #[serde(default)]
    pub proxyhub_anonymity: String,
    #[serde(default = "default_true")]
    pub proxyhub_require_https: bool,
    #[serde(default = "default_proxyhub_timeout_ms")]
    pub proxyhub_timeout_ms: u64,
    #[serde(default = "default_proxyhub_retries")]
    pub proxyhub_max_retries: usize,
    #[serde(default = "default_proxyhub_sticky_ttl_secs")]
    pub proxyhub_sticky_ttl_secs: u64,

    // Memory-aware admission guard (anti-swap tuning for low-RAM 1 GB VM)
    #[serde(default = "default_max_browser_slots")]
    pub max_browser_slots: u32,
    #[serde(default = "default_min_mem_available_mb")]
    pub min_mem_available_mb: u64,
    #[serde(default = "default_soft_mem_available_mb")]
    pub soft_mem_available_mb: u64,
    #[serde(default = "default_max_swap_used_mb")]
    pub max_swap_used_mb: u64,
    #[serde(default = "default_max_swap_growth_30s_mb")]
    pub max_swap_growth_30s_mb: u64,
    #[serde(default = "default_chromium_recycle_rss_mb")]
    pub chromium_recycle_rss_mb: u64,

    // Low-RAM Chromium tuning
    #[serde(default = "default_browser_max_old_space_mb")]
    pub browser_max_old_space_mb: u32,
    #[serde(default = "default_browser_address_idle_secs")]
    pub browser_address_idle_secs: f64,
    #[serde(default = "default_browser_recycle_secs")]
    pub browser_recycle_secs: u64,
    #[serde(default = "default_browser_idle_shutdown_secs")]
    pub browser_idle_shutdown_secs: u64,
    #[serde(default = "default_browser_state_dir")]
    pub browser_state_dir: String,
    #[serde(default)]
    pub browser_executable: String,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            worker_id: default_worker_id(),
            server_ws_url: default_server_ws_url(),
            token: String::new(),
            heartbeat_secs: default_heartbeat_secs(),
            home_proxy_url: String::new(),
            fail_closed: true,
            proxyhub_enabled: true,
            proxyhub_url: default_proxyhub_url(),
            proxyhub_api_key: String::new(),
            proxyhub_countries: default_proxyhub_countries(),
            proxyhub_allow_any_country: true,
            proxyhub_protocols: default_proxyhub_protocols(),
            proxyhub_anonymity: String::new(),
            proxyhub_require_https: true,
            proxyhub_timeout_ms: default_proxyhub_timeout_ms(),
            proxyhub_max_retries: default_proxyhub_retries(),
            proxyhub_sticky_ttl_secs: default_proxyhub_sticky_ttl_secs(),
            max_browser_slots: default_max_browser_slots(),
            min_mem_available_mb: default_min_mem_available_mb(),
            soft_mem_available_mb: default_soft_mem_available_mb(),
            max_swap_used_mb: default_max_swap_used_mb(),
            max_swap_growth_30s_mb: default_max_swap_growth_30s_mb(),
            chromium_recycle_rss_mb: default_chromium_recycle_rss_mb(),
            browser_max_old_space_mb: default_browser_max_old_space_mb(),
            browser_address_idle_secs: default_browser_address_idle_secs(),
            browser_recycle_secs: default_browser_recycle_secs(),
            browser_idle_shutdown_secs: default_browser_idle_shutdown_secs(),
            browser_state_dir: default_browser_state_dir(),
            browser_executable: String::new(),
        }
    }
}

impl WorkerConfig {
    /// Loads config from an optional JSON file and overlays `DTEK_WORKER_*` environment variables.
    pub fn load(path: Option<&Path>) -> Result<Self, String> {
        let mut cfg = if let Some(p) = path {
            let raw = std::fs::read_to_string(p)
                .map_err(|e| format!("read worker config '{}': {e}", p.display()))?;
            serde_json::from_str::<Self>(&raw)
                .map_err(|e| format!("parse worker config '{}': {e}", p.display()))?
        } else {
            Self::default()
        };
        cfg.apply_env(|k| std::env::var(k).ok());
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn apply_env<F>(&mut self, get: F)
    where
        F: Fn(&str) -> Option<String>,
    {
        if let Some(v) = get("DTEK_WORKER_ID")
            && !v.trim().is_empty()
        {
            self.worker_id = v.trim().to_string();
        }
        if let Some(v) = get("DTEK_WORKER_SERVER_WS_URL")
            && !v.trim().is_empty()
        {
            self.server_ws_url = v.trim().to_string();
        }
        if let Some(v) = get("DTEK_WORKER_TOKEN")
            && !v.trim().is_empty()
        {
            self.token = v.trim().to_string();
        }
        if let Some(v) = get("DTEK_WORKER_HOME_PROXY_URL")
            && !v.trim().is_empty()
        {
            self.home_proxy_url = v.trim().to_string();
        }
        if let Some(v) = get("DTEK_WORKER_FAIL_CLOSED") {
            self.fail_closed = parse_bool(&v);
        }
        if let Some(v) = get("DTEK_WORKER_PROXYHUB_ENABLED") {
            self.proxyhub_enabled = parse_bool(&v);
        }
        if let Some(v) = get("DTEK_WORKER_PROXYHUB_URL")
            && !v.trim().is_empty()
        {
            self.proxyhub_url = v.trim().to_string();
        }
        if let Some(v) = get("DTEK_WORKER_PROXYHUB_KEY")
            && !v.trim().is_empty()
        {
            self.proxyhub_api_key = v.trim().to_string();
        }
        if let Some(v) = get("DTEK_WORKER_PROXYHUB_COUNTRIES")
            && !v.trim().is_empty()
        {
            self.proxyhub_countries = ProxyHubConfig::parse_csv(&v);
        }
        if let Some(v) = get("DTEK_WORKER_MAX_BROWSER_SLOTS")
            && let Ok(n) = v.trim().parse::<u32>()
        {
            self.max_browser_slots = n;
        }
        if let Some(v) = get("DTEK_WORKER_MIN_MEM_MB")
            && let Ok(n) = v.trim().parse::<u64>()
        {
            self.min_mem_available_mb = n;
        }
        if let Some(v) = get("DTEK_WORKER_MAX_SWAP_MB")
            && let Ok(n) = v.trim().parse::<u64>()
        {
            self.max_swap_used_mb = n;
        }
        if let Some(v) = get("DTEK_WORKER_BROWSER_STATE_DIR")
            && !v.trim().is_empty()
        {
            self.browser_state_dir = v.trim().to_string();
        }
        if let Some(v) = get("DTEK_WORKER_BROWSER_EXECUTABLE")
            && !v.trim().is_empty()
        {
            self.browser_executable = v.trim().to_string();
        }
    }

    pub fn validate(&mut self) -> Result<(), String> {
        self.worker_id = self.worker_id.trim().to_string();
        if self.worker_id.is_empty() || self.worker_id.len() > 64 {
            return Err("worker_id must be 1..64 characters".into());
        }
        if !self.server_ws_url.starts_with("wss://") && !self.server_ws_url.starts_with("ws://") {
            return Err("server_ws_url must start with wss:// or ws://".into());
        }
        if self.token.trim().is_empty() {
            return Err("worker token is required (set DTEK_WORKER_TOKEN or config.token)".into());
        }
        self.heartbeat_secs = self.heartbeat_secs.clamp(2, 60);
        self.max_browser_slots = self.max_browser_slots.clamp(1, 4);
        self.min_mem_available_mb = self.min_mem_available_mb.clamp(64, 4096);
        self.soft_mem_available_mb = self
            .soft_mem_available_mb
            .max(self.min_mem_available_mb.saturating_add(32));
        self.max_swap_used_mb = self.max_swap_used_mb.clamp(16, 4096);
        self.max_swap_growth_30s_mb = self.max_swap_growth_30s_mb.clamp(4, 1024);
        self.chromium_recycle_rss_mb = self.chromium_recycle_rss_mb.clamp(128, 2048);
        self.browser_max_old_space_mb = self.browser_max_old_space_mb.clamp(64, 1024);
        if !self.home_proxy_url.trim().is_empty() {
            let _ = self.parsed_home_proxy()?;
        }
        Ok(())
    }

    pub fn parsed_home_proxy(&self) -> Result<Option<ProxyConfig>, String> {
        let raw = self.home_proxy_url.trim();
        if raw.is_empty() {
            return Ok(None);
        }
        let parts = urlsplit(raw).map_err(|e| format!("invalid home_proxy_url: {}", e.message))?;
        let scheme = parts.scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err("home_proxy_url must use http:// or https://".into());
        }
        let host = parts
            .hostname()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| "home_proxy_url missing host".to_string())?;
        let port = parts
            .port()
            .map_err(|e| format!("invalid home_proxy_url port: {}", e.message))?
            .unwrap_or(if scheme == "https" { 443 } else { 80 });
        let username = parts.username().unwrap_or_default();
        let password = parts.password().unwrap_or_default();
        Ok(Some(ProxyConfig {
            enabled: true,
            host,
            port: i64::from(port),
            proxy_type: "http".to_string(),
            username: username.to_string(),
            password: password.to_string(),
            connect_timeout: 15.0,
            read_timeout: 60.0,
            write_timeout: 60.0,
            healthcheck_url: String::new(),
        }))
    }

    pub fn proxy_hub_config(&self) -> ProxyHubConfig {
        let mode = if !self.proxyhub_enabled {
            ProxyHubMode::Off
        } else if self.home_proxy_url.trim().is_empty() {
            ProxyHubMode::Primary
        } else {
            ProxyHubMode::Fallback
        };
        ProxyHubConfig {
            enabled: self.proxyhub_enabled,
            mode,
            base_url: self.proxyhub_url.clone(),
            api_key: self.proxyhub_api_key.clone(),
            countries: self.proxyhub_countries.clone(),
            allow_any_country: self.proxyhub_allow_any_country,
            protocols: self.proxyhub_protocols.clone(),
            anonymity: self.proxyhub_anonymity.clone(),
            require_https: self.proxyhub_require_https,
            timeout_ms: self.proxyhub_timeout_ms,
            max_retries: self.proxyhub_max_retries,
            sticky_ttl_secs: self.proxyhub_sticky_ttl_secs,
        }
        .normalized()
    }
}

fn parse_bool(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}
