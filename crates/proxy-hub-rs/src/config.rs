use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const DEFAULT_PROXYHUB_URL: &str = "https://proxy.example.invalid";
pub const DEFAULT_COUNTRIES: &[&str] = &["UA", "PL", "DE", "NL", "CZ", "RO"];
pub const DEFAULT_PROTOCOLS: &[&str] = &["socks5", "https", "http"];
pub const DEFAULT_ANONYMITY: &str = "anonymous";
pub const DEFAULT_TIMEOUT_MS: u64 = 12_000;
pub const DEFAULT_MAX_RETRIES: usize = 2;
pub const DEFAULT_STICKY_TTL_SECS: u64 = 180;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProxyHubMode {
    #[default]
    Off,
    Fallback,
    Primary,
}

impl ProxyHubMode {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fallback" | "auto" => Self::Fallback,
            "primary" | "only" | "required" => Self::Primary,
            _ => Self::Off,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Fallback => "fallback",
            Self::Primary => "primary",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyHubConfig {
    pub enabled: bool,
    pub mode: ProxyHubMode,
    pub base_url: String,
    pub api_key: String,
    pub countries: Vec<String>,
    pub allow_any_country: bool,
    pub protocols: Vec<String>,
    pub anonymity: String,
    pub require_https: bool,
    pub timeout_ms: u64,
    pub max_retries: usize,
    pub sticky_ttl_secs: u64,
}

impl Default for ProxyHubConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: ProxyHubMode::Fallback,
            base_url: DEFAULT_PROXYHUB_URL.to_string(),
            api_key: String::new(),
            countries: DEFAULT_COUNTRIES.iter().map(|s| (*s).to_string()).collect(),
            allow_any_country: true,
            protocols: DEFAULT_PROTOCOLS.iter().map(|s| (*s).to_string()).collect(),
            anonymity: DEFAULT_ANONYMITY.to_string(),
            require_https: true,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            max_retries: DEFAULT_MAX_RETRIES,
            sticky_ttl_secs: DEFAULT_STICKY_TTL_SECS,
        }
    }
}

impl ProxyHubConfig {
    pub fn normalized(mut self) -> Self {
        self.base_url = self.base_url.trim().trim_end_matches('/').to_string();
        self.api_key = self.api_key.trim().to_string();
        self.countries = self
            .countries
            .into_iter()
            .map(|c| c.trim().to_ascii_uppercase())
            .filter(|c| c.len() == 2 && c.bytes().all(|b| b.is_ascii_alphabetic()))
            .collect();
        self.protocols = self
            .protocols
            .into_iter()
            .map(|p| normalize_protocol(&p))
            .filter(|p| !p.is_empty())
            .collect();
        if self.protocols.is_empty() {
            self.protocols = DEFAULT_PROTOCOLS.iter().map(|s| (*s).to_string()).collect();
        }
        self.anonymity = match self.anonymity.trim().to_ascii_lowercase().as_str() {
            "elite" => "elite".to_string(),
            "anonymous" => "anonymous".to_string(),
            "transparent" => "transparent".to_string(),
            _ => String::new(),
        };
        self.timeout_ms = self.timeout_ms.clamp(1_000, 45_000);
        self.max_retries = self.max_retries.clamp(1, 5);
        self.sticky_ttl_secs = self.sticky_ttl_secs.min(1_800);
        if !self.enabled {
            self.mode = ProxyHubMode::Off;
        } else if self.mode == ProxyHubMode::Off {
            self.mode = ProxyHubMode::Fallback;
        }
        self
    }

    pub fn is_active(&self) -> bool {
        self.enabled && self.mode != ProxyHubMode::Off && !self.base_url.is_empty()
    }

    pub fn api_key_prefix(&self) -> String {
        if self.api_key.is_empty() {
            return String::new();
        }
        self.api_key.chars().take(8).collect()
    }

    pub fn public_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "active": self.is_active(),
            "mode": self.mode.as_str(),
            "base_url": self.base_url,
            "api_key_set": !self.api_key.is_empty(),
            "api_key_prefix": self.api_key_prefix(),
            "countries": self.countries,
            "allow_any_country": self.allow_any_country,
            "protocols": self.protocols,
            "anonymity": self.anonymity,
            "require_https": self.require_https,
            "timeout_ms": self.timeout_ms,
            "max_retries": self.max_retries,
            "sticky_ttl_secs": self.sticky_ttl_secs,
        })
    }

    pub fn parse_csv(raw: &str) -> Vec<String> {
        raw.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect()
    }

    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup<F>(get: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut cfg = Self::default();
        if let Some(v) = get("POWER_PROXYHUB_ENABLED") {
            cfg.enabled = parse_bool(&v);
        }
        if let Some(v) = get("POWER_PROXYHUB_MODE")
            && !v.trim().is_empty()
        {
            cfg.mode = ProxyHubMode::parse(&v);
        }
        if let Some(v) = get("POWER_PROXYHUB_URL")
            && !v.trim().is_empty()
        {
            cfg.base_url = v;
        }
        if let Some(v) = get("POWER_PROXYHUB_API_KEY") {
            cfg.api_key = v;
        }
        if let Some(v) = get("POWER_PROXYHUB_COUNTRIES")
            && !v.trim().is_empty()
        {
            cfg.countries = Self::parse_csv(&v);
        }
        if let Some(v) = get("POWER_PROXYHUB_ALLOW_ANY_COUNTRY") {
            cfg.allow_any_country = parse_bool(&v);
        }
        if let Some(v) = get("POWER_PROXYHUB_PROTOCOLS")
            && !v.trim().is_empty()
        {
            cfg.protocols = Self::parse_csv(&v);
        }
        if let Some(v) = get("POWER_PROXYHUB_ANONYMITY") {
            cfg.anonymity = v;
        }
        if let Some(v) = get("POWER_PROXYHUB_REQUIRE_HTTPS") {
            cfg.require_https = parse_bool(&v);
        }
        if let Some(v) = get("POWER_PROXYHUB_TIMEOUT_MS")
            && let Ok(ms) = v.trim().parse::<u64>()
        {
            cfg.timeout_ms = ms;
        }
        if let Some(v) = get("POWER_PROXYHUB_RETRIES")
            && let Ok(n) = v.trim().parse::<usize>()
        {
            cfg.max_retries = n;
        }
        if let Some(v) = get("POWER_PROXYHUB_STICKY_TTL_SECS")
            && let Ok(s) = v.trim().parse::<u64>()
        {
            cfg.sticky_ttl_secs = s;
        }
        cfg.normalized()
    }
}

fn parse_bool(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

pub fn normalize_protocol(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "http" => "http".to_string(),
        "https" => "https".to_string(),
        "socks4" | "socks4a" => "socks4".to_string(),
        "socks5" | "socks5h" => "socks5".to_string(),
        _ => String::new(),
    }
}
