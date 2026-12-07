//! `MykolaivFetcher`: the five endpoints of the open API at once, directly (or through the
//! mandatory proxy), then through the configured proxy, then through two proxies of the UA pool.

use std::sync::Arc;

use fetchers_rs::port::api::{
    FetchEnv, FetchResult, Fetcher, Settings, SettingsCell, fetch_error, is_fetch_error,
};
use http_client_rs::port::api::{
    ProviderHttpOptions, VerifyArg, prepare_ssl_context_on, provider_http_options, verify_of,
};
use indexmap::IndexMap;
use logs_rs::port::api::{ProviderRequest, infer_source_id};
use proxy_pool_rs::port::api::{ConfigTimeouts, Exclude, UsageError, get_active_proxy_pool};
use proxy_rs::port::api::{
    AutoProxyTransport, BoxFuture, ClientOptions, DirectTransport, HeaderList, PROXY_RETRIES,
    ProxyClient, ProxyConfig, ProxyError, Timeouts, Transport, Verify, create_proxy_client,
};
use py_net::urlsplit::{UrlError, urlsplit};
use py_value::{PyInt, PyValue};

use super::{DateTime, ENDPOINTS};

/// `datetime.now(timezone.utc)`.
pub type NowFn = Arc<dyn Fn() -> jiff::Timestamp + Send + Sync>;

/// Where the fetcher reads its clocks, records provider requests and logs (`dtek.mykolaiv`,
/// levels `"WARNING"`), and what its proxy clients use (fetchers-rs's [`FetchEnv`]: the proxy
/// transports' hooks and network backend, the UA pool, the environment of
/// `prepare_ssl_context`; its `sleep` is not used). [`MykolaivEnv::default`] is the process's.
#[derive(Clone)]
pub struct MykolaivEnv {
    pub fetch: FetchEnv,
    pub now: NowFn,
}

impl Default for MykolaivEnv {
    fn default() -> Self {
        let fetch = FetchEnv {
            log: Arc::new(|level: &str, message: String| match level {
                "WARNING" => log::warn!(target: "dtek.mykolaiv", "{message}"),
                _ => log::debug!(target: "dtek.mykolaiv", "{message}"),
            }),
            ..FetchEnv::default()
        };
        MykolaivEnv {
            fetch,
            now: Arc::new(jiff::Timestamp::now),
        }
    }
}

const USES_RELATIVE: &str = " ftp http gopher nntp imap wais file https shttp mms prospero rtsp \
                             rtsps rtspu sftp svn svn+ssh ws wss";
const USES_NETLOC: &str = " ftp http gopher nntp telnet imap wais file mms https shttp snews \
                           prospero rtsp rtsps rtspu rsync svn svn+ssh sftp nfs git git+ssh ws \
                           wss itms-services";

fn listed(list: &str, scheme: &str) -> bool {
    scheme.is_empty() || list.split_whitespace().any(|s| s == scheme)
}

/// `urllib.parse.urljoin(base, path)` for an absolute path without dots, `;`, `?` or `#` (the
/// endpoints): the base's scheme and netloc with that path; the `ValueError` of `urlsplit`.
pub fn urljoin(base: &str, path: &str) -> Result<String, UrlError> {
    if base.is_empty() {
        return Ok(path.to_string());
    }
    let base = urlsplit(base)?;
    let scheme = base.scheme.as_str();
    if !listed(USES_RELATIVE, scheme) {
        return Ok(path.to_string());
    }
    let netloc = if listed(USES_NETLOC, scheme) {
        base.netloc.as_str()
    } else {
        ""
    };
    let mut url = match (netloc.is_empty(), listed(USES_NETLOC, scheme)) {
        (false, _) => format!("//{netloc}{path}"),
        (true, true) if !scheme.is_empty() => format!("//{path}"),
        _ => path.to_string(),
    };
    if !scheme.is_empty() {
        url = format!("{scheme}:{url}");
    }
    Ok(url)
}

/// `json.dumps(value, ensure_ascii=False)`: `", "` and `": "` separators, Python float text,
/// `NaN` and `Infinity`.
pub fn json_dumps(value: &PyValue) -> String {
    let mut out = String::new();
    dump(value, &mut out);
    out
}

fn dump_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if c < ' ' => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
}

const MAX_ENDPOINT_BYTES: usize = 8 * 1024 * 1024;

enum DumpPiece<'a> {
    Value(&'a PyValue),
    Key(&'a str, bool),
    Sep(&'static str),
    Close(char),
}

fn dump(root: &PyValue, out: &mut String) {
    let mut todo = vec![DumpPiece::Value(root)];
    while let Some(piece) = todo.pop() {
        match piece {
            DumpPiece::Key(key, first) => {
                if !first {
                    out.push_str(", ");
                }
                dump_str(key, out);
                out.push_str(": ");
            }
            DumpPiece::Sep(sep) => out.push_str(sep),
            DumpPiece::Close(c) => out.push(c),
            DumpPiece::Value(value) => match value {
                PyValue::List(items) => {
                    out.push('[');
                    todo.push(DumpPiece::Close(']'));
                    for (i, item) in items.iter().enumerate().rev() {
                        todo.push(DumpPiece::Value(item));
                        if i > 0 {
                            todo.push(DumpPiece::Sep(", "));
                        }
                    }
                }
                PyValue::Dict(map) => {
                    out.push('{');
                    todo.push(DumpPiece::Close('}'));
                    for (i, (key, item)) in map.iter().enumerate().rev() {
                        todo.push(DumpPiece::Value(item));
                        todo.push(DumpPiece::Key(key, i == 0));
                    }
                }
                PyValue::Str(s) => dump_str(s, out),
                PyValue::Int(PyInt::Small(i)) => out.push_str(&i.to_string()),
                PyValue::Int(PyInt::Big(digits)) => out.push_str(digits),
                PyValue::Float(x) => out.push_str(&py_codecs::json::json_float(*x)),
                PyValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
                PyValue::Null => out.push_str("null"),
            },
        }
    }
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

fn score_text(item: &proxy_pool_rs::port::api::Entry) -> String {
    item.get("score")
        .map_or_else(|| "None".to_string(), |v| v.py_str())
}

/// `getattr(client._transport, "last_protocol", None) or config.proxy_type`.
fn used_protocol(client: &ProxyClient, config: &ProxyConfig) -> String {
    client
        .transport
        .last_protocol()
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| config.proxy_type.clone())
}

/// The `get(path)` of `_fetch_with_client`: one endpoint's JSON array; an httpx error or a
/// `ValueError` (the URL, the JSON, not an array) as `FetchError`, anything else as it is.
async fn get(client: &ProxyClient, url: &str, path: &str) -> Result<PyValue, ProxyError> {
    let outcome = async {
        let target = urljoin(url, path).map_err(|e| ProxyError::value(e.message))?;
        let response = client.get(&target).await?;
        response.raise_for_status()?;
        let data = py_codecs::json::loads_bytes(&response.content)
            .map_err(|e| ProxyError::new(e.class, e.message))?;
        match data {
            PyValue::List(_) => Ok(data),
            _ => Err(ProxyError::value("очікується JSON-масив")),
        }
    }
    .await;
    outcome.map_err(|e| match e.is_a("HTTPError") || e.is_a("ValueError") {
        true => fetch_error(format!("Миколаївобленерго {path}: {e}")),
        false => e,
    })
}

/// `MykolaivFetcher(settings, transport=transport)` (`name = "http"`).
pub struct MykolaivFetcher {
    pub settings: SettingsCell,
    /// An explicit transport (tests): kept as it is, with `verify=True` and no proxy fallback.
    pub transport: Option<Arc<dyn Transport>>,
    pub env: MykolaivEnv,
}

impl MykolaivFetcher {
    pub const NAME: &'static str = "http";

    /// With [`MykolaivEnv::default`] and no transport.
    pub fn new(settings: Arc<Settings>) -> Self {
        Self::with_env(settings, None, MykolaivEnv::default())
    }

    pub fn with_env(
        settings: Arc<Settings>,
        transport: Option<Arc<dyn Transport>>,
        env: MykolaivEnv,
    ) -> Self {
        MykolaivFetcher {
            settings: SettingsCell::new(settings),
            transport,
            env,
        }
    }

    fn now(&self) -> f64 {
        (self.env.fetch.perf_counter)()
    }

    fn since(&self, started: f64) -> f64 {
        (self.now() - started) * 1000.0
    }

    fn record(&self, url: &str, source_id: &str, entry: Entry<'_>) {
        let (proxy_protocol, proxy_server) = entry.proxy.unzip();
        (self.env.fetch.record)(ProviderRequest {
            source_id: source_id.into(),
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

    /// `await prepare_ssl_context(trust_env=trust_env)` as proxy-rs's `verify`.
    async fn verify(&self, trust_env: bool) -> Result<Verify, ProxyError> {
        let (env, pool) = (self.env.fetch.ssl_env.clone(), &self.env.fetch.blocking);
        let ctx = prepare_ssl_context_on(pool, VerifyArg::Bool(true), None, trust_env, env)
            .await
            .map_err(|e| ProxyError::new(e.class, e.message))?;
        Ok(verify_of(&ctx))
    }

    /// `create_proxy_client(config, verify=..., headers=headers, follow_redirects=True)`.
    fn proxy_client(
        &self,
        config: &ProxyConfig,
        headers: &HeaderList,
        verify: Verify,
    ) -> Result<ProxyClient, ProxyError> {
        let env = &self.env.fetch;
        let transport = AutoProxyTransport::with_backend(
            config.clone(),
            verify.clone(),
            PROXY_RETRIES,
            None,
            env.network_backend.clone(),
            env.proxy_hooks.clone(),
        )?;
        create_proxy_client(
            config,
            ClientOptions {
                headers: Some(headers.clone()),
                follow_redirects: true,
                verify,
                transport: Some(Arc::new(transport)),
                retries: PROXY_RETRIES,
                retry_delay: None,
            },
        )
        .map(|c| c.with_max_response_bytes(MAX_ENDPOINT_BYTES))
    }

    /// `_fetch_with_client(client, url)`: every endpoint at once; the first failure in endpoint
    /// order once all have finished, else the payload with `fetched_at` as JSON text.
    async fn fetch_with_client(
        &self,
        client: &ProxyClient,
        url: &str,
    ) -> Result<FetchResult, ProxyError> {
        let [a, b, c, d, e] = ENDPOINTS.map(|(_, path)| path);
        let (a, b, c, d, e) = tokio::join!(
            get(client, url, a),
            get(client, url, b),
            get(client, url, c),
            get(client, url, d),
            get(client, url, e),
        );
        let mut payload = IndexMap::new();
        for ((key, _), result) in ENDPOINTS.iter().zip([a, b, c, d, e]) {
            payload.insert(key.to_string(), result?);
        }
        let now =
            DateTime::now((self.env.now)()).map_err(|e| ProxyError::new(e.class, e.message))?;
        payload.insert("fetched_at".into(), PyValue::Str(now.iso()));
        Ok(FetchResult::new(json_dumps(&PyValue::Dict(payload))))
    }

    /// `await fetcher.fetch(url)` ([`super::DEFAULT_URL`] is the original's default).
    pub async fn fetch(&self, url: &str) -> Result<FetchResult, ProxyError> {
        let mut headers: HeaderList = vec![("Accept".into(), "application/json".into())];
        if !self.settings.get().user_agent.is_empty() {
            headers.push(("User-Agent".into(), self.settings.get().user_agent.clone()));
        }
        let source_id = infer_source_id(&[url], "mykolaiv");
        let options =
            provider_http_options(Some(&*self.settings.get()), self.transport.clone(), true)?;
        let required = match &options {
            ProviderHttpOptions::Proxy { url, .. } => {
                let mut url = url.clone();
                url.userinfo.clear();
                Some(("http".to_string(), url.to_string()))
            }
            _ => None,
        };
        let can_proxy =
            required.is_none() && self.transport.is_none() && self.settings.get().proxy_enabled;
        let channel = if required.is_some() {
            "proxy"
        } else {
            "direct"
        };
        let attempt = if can_proxy { "1/2" } else { "1/1" };
        let started = self.now();
        let direct = async {
            let verify = match &options {
                ProviderHttpOptions::Transport { .. } => Verify::Default,
                ProviderHttpOptions::Direct { trust_env } => self.verify(*trust_env).await?,
                ProviderHttpOptions::Proxy { .. } => self.verify(false).await?,
            };
            // `httpx.AsyncClient(headers=headers)` encodes them as ASCII first; the
            // `UnicodeEncodeError` is no `FetchError`: no entry, no fallback.
            if let Some(message) = py_httpx::request_header_error(&headers) {
                return Err(ProxyError::new("UnicodeEncodeError", message));
            }
            let transport: Arc<dyn Transport> = match (&options, &self.env.fetch.network_backend) {
                (ProviderHttpOptions::Direct { .. }, Some(backend)) => {
                    Arc::new(DirectTransport::with_backend(verify, backend.clone()))
                }
                _ => options.transport(verify)?,
            };
            let t = Some(self.settings.get().request_timeout);
            let (connect, read, write, pool) = (t, t, t, t);
            let timeout = Timeouts {
                connect,
                read,
                write,
                pool,
            };
            let fetch = &self.env.fetch;
            let client = fetch
                .client(transport, Some(&headers), timeout, true)
                .with_max_response_bytes(MAX_ENDPOINT_BYTES);
            self.fetch_with_client(&client, url).await
        }
        .await;
        let primary = match direct {
            Ok(result) => {
                let entry = Entry {
                    channel,
                    proxy: required,
                    attempt: attempt.into(),
                    status: "ok",
                    duration_ms: self.since(started),
                    reason: "Дані всіх 5 ендпоінтів Миколаївобленерго успішно отримано".into(),
                    error: None,
                };
                self.record(url, &source_id, entry);
                return Ok(result);
            }
            Err(e) if is_fetch_error(&e) => e,
            Err(e) => return Err(e),
        };
        let reason = match can_proxy {
            true => "Основний HTTP-канал Миколаївобленерго не впорався — повтор через проксі",
            false => "Запит до API Миколаївобленерго не вдався",
        };
        let entry = Entry {
            channel,
            proxy: required,
            attempt: attempt.into(),
            status: if can_proxy { "retry" } else { "error" },
            duration_ms: self.since(started),
            reason: reason.into(),
            error: Some(&primary),
        };
        self.record(url, &source_id, entry);
        if !can_proxy {
            return Err(primary);
        }
        self.fetch_via_proxy(url, &source_id, &headers, &primary)
            .await
    }

    /// The fallback after a failed direct request: the configured proxy, then up to two
    /// proxies of the UA pool other than it; the configured proxy's error when all fail.
    async fn fetch_via_proxy(
        &self,
        url: &str,
        source_id: &str,
        headers: &HeaderList,
        primary: &ProxyError,
    ) -> Result<FetchResult, ProxyError> {
        let config = ProxyConfig::from_settings(&self.settings.get())?;
        let proxy_server = format!("{}:{}", config.host, config.port);
        (self.env.fetch.log)(
            "WARNING",
            format!(
                "Основний канал Миколаївобленерго не впорався ({primary}), повторний запит через проксі {}:{}",
                config.host, config.port
            ),
        );
        let proxy_started = self.now();
        let verify = self.verify(false).await?;
        let client = self.proxy_client(&config, headers, verify)?;
        let proxy_exc = match self.fetch_with_client(&client, url).await {
            Ok(result) => {
                let entry = Entry {
                    channel: "proxy",
                    proxy: Some((used_protocol(&client, &config), proxy_server)),
                    attempt: "2/2".into(),
                    status: "ok",
                    duration_ms: self.since(proxy_started),
                    reason: format!(
                        "Дані Миколаївобленерго отримано через проксі (причина переходу: {primary})"
                    ),
                    error: None,
                };
                self.record(url, source_id, entry);
                return Ok(result);
            }
            Err(mut e) => {
                e.message = config.redact_text(&e.message);
                e
            }
        };
        let entry = Entry {
            channel: "proxy",
            proxy: Some((used_protocol(&client, &config), proxy_server)),
            attempt: "2/2".into(),
            status: "error",
            duration_ms: self.since(proxy_started),
            reason: format!(
                "Запит через проксі до Миколаївобленерго не вдався (первинна помилка: {primary})"
            ),
            error: Some(&proxy_exc),
        };
        self.record(url, source_id, entry);
        let pool = self
            .env
            .fetch
            .pool
            .clone()
            .unwrap_or_else(get_active_proxy_pool);
        let exclude = Exclude {
            host: Some(config.host.clone()),
            port: Some(config.port),
            ..Exclude::default()
        };
        let candidates = pool.best_configs(2, &exclude, ConfigTimeouts::default())?;
        for (idx, (item, cfg)) in candidates.iter().enumerate() {
            let attempt = format!("UA-пул #{}", idx + 1);
            let started = self.now();
            let server = format!("{}:{}", cfg.host, cfg.port);
            let outcome: Result<FetchResult, ProxyError> = async {
                let verify = self.verify(false).await?;
                let client = self.proxy_client(cfg, headers, verify)?;
                let result = self.fetch_with_client(&client, url).await?;
                let proto = used_protocol(&client, cfg);
                let dur = self.since(started);
                pool.report_usage(&cfg.host, cfg.port, true, Some(dur), Some(&proto), None)?;
                let entry = Entry {
                    channel: "proxy",
                    proxy: Some((proto, server.clone())),
                    attempt: attempt.clone(),
                    status: "ok",
                    duration_ms: dur,
                    reason: format!(
                        "Дані Миколаївобленерго отримано через UA-проксі з пулу (рейтинг {})",
                        score_text(item)
                    ),
                    error: None,
                };
                self.record(url, source_id, entry);
                Ok(result)
            }
            .await;
            let pool_err = match outcome {
                Ok(result) => return Ok(result),
                Err(mut e) => {
                    e.message = cfg.redact_text(&e.message);
                    e
                }
            };
            let dur = self.since(started);
            let usage = UsageError::Exception(pool_err.message.clone());
            pool.report_usage(&cfg.host, cfg.port, false, Some(dur), None, Some(&usage))?;
            let entry = Entry {
                channel: "proxy",
                proxy: Some((cfg.proxy_type.clone(), server)),
                attempt,
                status: "error",
                duration_ms: dur,
                reason: format!(
                    "Резервний UA-проксі з пулу (рейтинг {}) не впорався",
                    score_text(item)
                ),
                error: Some(&pool_err),
            };
            self.record(url, source_id, entry);
        }
        Err(proxy_exc)
    }
}

impl Fetcher for MykolaivFetcher {
    fn name(&self) -> String {
        Self::NAME.to_string()
    }

    fn fetch<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<FetchResult, ProxyError>> {
        Box::pin(MykolaivFetcher::fetch(self, url))
    }

    /// `aclose()` does nothing.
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
