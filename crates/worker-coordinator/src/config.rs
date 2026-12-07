use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct WorkerServerConfig {
    pub enabled: bool,
    pub tokens_file: Option<PathBuf>,
    pub single_token: String,
    pub local_fallback: bool,
    pub schedule_timeout_ms: u64,
    pub address_timeout_ms: u64,
    pub scheduled_wait_ms: u64,
    pub heartbeat_stale_secs: u64,
}

impl Default for WorkerServerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            tokens_file: None,
            single_token: String::new(),
            local_fallback: true,
            schedule_timeout_ms: 70_000,
            address_timeout_ms: 60_000,
            scheduled_wait_ms: 12_000,
            heartbeat_stale_secs: 25,
        }
    }
}

impl WorkerServerConfig {
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup<F>(get: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut cfg = Self::default();
        if let Some(v) = get("POWER_WORKERS_ENABLED") {
            cfg.enabled = parse_bool(&v);
        }
        if let Some(v) = get("POWER_WORKER_TOKENS_FILE")
            && !v.trim().is_empty()
        {
            cfg.tokens_file = Some(PathBuf::from(v.trim()));
        }
        if let Some(v) = get("POWER_WORKER_TOKEN") {
            cfg.single_token = v.trim().to_string();
        }
        if let Some(v) = get("POWER_WORKER_LOCAL_FALLBACK") {
            cfg.local_fallback = parse_bool(&v);
        }
        if let Some(v) = get("POWER_WORKER_SCHEDULE_TIMEOUT_MS")
            && let Ok(n) = v.trim().parse::<u64>()
        {
            cfg.schedule_timeout_ms = n.clamp(5_000, 120_000);
        }
        if let Some(v) = get("POWER_WORKER_ADDRESS_TIMEOUT_MS")
            && let Ok(n) = v.trim().parse::<u64>()
        {
            cfg.address_timeout_ms = n.clamp(5_000, 120_000);
        }
        if let Some(v) = get("POWER_WORKER_SCHEDULED_WAIT_MS")
            && let Ok(n) = v.trim().parse::<u64>()
        {
            cfg.scheduled_wait_ms = n.min(30_000);
        }
        if let Some(v) = get("POWER_WORKER_HEARTBEAT_STALE_SECS")
            && let Ok(n) = v.trim().parse::<u64>()
        {
            cfg.heartbeat_stale_secs = n.clamp(10, 120);
        }
        cfg
    }
}

fn parse_bool(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}
