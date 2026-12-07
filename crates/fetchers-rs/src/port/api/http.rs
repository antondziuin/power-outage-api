//! `HttpFetcher`: the schedule page over httpx with a browser's headers, then through the
//! configured proxy, then through the best proxies of the UA pool.

use std::sync::Arc;

use config_rs::port::api::Settings;
use http_client_rs::port::api::{
    Env, VerifyArg, get_active_proxyhub, prepare_ssl_context_on, required_provider_proxy,
    verify_of,
};
use logs_rs::port::api::{ProviderRequest, infer_source_id};
use proxy_hub_rs::{ProxyHubClient, UsageReport};
use proxy_pool_rs::port::api::{
    ConfigTimeouts, Exclude, UkrainianProxyPool, UsageError, get_active_proxy_pool,
};
use proxy_rs::port::api::{
    AutoProxyTransport, ClientOptions, ClientResponse, CountingBackend, DirectTransport,
    HeaderList, Hooks, HttpProxyTransport, NetworkBackend, ProxyClient, ProxyConfig, ProxyEndpoint,
    RecordFn, SleepFn, Socks4Transport, Socks5hTransport, Timeouts, TrafficCounter, Transport,
    create_proxy_client,
};

use super::{
    BROWSER_HEADERS, BoxFuture, FetchResult, Fetcher, HTTP_RETRY_DELAY, LogFn, ProxyError,
    SettingsCell, USER_AGENT, fetch_error, parse_error,
};

/// `time.perf_counter()`.
pub type PerfCounter = Arc<dyn Fn() -> f64 + Send + Sync>;

/// Where the fetchers sleep, read the clock, record provider requests and log (`dtek.fetcher`,
/// levels `"DEBUG"` and `"WARNING"`); the hooks and network backend of the proxy transports;
/// the UA pool (`None`: `get_active_proxy_pool()`); the environment `prepare_ssl_context` reads
/// and the pool it reads certificate files on (rust/app: its tracked pool, routes plan 3.8).
/// [`FetchEnv::default`] is the process's.
#[derive(Clone)]
pub struct FetchEnv {
    pub sleep: SleepFn,
    pub perf_counter: PerfCounter,
    pub record: RecordFn,
    pub log: LogFn,
    pub proxy_hooks: Hooks,
    pub network_backend: Option<Arc<dyn NetworkBackend>>,
    pub pool: Option<UkrainianProxyPool>,
    pub ssl_env: Env,
    pub blocking: blocking_pool::BlockingPool,
}

impl Default for FetchEnv {
    fn default() -> Self {
        let start = std::time::Instant::now();
        FetchEnv {
            sleep: Arc::new(|secs: f64| {
                Box::pin(async move {
                    if let Ok(d) = std::time::Duration::try_from_secs_f64(secs) {
                        tokio::time::sleep(d).await;
                    }
                })
            }),
            perf_counter: Arc::new(move || start.elapsed().as_secs_f64()),
            record: Arc::new(|request: ProviderRequest| {
                logs_rs::port::api::record_provider_request(request, None);
            }),
            log: Arc::new(|level: &str, message: String| match level {
                "WARNING" => log::warn!(target: "dtek.fetcher", "{message}"),
                _ => log::debug!(target: "dtek.fetcher", "{message}"),
            }),
            proxy_hooks: Hooks::default(),
            network_backend: None,
            pool: None,
            ssl_env: Arc::new(|name: &str| std::env::var(name).ok()),
            blocking: Default::default(),
        }
    }
}

impl FetchEnv {
    /// `httpx.AsyncClient(...)` ([`ProxyClient::new`]) whose cookie jar reads
    /// `proxy_hooks.utcnow`, as http.cookiejar reads `time.time()` (core mode's one clock).
    pub fn client(
        &self,
        transport: Arc<dyn Transport>,
        headers: Option<&[(String, String)]>,
        timeout: Timeouts,
        follow_redirects: bool,
    ) -> ProxyClient {
        let utcnow = Arc::clone(&self.proxy_hooks.utcnow);
        let client = ProxyClient::new(transport, headers, timeout, follow_redirects);
        client.with_clock(Arc::new(move || utcnow().as_second()))
    }
}

/// `HttpFetcher(settings)`.
pub struct HttpFetcher {
    pub settings: SettingsCell,
    pub env: FetchEnv,
}

/// One provider-log entry of the fetcher (`operation="schedule"`, `transport="http"`).
struct Entry<'a> {
    channel: &'a str,
    proxy: Option<(String, String)>,
    attempt: String,
    status: &'a str,
    duration_ms: f64,
    reason: String,
    error: Option<&'a ProxyError>,
}

fn redacted(config: &ProxyConfig, error: ProxyError) -> ProxyError {
    let safe = config.redact_text(&error.message);
    if safe != error.message {
        fetch_error(safe)
    } else {
        error
    }
}

/// `httpx.AsyncClient(headers=headers)` encodes every name and value as ASCII before anything
/// is sent: a non-ASCII agent (`DTEK_USER_AGENT`) raises `UnicodeEncodeError`, which is no
/// `httpx.HTTPError`: no entry, no retry, no fallback.
fn check_headers(headers: &HeaderList) -> Result<(), ProxyError> {
    match py_httpx::request_header_error(headers.as_slice()) {
        Some(message) => Err(ProxyError::new("UnicodeEncodeError", message)),
        None => Ok(()),
    }
}

fn has_page(response: &ClientResponse) -> Option<String> {
    let text = response.text();
    text.contains("DisconSchedule").then_some(text)
}

fn score_text(item: &proxy_pool_rs::port::api::Entry) -> String {
    item.get("score")
        .map_or_else(|| "None".to_string(), |v| v.py_str())
}

impl HttpFetcher {
    pub const NAME: &'static str = "http";

    /// With [`FetchEnv::default`].
    pub fn new(settings: Arc<Settings>) -> Self {
        Self::with_env(settings, FetchEnv::default())
    }

    pub fn with_env(settings: Arc<Settings>, env: FetchEnv) -> Self {
        let settings = SettingsCell::new(settings);
        HttpFetcher { settings, env }
    }

    fn now(&self) -> f64 {
        (self.env.perf_counter)()
    }

    fn since(&self, started: f64) -> f64 {
        (self.now() - started) * 1000.0
    }

    fn source_id(&self, url: &str) -> String {
        infer_source_id(&[url, &self.settings.get().source_url], "")
    }

    fn record(&self, url: &str, entry: Entry<'_>) {
        let (proxy_protocol, proxy_server) = entry.proxy.unzip();
        (self.env.record)(ProviderRequest {
            source_id: self.source_id(url),
            operation: "schedule".into(),
            transport: "http".into(),
            channel: entry.channel.into(),
            status: entry.status.into(),
            target: url.into(),
            attempt: Some(entry.attempt),
            duration_ms: Some(entry.duration_ms),
            proxy_protocol,
            proxy_server,
            reason: Some(entry.reason),
            error: entry.error.map(ProxyError::to_request_error),
            ..ProviderRequest::default()
        });
    }

    async fn sleep(&self, secs: f64) {
        (self.env.sleep)(secs).await;
    }

    async fn verify(&self, trust_env: bool) -> Result<proxy_rs::port::api::Verify, ProxyError> {
        let ctx = prepare_ssl_context_on(
            &self.env.blocking,
            VerifyArg::Bool(true),
            None,
            trust_env,
            self.env.ssl_env.clone(),
        )
        .await
        .map_err(|e| ProxyError::new(e.class, e.message))?;
        Ok(verify_of(&ctx))
    }

    /// `create_proxy_client(config, verify=..., headers=headers, follow_redirects=True,
    /// retries=0, retry_delay=HTTP_RETRY_DELAY)`.
    async fn proxy_client(
        &self,
        config: &ProxyConfig,
        headers: &HeaderList,
    ) -> Result<ProxyClient, ProxyError> {
        let verify = self.verify(false).await?;
        let transport = AutoProxyTransport::with_backend(
            config.clone(),
            verify.clone(),
            0,
            Some(HTTP_RETRY_DELAY),
            self.env.network_backend.clone(),
            self.env.proxy_hooks.clone(),
        )?;
        check_headers(headers)?;
        create_proxy_client(
            config,
            ClientOptions {
                headers: Some(headers.clone()),
                follow_redirects: true,
                verify,
                transport: Some(Arc::new(transport)),
                retries: 0,
                retry_delay: Some(HTTP_RETRY_DELAY),
            },
        )
    }

    /// `client.get(url)` and `response.raise_for_status()`.
    async fn get(client: &ProxyClient, url: &str) -> Result<ClientResponse, ProxyError> {
        let response = client.get(url).await?;
        response.raise_for_status()?;
        Ok(response)
    }

    fn used_protocol(client: &ProxyClient, config: &ProxyConfig) -> String {
        client
            .transport
            .last_protocol()
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| config.proxy_type.clone())
    }

    /// `await fetcher.fetch(url)`.
    pub async fn fetch(&self, url: &str) -> Result<FetchResult, ProxyError> {
        let mut headers: HeaderList = BROWSER_HEADERS
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let agent = self.settings.get().user_agent.clone();
        let agent = if agent.is_empty() { USER_AGENT } else { &agent };
        headers.push(("User-Agent".into(), agent.into()));
        if self.settings.get().provider_proxy_required {
            return self.fetch_via_proxy(url, &headers, None).await;
        }
        let proxy_enabled = self.settings.get().proxy_enabled;
        let mut last_error = None;
        {
            let verify = self.verify(true).await?;
            check_headers(&headers)?;
            let transport: Arc<dyn Transport> = match &self.env.network_backend {
                Some(backend) => Arc::new(DirectTransport::with_backend(verify, backend.clone())),
                None => Arc::new(DirectTransport::new(verify)),
            };
            let t = Some(self.settings.get().request_timeout);
            let timeout = Timeouts {
                connect: t,
                read: t,
                write: t,
                pool: t,
            };
            let client = self.env.client(transport, Some(&headers), timeout, true);
            for attempt in 0..3 {
                let started = self.now();
                match Self::get(&client, url).await {
                    Ok(response) => {
                        if let Some(text) = has_page(&response) {
                            self.record(
                                url,
                                Entry {
                                    channel: "direct",
                                    proxy: None,
                                    attempt: format!("{}/3", attempt + 1),
                                    status: "ok",
                                    duration_ms: self.since(started),
                                    reason: "Сторінку графіка успішно отримано прямим HTTP-запитом"
                                        .into(),
                                    error: None,
                                },
                            );
                            return Ok(FetchResult::new(text));
                        }
                        last_error = Some(parse_error("Отримано заглушку захисту Incapsula"));
                    }
                    Err(e) if e.is_a("HTTPError") => last_error = Some(e),
                    Err(e) => return Err(e),
                }
                let will_retry = attempt < 2 || proxy_enabled;
                let reason = if attempt < 2 {
                    "Повторна спроба прямого HTTP-запиту"
                } else if proxy_enabled {
                    "Перехід на резервний проксі після відмови прямого HTTP"
                } else {
                    "Усі прямі HTTP-спроби вичерпано"
                };
                self.record(
                    url,
                    Entry {
                        channel: "direct",
                        proxy: None,
                        attempt: format!("{}/3", attempt + 1),
                        status: if will_retry { "retry" } else { "error" },
                        duration_ms: self.since(started),
                        reason: reason.into(),
                        error: last_error.as_ref(),
                    },
                );
                if attempt < 2 {
                    self.sleep(HTTP_RETRY_DELAY * f64::from(attempt + 1)).await;
                }
            }
        }
        if proxy_enabled {
            return self.fetch_via_proxy(url, &headers, last_error).await;
        }
        Err(last_error.unwrap_or_else(|| fetch_error("HTTP-запит не вдався")))
    }

    /// `_fetch_via_proxy(url, headers, primary_error=...)`: the configured proxy (three
    /// attempts), then up to two proxies of the UA pool unless the proxy is mandatory.
    async fn fetch_via_proxy(
        &self,
        url: &str,
        headers: &HeaderList,
        primary_error: Option<ProxyError>,
    ) -> Result<FetchResult, ProxyError> {
        let config = match required_provider_proxy(Some(&*self.settings.get()))? {
            Some(config) => config,
            None => ProxyConfig::from_settings(&self.settings.get())?,
        };
        let proxy_server = format!("{}:{}", config.host, config.port);
        if let Some(primary) = &primary_error {
            (self.env.log)(
                "WARNING",
                format!(
                    "Основний HTTP-канал не впорався ({primary}), повторний запит через проксі {}:{}",
                    config.host, config.port
                ),
            );
        }
        let transition = primary_error
            .as_ref()
            .map(|e| format!(" (причина переходу на проксі: {e})"))
            .unwrap_or_default();
        let mut proxy_error: Option<ProxyError> = None;
        {
            let client = self.proxy_client(&config, headers).await?;
            for attempt in 0..3 {
                let started = self.now();
                match Self::get(&client, url).await {
                    Ok(response) => {
                        let used = Self::used_protocol(&client, &config);
                        if let Some(text) = has_page(&response) {
                            let reason = match &primary_error {
                                Some(primary) => format!(
                                    "Успішно отримано через проксі після відмови прямого каналу ({primary})"
                                ),
                                None => "Сторінку графіка успішно отримано через проксі".into(),
                            };
                            self.record(
                                url,
                                Entry {
                                    channel: "proxy",
                                    proxy: Some((used, proxy_server.clone())),
                                    attempt: format!("{}/3", attempt + 1),
                                    status: "ok",
                                    duration_ms: self.since(started),
                                    reason,
                                    error: None,
                                },
                            );
                            return Ok(FetchResult::new(text));
                        }
                        proxy_error = Some(parse_error(
                            "Отримано заглушку захисту Incapsula через проксі",
                        ));
                    }
                    Err(e) if e.is_a("HTTPError") => proxy_error = Some(redacted(&config, e)),
                    Err(e) => return Err(e),
                }
                let used = Self::used_protocol(&client, &config);
                let reason = if attempt < 2 {
                    "Повторна спроба через проксі"
                } else {
                    "Запит через проксі не вдався"
                };
                self.record(
                    url,
                    Entry {
                        channel: "proxy",
                        proxy: Some((used, proxy_server.clone())),
                        attempt: format!("{}/3", attempt + 1),
                        status: if attempt < 2 { "retry" } else { "error" },
                        duration_ms: self.since(started),
                        reason: format!("{reason}{transition}"),
                        error: proxy_error.as_ref(),
                    },
                );
                if attempt < 2 {
                    self.sleep(HTTP_RETRY_DELAY * f64::from(attempt + 1)).await;
                }
            }
        }
        if let Some(error) = proxy_error.as_ref() {
            if let Some(hub) = get_active_proxyhub().filter(|h| h.is_active()) {
                if let Some(result) = self.fetch_via_proxyhub(url, headers, &hub, error).await? {
                    return Ok(result);
                }
            } else if !self.settings.get().provider_proxy_required
                && let Some(result) = self.fetch_via_pool(url, headers, &config, error).await?
            {
                return Ok(result);
            }
        }
        Err(proxy_error
            .or(primary_error)
            .unwrap_or_else(|| fetch_error("HTTP-запит через проксі не вдався")))
    }

    async fn fetch_via_proxyhub(
        &self,
        url: &str,
        headers: &HeaderList,
        hub: &Arc<ProxyHubClient>,
        proxy_error: &ProxyError,
    ) -> Result<Option<FetchResult>, ProxyError> {
        let cfg = hub.config();
        let max_attempts = cfg.max_retries.max(1);
        let scope = self.source_id(url);
        let target_host = proxy_rs::port::api::Url::parse(url)
            .map(|u| u.host)
            .unwrap_or_else(|_| scope.clone());
        let mut excluded: Vec<i64> = Vec::new();
        for idx in 0..max_attempts {
            let attempt = format!("ProxyHub #{}/{max_attempts}", idx + 1);
            let lease = match hub.acquire_sticky(&scope, &excluded, idx > 0).await {
                Ok(l) => l,
                Err(e) => {
                    self.record(
                        url,
                        Entry {
                            channel: "proxyhub",
                            proxy: None,
                            attempt,
                            status: "error",
                            duration_ms: 0.0,
                            reason: format!("Не вдалося отримати проксі з ProxyHub: {e}"),
                            error: None,
                        },
                    );
                    break;
                }
            };
            excluded.push(lease.id);
            let server = format!("{}:{}", lease.host, lease.port);
            let proto = lease.normalized_protocol();
            let counter = Arc::new(TrafficCounter::new());
            let started = self.now();
            let outcome: Result<(Option<FetchResult>, u16), ProxyError> = async {
                let verify = self.verify(false).await?;
                let mut endpoint = ProxyEndpoint::new(&lease.host, lease.port);
                endpoint.username = lease.username.clone().unwrap_or_default();
                endpoint.password = lease.password.clone().unwrap_or_default();
                endpoint.verify = verify;
                endpoint.network_backend = Some(Arc::new(CountingBackend::tcp(Arc::clone(&counter))));
                endpoint.connect_timeout = 12.0;
                endpoint.read_timeout = 30.0;
                endpoint.write_timeout = 20.0;
                let transport: Arc<dyn Transport> = match proto.as_str() {
                    "socks5" => Arc::new(Socks5hTransport::socks5h(endpoint)?),
                    "socks4" => {
                        endpoint.password.clear();
                        Arc::new(Socks4Transport::socks4(endpoint, None)?)
                    }
                    _ => Arc::new(HttpProxyTransport::plain(endpoint)?),
                };
                let t = Some(self.settings.get().request_timeout.max(20.0));
                let client = self.env.client(
                    transport,
                    Some(headers),
                    Timeouts {
                        connect: Some(12.0),
                        read: t,
                        write: Some(20.0),
                        pool: Some(12.0),
                    },
                    true,
                );
                let response = Self::get(&client, url).await?;
                let status = response.status;
                Ok((has_page(&response).map(FetchResult::new), status))
            }
            .await;
            let dur = self.since(started);
            let (sent, recv) = counter.take_snapshot();
            match outcome {
                Ok((Some(result), status)) => {
                    let mut rep = UsageReport::for_lease(&lease, true);
                    rep.latency_ms = Some(dur.max(0.0) as u64);
                    rep.bytes_sent = Some(sent);
                    rep.bytes_received = Some(recv);
                    rep.status_code = Some(status);
                    rep.target = Some(target_host.clone());
                    hub.enqueue_report(rep);
                    self.record(
                        url,
                        Entry {
                            channel: "proxyhub",
                            proxy: Some((proto, server)),
                            attempt,
                            status: "ok",
                            duration_ms: dur,
                            reason: format!(
                                "Успішно отримано через ProxyHub ({}; основний проксі: {proxy_error})",
                                lease.redacted_label()
                            ),
                            error: None,
                        },
                    );
                    return Ok(Some(result));
                }
                Ok((None, status)) => {
                    hub.invalidate_sticky(&scope, lease.id);
                    let err = parse_error("Отримано заглушку Incapsula через ProxyHub");
                    let mut rep = UsageReport::for_lease(&lease, false);
                    rep.latency_ms = Some(dur.max(0.0) as u64);
                    rep.bytes_sent = Some(sent);
                    rep.bytes_received = Some(recv);
                    rep.status_code = Some(status);
                    rep.error = Some(err.message.clone());
                    rep.target = Some(target_host.clone());
                    hub.enqueue_report(rep);
                    self.record(
                        url,
                        Entry {
                            channel: "proxyhub",
                            proxy: Some((proto, server)),
                            attempt,
                            status: if idx + 1 < max_attempts { "retry" } else { "error" },
                            duration_ms: dur,
                            reason: "ProxyHub-проксі отримав заглушку Incapsula".into(),
                            error: Some(&err),
                        },
                    );
                }
                Err(err) => {
                    hub.invalidate_sticky(&scope, lease.id);
                    let mut rep = UsageReport::for_lease(&lease, false);
                    rep.latency_ms = Some(dur.max(0.0) as u64);
                    rep.bytes_sent = Some(sent);
                    rep.bytes_received = Some(recv);
                    rep.error = Some(err.to_string());
                    rep.target = Some(target_host.clone());
                    hub.enqueue_report(rep);
                    self.record(
                        url,
                        Entry {
                            channel: "proxyhub",
                            proxy: Some((proto, server)),
                            attempt,
                            status: if idx + 1 < max_attempts { "retry" } else { "error" },
                            duration_ms: dur,
                            reason: "Запит через ProxyHub-проксі не вдався".into(),
                            error: Some(&err),
                        },
                    );
                }
            }
        }
        Ok(None)
    }

    /// The UA pool's part of `_fetch_via_proxy`: up to two of its best proxies other than the
    /// configured one, each rated with `report_usage`.
    async fn fetch_via_pool(
        &self,
        url: &str,
        headers: &HeaderList,
        config: &ProxyConfig,
        proxy_error: &ProxyError,
    ) -> Result<Option<FetchResult>, ProxyError> {
        let pool = self.env.pool.clone().unwrap_or_else(get_active_proxy_pool);
        let exclude = Exclude {
            host: Some(config.host.clone()),
            port: Some(config.port),
            username: Some(config.username.clone()),
            password: Some(config.password.clone()),
        };
        let timeouts = ConfigTimeouts(
            config.connect_timeout,
            config.read_timeout,
            config.write_timeout,
        );
        let candidates = pool.best_configs(2, &exclude, timeouts)?;
        let total = candidates.len();
        for (idx, (item, cfg)) in candidates.iter().enumerate() {
            let idx = idx + 1;
            let server = format!("{}:{}", cfg.host, cfg.port);
            let attempt = format!("UA-пул #{idx}/{total}");
            let started = self.now();
            let outcome: Result<Option<FetchResult>, ProxyError> = async {
                let client = self.proxy_client(cfg, headers).await?;
                let response = Self::get(&client, url).await?;
                let used = Self::used_protocol(&client, cfg);
                let dur = self.since(started);
                let Some(text) = has_page(&response) else {
                    return Ok(None);
                };
                pool.report_usage(&cfg.host, cfg.port, true, Some(dur), Some(&used), None)?;
                self.record(url, Entry {
                    channel: "proxy",
                    proxy: Some((used, server.clone())),
                    attempt: attempt.clone(),
                    status: "ok",
                    duration_ms: dur,
                    reason: format!(
                        "Успішно отримано через резервний UA-проксі з пулу (рейтинг {}, основний проксі недоступний: {proxy_error})",
                        score_text(item)
                    ),
                    error: None,
                });
                Ok(Some(FetchResult::new(text)))
            }
            .await;
            let pool_err = match outcome {
                Ok(Some(result)) => return Ok(Some(result)),
                Ok(None) => {
                    parse_error("Отримано заглушку захисту Incapsula через UA-проксі з пулу")
                }
                Err(e) => redacted(cfg, e),
            };
            let dur = self.since(started);
            pool.report_usage(
                &cfg.host,
                cfg.port,
                false,
                Some(dur),
                None,
                Some(&UsageError::Exception(pool_err.message.clone())),
            )?;
            self.record(
                url,
                Entry {
                    channel: "proxy",
                    proxy: Some((cfg.proxy_type.clone(), server)),
                    attempt,
                    status: if idx < total { "retry" } else { "error" },
                    duration_ms: dur,
                    reason: format!(
                        "Резервний UA-проксі з пулу (рейтинг {}) не впорався",
                        score_text(item)
                    ),
                    error: Some(&pool_err),
                },
            );
        }
        Ok(None)
    }
}

impl Fetcher for HttpFetcher {
    fn name(&self) -> String {
        Self::NAME.to_string()
    }

    fn fetch<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<FetchResult, ProxyError>> {
        Box::pin(HttpFetcher::fetch(self, url))
    }

    fn aclose(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn settings(&self) -> Option<Arc<Settings>> {
        Some(self.settings.get())
    }

    fn set_settings(&self, settings: Arc<Settings>) {
        self.settings.set(settings);
    }
}
