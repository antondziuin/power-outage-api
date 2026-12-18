//! `OeOutageFetcher`: the OE_OUTAGE_DATA JSON over httpx, two attempts within one time budget.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use config_rs::port::api::Settings;
use fetchers_rs::port::api::{
    BoxFuture, FetchEnv, FetchResult, Fetcher, ProxyError, SettingsCell, is_fetch_error,
};
use http_client_rs::port::api::{
    ProviderHttpOptions, VerifyArg, prepare_ssl_context_on, provider_http_options, verify_of,
};
use logs_rs::port::api::ProviderRequest;
use proxy_rs::port::api::{HeaderList, ProxyClient, Timeouts, Transport, Verify};

use super::MAX_RESPONSE_BYTES;

/// The `User-Agent` without `DTEK_USER_AGENT`.
pub const DEFAULT_USER_AGENT: &str = "dtek-data-api/1.0";
const CHUNK: usize = 65536;
const RETRY_DELAY: f64 = 0.25;

/// `FetchError(message)` (a `RuntimeError`).
pub fn fetch_error(message: impl Into<String>) -> ProxyError {
    ProxyError::new("FetchError", message)
}

/// The exceptions `fetch` turns into its `FetchError`: httpx's `HTTPError`, `TimeoutError`,
/// `ValueError` (with `UnicodeError` and `JSONDecodeError`), `RecursionError` (JSON nested past
/// the decoder's limit), `FetchError`.
fn caught(error: &ProxyError) -> bool {
    error.is_a("HTTPError")
        || error.is_a("ValueError")
        || error.class == "TimeoutError"
        || error.class == "RecursionError"
        || is_fetch_error(error)
}

/// C recursion levels a task the asyncio event loop runs has used where `fetch` calls
/// `json.loads` (CPython 3.13, measured with the twin under `asyncio.run`: 2994 nested arrays
/// decode there, 2998 from plain Python code).
const TASK_LEVELS: usize = 4;

/// `json.loads(text)` inside `fetch`: [`super::loads`], except that the decoder meets
/// CPython's recursion limit [`TASK_LEVELS`] containers earlier. The text decoded after that
/// many unclosed `[` reaches every point at that much more depth, so it fails with a
/// `RecursionError` exactly where the lower limit does (those texts name no position); any other
/// outcome is the text's own.
fn loads_in_task(text: &str) -> Result<(), py_value::PyError> {
    let mut open = 0usize;
    let mut digit_run = 0usize;
    let mut long_int = false;
    for b in text.bytes() {
        if matches!(b, b'[' | b'{') {
            open += 1;
            digit_run = 0;
        } else if b.is_ascii_digit() {
            digit_run += 1;
            if digit_run > 4300 {
                long_int = true;
            }
        } else {
            digit_run = 0;
        }
    }
    if open + 2 * TASK_LEVELS >= 2998 {
        if let Err(e) = super::loads(&format!("{}{text}", "[".repeat(TASK_LEVELS)))
            && e.class == "RecursionError"
        {
            return Err(e);
        }
        return super::loads(text).map(drop);
    }
    // Zero-allocation syntax validation fast path; fall back to `super::loads` on long integer
    // literals (>4300 digits) or errors so Python-specific limits and messages match verbatim.
    if !long_int && serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok() {
        return Ok(());
    }
    super::loads(text).map(drop)
}

/// The `UnicodeEncodeError` httpx raises for a header value that is not ASCII.
fn ascii_error(value: &str) -> Option<ProxyError> {
    let chars: Vec<char> = value.chars().collect();
    let start = chars.iter().position(|c| !c.is_ascii())?;
    let end = start + chars[start..].iter().take_while(|c| !c.is_ascii()).count();
    let code = u32::from(chars[start]);
    let (tag, width) =
        [('x', 2), ('u', 4), ('U', 8)][usize::from(code > 0xff) + usize::from(code > 0xffff)];
    let what = match end - start {
        1 => format!("character '\\{tag}{code:0width$x}' in position {start}"),
        _ => format!("characters in position {start}-{}", end - 1),
    };
    let message = format!("'ascii' codec can't encode {what}: ordinal not in range(128)");
    Some(ProxyError::new("UnicodeEncodeError", message))
}

/// `async with asyncio.timeout(budget)`: `TimeoutError` once the budget is spent. The deadline
/// is checked before the operation is polled, so when the budget and a timeout inside the
/// operation (httpx's read timeout, started later) expire in the same timer tick, the budget wins,
/// as asyncio runs the earlier timer callback first.
async fn within<T>(
    budget: std::time::Duration,
    operation: impl std::future::Future<Output = Result<T, ProxyError>>,
) -> Result<T, ProxyError> {
    let mut deadline = std::pin::pin!(tokio::time::sleep(budget));
    let mut operation = std::pin::pin!(operation);
    std::future::poll_fn(|cx| {
        if deadline.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(Err(ProxyError::new("TimeoutError", "")));
        }
        operation.as_mut().poll(cx)
    })
    .await
}

/// How one attempt ended without a page: retried when it is the first attempt.
struct Failed {
    error: ProxyError,
    retry: bool,
}

impl From<ProxyError> for Failed {
    fn from(error: ProxyError) -> Self {
        let retry = error.is_a("TransportError");
        Failed { error, retry }
    }
}

#[derive(Clone)]
struct CachedJson {
    url: String,
    etag: String,
    body: String,
}

/// `OeOutageFetcher(settings, transport=...)`.
pub struct OeOutageFetcher {
    pub settings: SettingsCell,
    /// An explicit httpx transport (the tests' `MockTransport`).
    pub transport: Option<Arc<dyn Transport>>,
    pub env: FetchEnv,
    /// Cached `ETag` + decoded body for live HTTP polling (`transport.is_none()` only).
    etag_cache: Mutex<Option<CachedJson>>,
}

impl OeOutageFetcher {
    pub const NAME: &'static str = "http";

    /// With the process's [`FetchEnv`] and no explicit transport.
    pub fn new(settings: Arc<Settings>) -> Self {
        Self::with_env(settings, None, FetchEnv::default())
    }

    pub fn with_env(
        settings: Arc<Settings>,
        transport: Option<Arc<dyn Transport>>,
        env: FetchEnv,
    ) -> Self {
        OeOutageFetcher {
            settings: SettingsCell::new(settings),
            transport,
            env,
            etag_cache: Mutex::new(None),
        }
    }

    /// `await fetcher.fetch(url)`: the JSON text (a BOM removed). A bad timeout setting, an error
    /// of the provider route and exceptions outside the caught ones (`InvalidURL`, an `OSError`
    /// of the certificate files) are raised as they are; the rest are logged
    /// and become `FetchError`.
    pub async fn fetch(&self, url: &str) -> Result<FetchResult, ProxyError> {
        let limit = self.settings.get().request_timeout;
        // `min(timeout, 20.0)` keeps a NaN.
        let timeout = if 20.0 < limit { 20.0 } else { limit };
        if !timeout.is_finite() || timeout <= 0.0 {
            return Err(ProxyError::value(
                "request_timeout має бути додатним скінченним числом",
            ));
        }
        let source_id = sources_rs::port::api::builtin_sources()
            .into_iter()
            .find(|s| s.url == url)
            .map_or_else(|| "oe-outage".to_string(), |s| s.id);
        let feed = if source_id.starts_with("eos-") {
            "eos_ua"
        } else {
            "OE_OUTAGE_DATA"
        };
        let agent = self.settings.get().user_agent.clone();
        let agent = if agent.is_empty() {
            DEFAULT_USER_AGENT
        } else {
            &agent
        };
        let headers: HeaderList = vec![
            ("Accept".into(), "application/json".into()),
            ("User-Agent".into(), agent.into()),
        ];
        let options =
            provider_http_options(Some(&*self.settings.get()), self.transport.clone(), true)?;
        let (channel, proxy_protocol, proxy_server) = match &options {
            ProviderHttpOptions::Proxy { url, .. } => {
                let mut url = url.clone();
                url.userinfo.clear();
                ("proxy", Some("http".to_string()), Some(url.to_string()))
            }
            _ => ("direct", None, None),
        };
        let started = (self.env.perf_counter)();
        let attempt = AtomicUsize::new(0);
        let budget = std::time::Duration::from_secs_f64(timeout);
        let outcome = within(budget, self.attempts(url, &options, &headers, &attempt)).await;
        if let Err(error) = &outcome
            && !caught(error)
        {
            return outcome.map(FetchResult::new);
        }
        (self.env.record)(ProviderRequest {
            source_id,
            operation: "schedule".into(),
            transport: "http".into(),
            channel: channel.into(),
            status: if outcome.is_ok() { "ok" } else { "error" }.into(),
            target: url.into(),
            attempt: Some(format!("{}/2", attempt.load(Ordering::SeqCst) + 1)),
            duration_ms: Some(((self.env.perf_counter)() - started) * 1000.0),
            proxy_protocol,
            proxy_server,
            reason: Some(match outcome {
                Ok(_) => format!("JSON графіка {feed} отримано"),
                Err(_) => format!("Не вдалося отримати JSON графіка {feed}"),
            }),
            error: outcome.as_ref().err().map(ProxyError::to_request_error),
            ..ProviderRequest::default()
        });
        outcome.map(FetchResult::new).map_err(|error| {
            fetch_error(format!(
                "{feed}: не вдалося завантажити графік ({})",
                error.message
            ))
        })
    }

    /// The body of `async with asyncio.timeout(timeout)`: the TLS context, the client and the
    /// two attempts. `attempt` follows the loop variable.
    async fn attempts(
        &self,
        url: &str,
        options: &ProviderHttpOptions,
        headers: &HeaderList,
        attempt: &AtomicUsize,
    ) -> Result<String, ProxyError> {
        let verify = match options {
            ProviderHttpOptions::Transport { .. } => Verify::Default,
            ProviderHttpOptions::Direct { trust_env } => self.verify(*trust_env).await?,
            ProviderHttpOptions::Proxy { .. } => self.verify(false).await?,
        };
        if let Some(error) = headers.iter().find_map(|(_, v)| ascii_error(v)) {
            return Err(error);
        }
        let transport = options.transport(verify)?;
        let t = Some(self.timeout());
        let timeouts = Timeouts {
            connect: t,
            read: t,
            write: t,
            pool: t,
        };
        let cached = if self.transport.is_none() {
            self.etag_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .filter(|c| c.url == url)
                .cloned()
        } else {
            None
        };
        let mut req_headers = headers.clone();
        if let Some(ref c) = cached {
            req_headers.push(("If-None-Match".into(), c.etag.clone()));
        }
        let client = self
            .env
            .client(transport, Some(&req_headers), timeouts, false);
        for n in 0..2 {
            attempt.store(n, Ordering::SeqCst);
            match Self::once(&client, url, cached.as_ref()).await {
                Ok((text, new_etag)) => {
                    if self.transport.is_none()
                        && let Some(etag) = new_etag
                    {
                        *self.etag_cache.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(CachedJson {
                                url: url.to_string(),
                                etag,
                                body: text.clone(),
                            });
                    }
                    return Ok(text);
                }
                Err(Failed { error, retry }) if n > 0 || !retry => return Err(error),
                Err(_) => {}
            }
            (self.env.sleep)(RETRY_DELAY).await;
        }
        Err(fetch_error("OE_OUTAGE_DATA: не вдалося завантажити графік"))
    }

    fn timeout(&self) -> f64 {
        let limit = self.settings.get().request_timeout;
        if 20.0 < limit { 20.0 } else { limit }
    }

    async fn verify(&self, trust_env: bool) -> Result<Verify, ProxyError> {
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

    /// One attempt: the streamed body within `MAX_RESPONSE_BYTES`, decoded as `utf-8-sig` and
    /// checked to be JSON. Supports HTTP `304 Not Modified` when `cached` is provided.
    async fn once(
        client: &ProxyClient,
        url: &str,
        cached: Option<&CachedJson>,
    ) -> Result<(String, Option<String>), Failed> {
        let mut response = client.stream("GET", url, None, None).await?;
        if response.status == 304
            && let Some(hit) = cached
        {
            while response.next_bytes(Some(CHUNK)).await?.is_some() {}
            return Ok((hit.body.clone(), None));
        }
        if let Err(error) = response.raise_for_status() {
            let retry = response.status == 429 || response.status >= 500;
            return Err(Failed { error, retry });
        }
        let etag = response
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("etag"))
            .map(|(_, v)| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let mut data = Vec::new();
        while let Some(chunk) = response.next_bytes(Some(CHUNK)).await? {
            if data.len() + chunk.len() > MAX_RESPONSE_BYTES {
                let error = fetch_error("OE_OUTAGE_DATA: JSON перевищує дозволений розмір");
                return Err(Failed {
                    error,
                    retry: false,
                });
            }
            data.extend(chunk);
        }
        drop(response);
        let fail = |class: &str, message: String| Failed {
            error: ProxyError::new(class, message),
            retry: false,
        };
        let body = data.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(&data);
        let text = py_io::decode_utf8(body).map_err(|e| fail(e.class, e.message))?;
        loads_in_task(text).map_err(|e| fail(e.class, e.message))?;
        Ok((text.to_string(), etag))
    }
}

impl Fetcher for OeOutageFetcher {
    fn name(&self) -> String {
        Self::NAME.to_string()
    }

    fn fetch<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<FetchResult, ProxyError>> {
        Box::pin(OeOutageFetcher::fetch(self, url))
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
