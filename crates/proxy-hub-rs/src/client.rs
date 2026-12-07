use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use proxy_rs::port::api::{
    DirectTransport, HeaderList, ProxyClient, ProxyConfig, ProxyError, ProxyFields, Timeouts,
    Verify,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::config::{ProxyHubConfig, ProxyHubMode, normalize_protocol};

const USER_AGENT: &str = "dtek-data-proxyhub/1.0";
const MAX_API_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const STATS_CACHE_TTL: Duration = Duration::from_secs(20);
const REPORT_QUEUE_CAP: usize = 256;
const REPORT_BATCH_MAX: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyLease {
    pub id: i64,
    pub lease_id: String,
    pub protocol: String,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    pub url: String,
    #[serde(default)]
    pub country: Option<String>,
    #[serde(default)]
    pub anonymity: Option<String>,
    #[serde(default)]
    pub latency_ms: Option<u64>,
    #[serde(default)]
    pub exit_ip: Option<String>,
    #[serde(default)]
    pub supports_https: bool,
    #[serde(default)]
    pub checked_at: Option<i64>,
}

impl ProxyLease {
    pub fn normalized_protocol(&self) -> String {
        normalize_protocol(&self.protocol)
    }

    pub fn redacted_label(&self) -> String {
        let country = self.country.as_deref().unwrap_or("--");
        format!(
            "{}://{}:{} ({})",
            self.protocol, self.host, self.port, country
        )
    }

    pub fn to_proxy_config(
        &self,
        connect_timeout: f64,
        read_timeout: f64,
        write_timeout: f64,
    ) -> Result<ProxyConfig, ProxyError> {
        let ptype = match self.normalized_protocol().as_str() {
            "socks5" => "socks5h",
            "socks4" => "socks4",
            _ => "http",
        };
        ProxyConfig::new(ProxyFields {
            enabled: Some(true),
            host: Ok(self.host.clone()),
            port: Some(i64::from(self.port)),
            proxy_type: Ok(ptype.to_string()),
            username: Some(self.username.clone().unwrap_or_default()),
            password: Some(self.password.clone().unwrap_or_default()),
            connect_timeout: proxy_rs::port::api::TimeoutArg::Number(connect_timeout),
            read_timeout: proxy_rs::port::api::TimeoutArg::Number(read_timeout),
            write_timeout: proxy_rs::port::api::TimeoutArg::Number(write_timeout),
            ..ProxyFields::default()
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
struct ProxyApiResponse {
    #[serde(default)]
    proxies: Vec<ProxyLease>,
    #[serde(default)]
    checked: u64,
    #[serde(default)]
    elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyHubStats {
    pub pool_alive: u64,
    #[serde(default)]
    pub countries_available: u64,
    #[serde(default)]
    pub available_by_protocol: HashMap<String, u64>,
    #[serde(default)]
    pub available_by_anonymity: HashMap<String, u64>,
    #[serde(default)]
    pub median_latency_ms: Option<u64>,
    #[serde(default)]
    pub max_proxy_count: Option<u64>,
    #[serde(default)]
    pub rate_limit_per_min: Option<u64>,
    #[serde(default)]
    pub server_time: Option<i64>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub reserved_top: Option<u64>,
    #[serde(default)]
    pub reserved_alive: Option<u64>,
    #[serde(default)]
    pub guest_alive: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_id: Option<i64>,
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_sent: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_received: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

impl UsageReport {
    pub fn for_lease(lease: &ProxyLease, success: bool) -> Self {
        Self {
            lease_id: Some(lease.lease_id.clone()),
            proxy_id: None,
            success,
            latency_ms: None,
            bytes_sent: None,
            bytes_received: None,
            requests: Some(1),
            status_code: None,
            error: None,
            target: None,
        }
    }

    pub fn sanitized(mut self) -> Self {
        if let Some(err) = self.error.as_mut()
            && err.len() > 480
        {
            err.truncate(480);
        }
        if let Some(target) = self.target.as_mut()
            && target.len() > 250
        {
            target.truncate(250);
        }
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct AcquireParams {
    pub count: usize,
    pub exclude: Vec<i64>,
    pub protocols_override: Option<Vec<String>>,
    pub require_https_override: Option<bool>,
    pub timeout_ms_override: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckResult {
    pub ok: bool,
    pub elapsed_ms: u64,
    pub stats: Option<ProxyHubStats>,
    pub sample_proxy: Option<SampleProxyInfo>,
    pub report_accepted: Option<bool>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SampleProxyInfo {
    pub id: i64,
    pub protocol: String,
    pub host: String,
    pub port: u16,
    pub country: Option<String>,
    pub anonymity: Option<String>,
    pub latency_ms: Option<u64>,
    pub supports_https: bool,
    pub exit_ip: Option<String>,
    pub checked_candidates: u64,
    pub api_elapsed_ms: u64,
}

#[derive(Debug, Clone)]
pub enum ProxyHubError {
    Disabled,
    NoWorkingProxy { checked: u64, message: String },
    Unauthorized(String),
    RateLimited { retry_after_sec: u64 },
    Http { status: u16, message: String },
    Transport(String),
    Decode(String),
}

impl std::fmt::Display for ProxyHubError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => write!(f, "ProxyHub is disabled"),
            Self::NoWorkingProxy { checked, message } => {
                write!(f, "no working proxy (checked={checked}): {message}")
            }
            Self::Unauthorized(m) => write!(f, "ProxyHub unauthorized: {m}"),
            Self::RateLimited { retry_after_sec } => {
                write!(f, "ProxyHub rate limited (retry after {retry_after_sec}s)")
            }
            Self::Http { status, message } => write!(f, "ProxyHub HTTP {status}: {message}"),
            Self::Transport(m) => write!(f, "ProxyHub transport error: {m}"),
            Self::Decode(m) => write!(f, "ProxyHub decode error: {m}"),
        }
    }
}

impl std::error::Error for ProxyHubError {}

#[derive(Debug, Default)]
pub struct ProxyHubMetrics {
    pub leases_acquired: AtomicU64,
    pub leases_failed: AtomicU64,
    pub fallback_attempts: AtomicU64,
    pub fallback_ok: AtomicU64,
    pub fallback_fail: AtomicU64,
    pub reports_enqueued: AtomicU64,
    pub reports_sent: AtomicU64,
    pub reports_failed: AtomicU64,
    pub reports_dropped: AtomicU64,
    pub bytes_sent: AtomicU64,
    pub bytes_received: AtomicU64,
}

impl ProxyHubMetrics {
    pub fn snapshot_json(&self) -> Value {
        json!({
            "leases_acquired": self.leases_acquired.load(Ordering::Relaxed),
            "leases_failed": self.leases_failed.load(Ordering::Relaxed),
            "fallback_attempts": self.fallback_attempts.load(Ordering::Relaxed),
            "fallback_ok": self.fallback_ok.load(Ordering::Relaxed),
            "fallback_fail": self.fallback_fail.load(Ordering::Relaxed),
            "reports_enqueued": self.reports_enqueued.load(Ordering::Relaxed),
            "reports_sent": self.reports_sent.load(Ordering::Relaxed),
            "reports_failed": self.reports_failed.load(Ordering::Relaxed),
            "reports_dropped": self.reports_dropped.load(Ordering::Relaxed),
            "bytes_sent": self.bytes_sent.load(Ordering::Relaxed),
            "bytes_received": self.bytes_received.load(Ordering::Relaxed),
        })
    }
}

pub struct ProxyHubClient {
    config: RwLock<ProxyHubConfig>,
    verify: Verify,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    stats_cache: Mutex<Option<(Instant, ProxyHubStats)>>,
    sticky: Mutex<HashMap<String, (Instant, ProxyLease)>>,
    last_error: Mutex<Option<String>>,
    last_check: Mutex<Option<CheckResult>>,
    metrics: Arc<ProxyHubMetrics>,
    report_tx: mpsc::Sender<UsageReport>,
    report_rx: Mutex<Option<mpsc::Receiver<UsageReport>>>,
    reporter_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ProxyHubClient {
    pub fn new(config: ProxyHubConfig) -> Arc<Self> {
        Self::with_options(config, Verify::Default, Arc::new(|| 0))
    }

    pub fn with_options(
        config: ProxyHubConfig,
        verify: Verify,
        clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Arc<Self> {
        let (report_tx, report_rx) = mpsc::channel(REPORT_QUEUE_CAP);
        Arc::new(Self {
            config: RwLock::new(config.normalized()),
            verify,
            clock,
            stats_cache: Mutex::new(None),
            sticky: Mutex::new(HashMap::new()),
            last_error: Mutex::new(None),
            last_check: Mutex::new(None),
            metrics: Arc::new(ProxyHubMetrics::default()),
            report_tx,
            report_rx: Mutex::new(Some(report_rx)),
            reporter_task: Mutex::new(None),
        })
    }

    /// Starts the background async batch reporter task (idempotent).
    pub fn start_reporter(self: &Arc<Self>) {
        let rx = {
            let mut slot = self.report_rx.lock().unwrap_or_else(|e| e.into_inner());
            slot.take()
        };
        let Some(mut rx) = rx else {
            return;
        };
        let client = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let mut batch: Vec<UsageReport> = Vec::with_capacity(REPORT_BATCH_MAX);
            loop {
                batch.clear();
                let first = match rx.recv().await {
                    Some(item) => item,
                    None => break,
                };
                batch.push(first.sanitized());
                let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
                while batch.len() < REPORT_BATCH_MAX {
                    match tokio::time::timeout_at(deadline, rx.recv()).await {
                        Ok(Some(item)) => batch.push(item.sanitized()),
                        Ok(None) => break,
                        Err(_) => break,
                    }
                }
                if !batch.is_empty() {
                    if let Err(err) = client.send_reports_now(&batch).await {
                        client
                            .metrics
                            .reports_failed
                            .fetch_add(batch.len() as u64, Ordering::Relaxed);
                        log::debug!(target: "dtek.proxyhub", "report batch failed: {err}");
                    } else {
                        client
                            .metrics
                            .reports_sent
                            .fetch_add(batch.len() as u64, Ordering::Relaxed);
                    }
                }
            }
        });
        let mut slot = self.reporter_task.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(handle);
    }

    pub async fn stop_reporter(&self) {
        let handle = {
            let mut slot = self.reporter_task.lock().unwrap_or_else(|e| e.into_inner());
            slot.take()
        };
        if let Some(h) = handle {
            h.abort();
            let _ = h.await;
        }
    }

    pub fn config(&self) -> ProxyHubConfig {
        self.config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn set_config(&self, config: ProxyHubConfig) {
        let normalized = config.normalized();
        {
            let mut guard = self.config.write().unwrap_or_else(|e| e.into_inner());
            *guard = normalized;
        }
        self.stats_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.sticky
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn is_active(&self) -> bool {
        self.config().is_active()
    }

    pub fn mode(&self) -> ProxyHubMode {
        let cfg = self.config();
        if cfg.is_active() {
            cfg.mode
        } else {
            ProxyHubMode::Off
        }
    }

    pub fn metrics(&self) -> &Arc<ProxyHubMetrics> {
        &self.metrics
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn last_check(&self) -> Option<CheckResult> {
        self.last_check
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_last_error(&self, err: Option<String>) {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = err;
    }

    fn http_client(&self, timeout_ms: u64) -> ProxyClient {
        let secs = (timeout_ms as f64 / 1000.0).clamp(1.0, 50.0);
        let transport = Arc::new(DirectTransport::new(self.verify.clone()));
        let headers: HeaderList = vec![
            ("User-Agent".to_string(), USER_AGENT.to_string()),
            ("Accept".to_string(), "application/json".to_string()),
        ];
        ProxyClient::new(
            transport,
            Some(&headers),
            Timeouts {
                connect: Some(secs.min(10.0)),
                read: Some(secs + 5.0),
                write: Some(10.0),
                pool: Some(10.0),
            },
            false,
        )
        .with_max_response_bytes(MAX_API_RESPONSE_BYTES)
        .with_clock(Arc::clone(&self.clock))
    }

    fn auth_headers(cfg: &ProxyHubConfig, json_body: bool) -> HeaderList {
        let mut h = Vec::with_capacity(2);
        if !cfg.api_key.is_empty() {
            h.push((
                "Authorization".to_string(),
                format!("Bearer {}", cfg.api_key),
            ));
        }
        if json_body {
            h.push(("Content-Type".to_string(), "application/json".to_string()));
        }
        h
    }

    /// Acquires live-verified proxies using the configured country & anonymity cascade.
    pub async fn acquire(&self, params: &AcquireParams) -> Result<Vec<ProxyLease>, ProxyHubError> {
        let (leases, _, _) = self.acquire_detailed(params).await?;
        Ok(leases)
    }

    async fn acquire_detailed(
        &self,
        params: &AcquireParams,
    ) -> Result<(Vec<ProxyLease>, u64, u64), ProxyHubError> {
        let cfg = self.config();
        if !cfg.is_active() {
            return Err(ProxyHubError::Disabled);
        }
        let count = params
            .count
            .clamp(1, if cfg.api_key.is_empty() { 10 } else { 20 });
        let max_budget = if cfg.api_key.is_empty() {
            20_000
        } else {
            45_000
        };
        let timeout_ms = params
            .timeout_ms_override
            .unwrap_or(cfg.timeout_ms)
            .clamp(1_000, max_budget);
        let protocols = params
            .protocols_override
            .as_deref()
            .unwrap_or(&cfg.protocols);
        let require_https = params.require_https_override.unwrap_or(cfg.require_https);

        // Build country/anonymity cascade steps:
        // 1. Primary country alone (e.g. UA) + anonymity
        // 2. Remaining preferred countries (e.g. PL,DE,NL,CZ,RO) + anonymity
        // 3. Any country + anonymity (if allow_any_country)
        // 4. Any country without anonymity filter (last resort if allow_any_country && anonymity set)
        let mut steps: Vec<(Option<String>, Option<String>)> = Vec::new();
        let anon = (!cfg.anonymity.is_empty()).then(|| cfg.anonymity.clone());
        if let Some(first) = cfg.countries.first() {
            steps.push((Some(first.clone()), anon.clone()));
            if cfg.countries.len() > 1 {
                steps.push((Some(cfg.countries[1..].join(",")), anon.clone()));
            }
        }
        if cfg.allow_any_country || cfg.countries.is_empty() {
            steps.push((None, anon.clone()));
            if anon.is_some() {
                steps.push((None, None));
            }
        }

        let per_step_timeout = if steps.len() > 1 {
            (timeout_ms / 2).clamp(3_000, 15_000)
        } else {
            timeout_ms
        };

        let mut total_checked = 0u64;
        let mut last_err = ProxyHubError::NoWorkingProxy {
            checked: 0,
            message: "no cascade steps executed".to_string(),
        };

        for (country, anonymity) in steps {
            match self
                .acquire_single_step(
                    &cfg,
                    country.as_deref(),
                    anonymity.as_deref(),
                    protocols,
                    require_https,
                    count,
                    &params.exclude,
                    per_step_timeout,
                )
                .await
            {
                Ok(resp) if !resp.proxies.is_empty() => {
                    self.metrics
                        .leases_acquired
                        .fetch_add(resp.proxies.len() as u64, Ordering::Relaxed);
                    self.set_last_error(None);
                    return Ok((resp.proxies, resp.checked + total_checked, resp.elapsed_ms));
                }
                Ok(resp) => {
                    total_checked += resp.checked;
                    last_err = ProxyHubError::NoWorkingProxy {
                        checked: total_checked,
                        message: "empty proxy list".to_string(),
                    };
                }
                Err(ProxyHubError::NoWorkingProxy { checked, message }) => {
                    total_checked += checked;
                    last_err = ProxyHubError::NoWorkingProxy {
                        checked: total_checked,
                        message,
                    };
                }
                Err(other) => {
                    self.metrics.leases_failed.fetch_add(1, Ordering::Relaxed);
                    self.set_last_error(Some(other.to_string()));
                    return Err(other);
                }
            }
        }

        self.metrics.leases_failed.fetch_add(1, Ordering::Relaxed);
        self.set_last_error(Some(last_err.to_string()));
        Err(last_err)
    }

    #[allow(clippy::too_many_arguments)]
    async fn acquire_single_step(
        &self,
        cfg: &ProxyHubConfig,
        country: Option<&str>,
        anonymity: Option<&str>,
        protocols: &[String],
        require_https: bool,
        count: usize,
        exclude: &[i64],
        timeout_ms: u64,
    ) -> Result<ProxyApiResponse, ProxyHubError> {
        let mut qs = Vec::new();
        if let Some(c) = country {
            qs.push(format!("country={c}"));
        }
        if !protocols.is_empty() {
            qs.push(format!("protocol={}", protocols.join(",")));
        }
        if let Some(a) = anonymity {
            qs.push(format!("anonymity={a}"));
        }
        if require_https {
            qs.push("https=true".to_string());
        }
        qs.push(format!("count={count}"));
        qs.push(format!("timeout_ms={timeout_ms}"));
        if !exclude.is_empty() {
            let ids: Vec<String> = exclude.iter().map(ToString::to_string).collect();
            qs.push(format!("exclude={}", ids.join(",")));
        }
        let url = format!("{}/api/v1/proxy?{}", cfg.base_url, qs.join("&"));
        let client = self.http_client(timeout_ms);
        let headers = Self::auth_headers(cfg, false);
        let resp = client
            .request("GET", &url, Some(&headers), None)
            .await
            .map_err(|e| ProxyHubError::Transport(redact_secret(&e.to_string(), &cfg.api_key)))?;

        Self::parse_proxy_response(resp.status, &resp.content, &cfg.api_key)
    }

    fn parse_proxy_response(
        status: u16,
        body: &[u8],
        secret: &str,
    ) -> Result<ProxyApiResponse, ProxyHubError> {
        if (200..300).contains(&status) {
            return serde_json::from_slice::<ProxyApiResponse>(body)
                .map_err(|e| ProxyHubError::Decode(e.to_string()));
        }
        let err_json: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let code = err_json
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let message = redact_secret(
            err_json
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("request failed"),
            secret,
        );
        match status {
            401 | 403 => Err(ProxyHubError::Unauthorized(message)),
            404 if code == "no_working_proxy" => Err(ProxyHubError::NoWorkingProxy {
                checked: err_json.get("checked").and_then(Value::as_u64).unwrap_or(0),
                message,
            }),
            429 => Err(ProxyHubError::RateLimited {
                retry_after_sec: err_json
                    .get("retry_after_sec")
                    .and_then(Value::as_u64)
                    .unwrap_or(30),
            }),
            _ => Err(ProxyHubError::Http { status, message }),
        }
    }

    /// Returns a sticky lease for `scope_key` if still fresh and not excluded; otherwise acquires a new one.
    pub async fn acquire_sticky(
        &self,
        scope_key: &str,
        exclude: &[i64],
        force_fresh: bool,
    ) -> Result<ProxyLease, ProxyHubError> {
        let cfg = self.config();
        if !cfg.is_active() {
            return Err(ProxyHubError::Disabled);
        }
        let ttl = Duration::from_secs(cfg.sticky_ttl_secs);
        if !force_fresh && !ttl.is_zero() {
            let guard = self.sticky.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, lease)) = guard.get(scope_key)
                && at.elapsed() < ttl
                && !exclude.contains(&lease.id)
            {
                return Ok(lease.clone());
            }
        }
        let params = AcquireParams {
            count: 1,
            exclude: exclude.to_vec(),
            ..AcquireParams::default()
        };
        let mut leases = self.acquire(&params).await?;
        let lease = leases.pop().ok_or_else(|| ProxyHubError::NoWorkingProxy {
            checked: 0,
            message: "empty response".to_string(),
        })?;
        if !ttl.is_zero() {
            let mut guard = self.sticky.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(scope_key.to_string(), (Instant::now(), lease.clone()));
        }
        Ok(lease)
    }

    pub fn invalidate_sticky(&self, scope_key: &str, proxy_id: i64) {
        let mut guard = self.sticky.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, lease)) = guard.get(scope_key)
            && lease.id == proxy_id
        {
            guard.remove(scope_key);
        }
    }

    /// Enqueues a usage report for async delivery to `POST /api/v1/report`.
    /// No-op when API key is not configured (ProxyHub requires a key for reports).
    pub fn enqueue_report(&self, report: UsageReport) {
        if let Some(sent) = report.bytes_sent {
            self.metrics.bytes_sent.fetch_add(sent, Ordering::Relaxed);
        }
        if let Some(recv) = report.bytes_received {
            self.metrics
                .bytes_received
                .fetch_add(recv, Ordering::Relaxed);
        }
        let cfg = self.config();
        if !cfg.is_active() || cfg.api_key.is_empty() {
            return;
        }
        match self.report_tx.try_send(report.sanitized()) {
            Ok(()) => {
                self.metrics
                    .reports_enqueued
                    .fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                self.metrics.reports_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Sends one or more usage reports synchronously to `POST /api/v1/report`.
    pub async fn send_reports_now(&self, reports: &[UsageReport]) -> Result<Value, ProxyHubError> {
        let cfg = self.config();
        if !cfg.is_active() {
            return Err(ProxyHubError::Disabled);
        }
        if cfg.api_key.is_empty() {
            return Err(ProxyHubError::Unauthorized(
                "API key required for /api/v1/report".to_string(),
            ));
        }
        if reports.is_empty() {
            return Ok(json!({ "accepted": 0, "rejected": [] }));
        }
        let url = format!("{}/api/v1/report", cfg.base_url);
        let payload =
            serde_json::to_vec(reports).map_err(|e| ProxyHubError::Decode(e.to_string()))?;
        let client = self.http_client(8_000);
        let headers = Self::auth_headers(&cfg, true);
        let resp = client
            .request("POST", &url, Some(&headers), Some(payload))
            .await
            .map_err(|e| ProxyHubError::Transport(redact_secret(&e.to_string(), &cfg.api_key)))?;
        if (200..300).contains(&resp.status) {
            let parsed: Value = serde_json::from_slice(&resp.content).unwrap_or(json!({}));
            return Ok(parsed);
        }
        let err_json: Value = serde_json::from_slice(&resp.content).unwrap_or(Value::Null);
        let msg = redact_secret(
            err_json
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("report rejected"),
            &cfg.api_key,
        );
        match resp.status {
            401 | 403 => Err(ProxyHubError::Unauthorized(msg)),
            429 => Err(ProxyHubError::RateLimited {
                retry_after_sec: err_json
                    .get("retry_after_sec")
                    .and_then(Value::as_u64)
                    .unwrap_or(30),
            }),
            _ => Err(ProxyHubError::Http {
                status: resp.status,
                message: msg,
            }),
        }
    }

    /// Fetches `/api/v1/stats` (cached for 20s unless `force_refresh` is true).
    pub async fn stats(&self, force_refresh: bool) -> Result<ProxyHubStats, ProxyHubError> {
        let cfg = self.config();
        if cfg.base_url.is_empty() {
            return Err(ProxyHubError::Disabled);
        }
        if !force_refresh {
            let guard = self.stats_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, cached)) = guard.as_ref()
                && at.elapsed() < STATS_CACHE_TTL
            {
                return Ok(cached.clone());
            }
        }
        let url = format!("{}/api/v1/stats", cfg.base_url);
        let client = self.http_client(8_000);
        let headers = Self::auth_headers(&cfg, false);
        let resp = client
            .request("GET", &url, Some(&headers), None)
            .await
            .map_err(|e| ProxyHubError::Transport(redact_secret(&e.to_string(), &cfg.api_key)))?;
        if !(200..300).contains(&resp.status) {
            let err_json: Value = serde_json::from_slice(&resp.content).unwrap_or(Value::Null);
            let msg = redact_secret(
                err_json
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("stats failed"),
                &cfg.api_key,
            );
            return Err(match resp.status {
                401 | 403 => ProxyHubError::Unauthorized(msg),
                _ => ProxyHubError::Http {
                    status: resp.status,
                    message: msg,
                },
            });
        }
        let parsed: ProxyHubStats = serde_json::from_slice(&resp.content)
            .map_err(|e| ProxyHubError::Decode(e.to_string()))?;
        *self.stats_cache.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((Instant::now(), parsed.clone()));
        Ok(parsed)
    }

    /// Live connectivity & lease check used by the Admin UI "Test ProxyHub" button.
    pub async fn check(&self) -> CheckResult {
        let started = Instant::now();
        let cfg = self.config();
        if cfg.base_url.is_empty() {
            let res = CheckResult {
                ok: false,
                elapsed_ms: 0,
                stats: None,
                sample_proxy: None,
                report_accepted: None,
                error: Some("ProxyHub base_url is empty".to_string()),
            };
            *self.last_check.lock().unwrap_or_else(|e| e.into_inner()) = Some(res.clone());
            return res;
        }
        let stats = match self.stats(true).await {
            Ok(s) => Some(s),
            Err(e) => {
                let res = CheckResult {
                    ok: false,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stats: None,
                    sample_proxy: None,
                    report_accepted: None,
                    error: Some(e.to_string()),
                };
                *self.last_check.lock().unwrap_or_else(|e| e.into_inner()) = Some(res.clone());
                return res;
            }
        };

        let mut temp_cfg = cfg.clone();
        temp_cfg.enabled = true;
        if temp_cfg.mode == ProxyHubMode::Off {
            temp_cfg.mode = ProxyHubMode::Fallback;
        }
        let acquire_res = if cfg.is_active() {
            self.acquire_detailed(&AcquireParams {
                count: 1,
                timeout_ms_override: Some(cfg.timeout_ms.min(15_000)),
                ..AcquireParams::default()
            })
            .await
        } else {
            let probe = ProxyHubClient::with_options(
                temp_cfg,
                self.verify.clone(),
                Arc::clone(&self.clock),
            );
            probe
                .acquire_detailed(&AcquireParams {
                    count: 1,
                    timeout_ms_override: Some(12_000),
                    ..AcquireParams::default()
                })
                .await
        };

        let res = match acquire_res {
            Ok((mut leases, checked, api_elapsed_ms)) => {
                let sample = leases.pop();
                let mut report_accepted = None;
                let sample_info = sample.as_ref().map(|p| SampleProxyInfo {
                    id: p.id,
                    protocol: p.protocol.clone(),
                    host: p.host.clone(),
                    port: p.port,
                    country: p.country.clone(),
                    anonymity: p.anonymity.clone(),
                    latency_ms: p.latency_ms,
                    supports_https: p.supports_https,
                    exit_ip: p.exit_ip.clone(),
                    checked_candidates: checked,
                    api_elapsed_ms,
                });
                if let Some(p) = sample.as_ref()
                    && !cfg.api_key.is_empty()
                    && cfg.is_active()
                {
                    let mut rep = UsageReport::for_lease(p, true);
                    rep.latency_ms = p.latency_ms;
                    rep.target = Some("proxyhub-healthcheck".to_string());
                    report_accepted = Some(self.send_reports_now(&[rep]).await.is_ok());
                }
                CheckResult {
                    ok: sample_info.is_some(),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stats,
                    sample_proxy: sample_info,
                    report_accepted,
                    error: None,
                }
            }
            Err(e) => CheckResult {
                ok: false,
                elapsed_ms: started.elapsed().as_millis() as u64,
                stats,
                sample_proxy: None,
                report_accepted: None,
                error: Some(e.to_string()),
            },
        };
        *self.last_check.lock().unwrap_or_else(|e| e.into_inner()) = Some(res.clone());
        res
    }

    pub async fn status_json(
        &self,
        provider_proxy_required: bool,
        legacy_pool_enabled: bool,
    ) -> Value {
        let cfg = self.config();
        let cached_stats = {
            let guard = self.stats_cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.as_ref().map(|(_, s)| s.clone())
        };
        let stats = if cached_stats.is_some() {
            cached_stats
        } else if cfg.is_active() {
            self.stats(false).await.ok()
        } else {
            None
        };
        json!({
            "config": cfg.public_json(),
            "provider_proxy_required": provider_proxy_required,
            "env_managed": provider_proxy_required,
            "legacy_pool_enabled": legacy_pool_enabled,
            "metrics": self.metrics.snapshot_json(),
            "stats": stats,
            "last_error": self.last_error(),
            "last_check": self.last_check(),
        })
    }
}

pub fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_string();
    }
    text.replace(secret, "[REDACTED]")
}
