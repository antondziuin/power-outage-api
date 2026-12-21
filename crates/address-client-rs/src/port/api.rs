//! `DtekAddressClient`: the DTEK address API (`getHomeNum`) through a browser session of its own,
//! serialized behind the client's lock, with the original's proxy fallback, protection-stub
//! handling, session invalidation and idle parking.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime};

use config_rs::port::api::Settings;
use fetchers_rs::port::api::{
    BoxFuture, LogFn, PerfCounter, ProxyError, SettingsCell, bounded, fetch_error, is_fetch_error,
    operation_timeout,
};
use logs_rs::port::api::{ProviderRequest, RequestError, infer_source_id};
use proxy_pool_rs::port::api::{ConfigTimeouts, Exclude, get_active_proxy_pool};
use proxy_rs::port::api::{ProxyConfig, RecordFn};
use py_value::{PyInt, PyValue};
use serde_json::{Value, json};
use tokio::sync::Mutex;

mod browser;
mod scripts;

pub use browser::cdp_error;
pub use scripts::{ADDRESS_READY_JS, CONTEXT_JS, LOOKUP_JS, LOOKUP_STATE_JS};

const BAD_LIST: &str = "Постачальник повернув некоректний перелік вулиць";
const BAD_DICT: &str = "Постачальник повернув некоректний довідник населених пунктів і вулиць";
const NO_CATALOG: &str = "Постачальник не надав довідник адрес";
const UNREADABLE: &str = "Не вдалося прочитати дані адресного сервісу постачальника";
const NOT_LOADED: &str = "Не вдалося завантажити адресний сервіс постачальника. Можливо, сайт вимагає перевірку CAPTCHA або тимчасово недоступний.";
const CATALOG_FAILED: &str = "Не вдалося отримати довідник адрес постачальника";
const LOOKUP_FAILED: &str = "Не вдалося отримати дані будинків від постачальника";
const STUB_TEXT: &str = "Захисна заглушка у відповіді getHomeNum";
const STUB_CODE: &str = "PROTECTION_STUB";
const MARKERS: [&str; 8] = [
    "captcha",
    "incapsula",
    "imperva",
    "access denied",
    "verify you are human",
    "перевірка захисту",
    "перевірку захисту",
    "перевірка безпеки",
];

/// `_catalog(streets)`: the street catalogue as a dict of settlement -> streets (`{"": list}`
/// for Kyiv's plain list); `None` is a missing catalogue.
pub fn catalog_of(streets: Option<&PyValue>) -> Result<PyValue, ProxyError> {
    let is_str = |v: &PyValue| matches!(v, PyValue::Str(_));
    match streets {
        Some(PyValue::List(items)) if items.iter().all(is_str) => Ok(PyValue::Dict(
            [(String::new(), PyValue::List(items.clone()))].into(),
        )),
        Some(PyValue::List(_)) => Err(fetch_error(BAD_LIST)),
        Some(PyValue::Dict(map)) => {
            let good = map
                .values()
                .all(|v| matches!(v, PyValue::List(items) if items.iter().all(is_str)));
            match good {
                true => Ok(PyValue::Dict(map.clone())),
                false => Err(fetch_error(BAD_DICT)),
            }
        }
        _ => Err(fetch_error(NO_CATALOG)),
    }
}

/// `_catalog_kind(context)`: `"list"` (Kyiv) or `"dict"` (settlements) from the light page
/// context, or from a full one's catalogue.
pub fn catalog_kind(context: &PyValue) -> Result<&'static str, ProxyError> {
    let PyValue::Dict(map) = context else {
        return Err(fetch_error(UNREADABLE));
    };
    let mut kind = map.get("street_catalog").cloned().unwrap_or(PyValue::Null);
    if kind == PyValue::Null
        && let Some(streets) = map.get("streets")
    {
        catalog_of(Some(streets))?;
        kind = PyValue::Str(
            if matches!(streets, PyValue::Dict(_)) {
                "dict"
            } else {
                "list"
            }
            .into(),
        );
    }
    match &kind {
        PyValue::Str(k) if k == "list" => Ok("list"),
        PyValue::Str(k) if k == "dict" => Ok("dict"),
        _ => Err(fetch_error(NO_CATALOG)),
    }
}

/// `_protection_body(value)`: a text with a CAPTCHA, Incapsula or protection-check marker
/// (`str.casefold()`).
pub fn protection_body(value: &PyValue) -> bool {
    let PyValue::Str(text) = value else {
        return false;
    };
    let body = py_case::casefold(text);
    MARKERS.iter().any(|m| body.contains(m))
}

fn address_http_error(status: &str) -> ProxyError {
    let mut error = fetch_error(format!(
        "Адресний запит постачальника не вдався (HTTP {status})"
    ));
    error.status_code = status.parse().ok();
    error
}

// Respect explicit refusals and throttling. Let the regional scheduler
// back off instead of immediately repeating the request on another route.
fn may_retry_address(error: &ProxyError) -> bool {
    !matches!(error.status_code, Some(401 | 403 | 429))
}

/// `status in {0, 400, 403, 502}` of a transport error's status (an unhashable one raises).
fn invalidating_status(status: &PyValue) -> Result<bool, ProxyError> {
    match status {
        PyValue::List(_) | PyValue::Dict(_) => Err(ProxyError::new(
            "TypeError",
            format!("unhashable type: '{}'", status.type_name()),
        )),
        PyValue::Bool(b) => Ok(!b),
        PyValue::Int(PyInt::Small(n)) => Ok(matches!(n, 0 | 400 | 403 | 502)),
        PyValue::Float(f) => Ok([0.0, 400.0, 403.0, 502.0].contains(f)),
        _ => Ok(false),
    }
}

/// Python's `max(a, b)` of two floats.
fn py_max(a: f64, b: f64) -> f64 {
    if b > a { b } else { a }
}

/// A page the client drives (`fetcher._page`): Playwright's `is_closed`, `wait_for_function(js,
/// timeout=ms)` and `evaluate(js, arg)` with the result as Python Playwright hands it over.
pub trait AddressPage: Send + Sync {
    fn is_closed(&self) -> bool;
    fn wait_for_function<'a>(
        &'a self,
        js: &'a str,
        timeout_ms: f64,
    ) -> BoxFuture<'a, Result<(), ProxyError>>;
    /// `None` is Python's `page.evaluate(js)` (the function gets `null`).
    fn evaluate<'a>(
        &'a self,
        js: &'a str,
        arg: Option<&'a Value>,
    ) -> BoxFuture<'a, Result<PyValue, ProxyError>>;
}

/// What the client needs of its `BrowserFetcher`: the session lock (`fetcher._lock`) and the page
/// behind it, the proxy attributes (read without the lock, as the original reads them), the page
/// loads, and the calls made under the lock. Implemented by fetchers-rs's `BrowserFetcher`; the
/// harness implements it with a scripted fake, as tests/test_address_client.py does.
pub trait AddressFetcher: Send + Sync + 'static {
    type Page: AddressPage + 'static;
    type Guard<'a>: Send
    where
        Self: 'a;
    fn lock(&self) -> BoxFuture<'_, Self::Guard<'_>>;
    fn page(guard: &Self::Guard<'_>) -> Option<Arc<Self::Page>>;
    fn using_proxy(&self) -> bool;
    fn active_proxy(&self) -> Option<String>;
    fn active_proxy_auth(&self) -> Option<(String, String)>;
    /// Whether `active_proxy()` points at the process-local loopback proxy bridge.
    fn active_proxy_is_bridge(&self) -> bool {
        false
    }
    /// `await fetcher.fetch(url, proxy_fallback=...)`; takes the lock itself.
    fn fetch<'a>(
        &'a self,
        url: &'a str,
        proxy_fallback: bool,
    ) -> BoxFuture<'a, Result<(), ProxyError>>;
    /// `hasattr(fetcher, "fetch_via_proxy")`.
    fn has_fetch_via_proxy(&self) -> bool;
    fn fetch_via_proxy<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<(), ProxyError>>;
    /// Whether an external ProxyHub fallback is armed on this fetcher.
    fn has_proxyhub_fallback(&self) -> bool {
        false
    }
    fn fetch_via_proxyhub<'a>(&'a self, _url: &'a str) -> BoxFuture<'a, Result<(), ProxyError>> {
        Box::pin(async { Err(fetch_error("ProxyHub fallback недоступний")) })
    }
    fn save_storage_state<'a>(
        &'a self,
        guard: &'a Self::Guard<'_>,
    ) -> BoxFuture<'a, Result<(), ProxyError>>;
    /// `callable(getattr(fetcher, "park", None))`.
    fn can_park(&self) -> bool;
    fn park<'a>(&'a self, guard: &'a mut Self::Guard<'_>) -> BoxFuture<'a, ()>;
    /// `await fetcher.aclose()` without the lock (session invalidation).
    fn aclose(&self) -> BoxFuture<'_, Result<(), ProxyError>>;
    /// `await fetcher.aclose()` under the lock (`client.aclose()`).
    fn aclose_locked<'a>(
        &'a self,
        guard: &'a mut Self::Guard<'_>,
    ) -> BoxFuture<'a, Result<(), ProxyError>>;
    /// `fetcher.settings`, where it has the attribute.
    fn settings(&self) -> Option<Arc<Settings>> {
        None
    }
    /// `fetcher.settings = settings` (`_apply_settings_to_fetcher(client._fetcher, ...)`).
    fn set_settings(&self, _settings: Arc<Settings>) {}
}

/// `datetime.now(timezone.utc)`.
pub type NowFn = Arc<dyn Fn() -> SystemTime + Send + Sync>;
/// `get_active_proxy_pool().best_configs(limit=10)`'s configs.
pub type PoolConfigsFn = Arc<dyn Fn() -> Result<Vec<ProxyConfig>, ProxyError> + Send + Sync>;
/// `operation_timeout(settings)`.
pub type OperationTimeoutFn = Arc<dyn Fn(&Settings) -> f64 + Send + Sync>;

/// The client's clocks, provider-request log, `dtek.address_client` log (`"WARNING"`), the UA
/// pool's best configs (`None`: the process's pool) and `operation_timeout`.
/// [`AddressEnv::default`] is the process's.
#[derive(Clone)]
pub struct AddressEnv {
    pub perf_counter: PerfCounter,
    pub now: NowFn,
    pub record: RecordFn,
    pub log: LogFn,
    pub pool_configs: Option<PoolConfigsFn>,
    pub operation_timeout: OperationTimeoutFn,
}

impl Default for AddressEnv {
    fn default() -> Self {
        let start = Instant::now();
        AddressEnv {
            perf_counter: Arc::new(move || start.elapsed().as_secs_f64()),
            now: Arc::new(SystemTime::now),
            record: Arc::new(|request| {
                logs_rs::port::api::record_provider_request(request, None);
            }),
            log: Arc::new(|_level: &str, message: String| {
                log::warn!(target: "dtek.address_client", "{message}");
            }),
            pool_configs: None,
            operation_timeout: Arc::new(operation_timeout),
        }
    }
}

/// What `lookup` returns: the provider's answer (`raw`), when it came, the POST fields sent,
/// the page context after the answer, and whether the answer was no JSON (`invalid_json`).
#[derive(Clone, Debug, PartialEq)]
pub struct LookupResult {
    pub raw: PyValue,
    pub fetched_at: SystemTime,
    /// `[{"name": ..., "value": ...}]`.
    pub request_data: Vec<(String, String)>,
    pub context: PyValue,
    pub invalid_json: bool,
}

/// `request_data` as the list of `{"name", "value"}` dicts the page gets.
pub fn request_data_value(data: &[(String, String)]) -> Value {
    Value::Array(
        data.iter()
            .map(|(name, value)| json!({"name": name, "value": value}))
            .collect(),
    )
}

/// The state behind the client's lock: the page the address service was loaded on and the
/// native street catalogue.
pub struct Loaded<P> {
    pub page: Option<Arc<P>>,
    pub native_streets: Option<PyValue>,
}

/// `DtekAddressClient(settings, browsers)`: sequential requests in a session of their own.
pub struct DtekAddressClient<F: AddressFetcher> {
    inner: Arc<Inner<F>>,
}

struct Inner<F: AddressFetcher> {
    settings: SettingsCell,
    fetcher: Arc<F>,
    env: AddressEnv,
    state: Mutex<Loaded<F::Page>>,
    idle: StdMutex<Option<(u64, tokio::task::AbortHandle)>>,
    idle_seq: AtomicU64,
}

/// One provider-log entry (`transport="browser"`).
struct Rec<'a> {
    operation: &'a str,
    channel: &'a str,
    proxy_server: Option<String>,
    attempt: &'a str,
    status: &'a str,
    started: f64,
    target: &'a str,
    reason: String,
    error: Option<RequestError>,
    error_code: Option<&'a str>,
}

fn rec<'a>(operation: &'a str, target: &'a str, started: f64) -> Rec<'a> {
    Rec {
        operation,
        channel: "direct",
        proxy_server: None,
        attempt: "1/1",
        status: "ok",
        started,
        target,
        reason: String::new(),
        error: None,
        error_code: None,
    }
}

/// The `finally: self._schedule_park()` of `catalog` and `lookup`, also when the call is
/// dropped (cancelled).
struct ParkOnExit<'a, F: AddressFetcher>(&'a Arc<Inner<F>>);

impl<F: AddressFetcher> Drop for ParkOnExit<'_, F> {
    fn drop(&mut self) {
        schedule_park(self.0);
    }
}

fn lock<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `_schedule_park()`: after `browser_address_idle_seconds` without a request the page goes to
/// `about:blank`; the next request loads it again.
fn schedule_park<F: AddressFetcher>(inner: &Arc<Inner<F>>) {
    let delay = inner.settings.get().browser_address_idle_seconds;
    if delay <= 0.0 || !inner.settings.get().browser_park_idle || !inner.fetcher.can_park() {
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let id = inner.idle_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let mut idle = lock(&inner.idle);
    if let Some((_, old)) = idle.take() {
        old.abort();
    }
    let task = runtime.spawn(inner.clone().park_when_idle(delay, id));
    *idle = Some((id, task.abort_handle()));
}

impl<F: AddressFetcher> DtekAddressClient<F> {
    pub fn new(settings: Arc<Settings>, fetcher: F, env: AddressEnv) -> Self {
        DtekAddressClient {
            inner: Arc::new(Inner {
                settings: SettingsCell::new(settings),
                fetcher: Arc::new(fetcher),
                env,
                state: Mutex::new(Loaded {
                    page: None,
                    native_streets: None,
                }),
                idle: StdMutex::new(None),
                idle_seq: AtomicU64::new(0),
            }),
        }
    }

    /// `client.settings` (the current object).
    pub fn settings(&self) -> Arc<Settings> {
        self.inner.settings.get()
    }

    /// `client.settings = settings` (`SourceService.update_proxy`; the fetcher keeps its own).
    pub fn set_settings(&self, settings: Arc<Settings>) {
        self.inner.settings.set(settings);
    }

    pub fn fetcher(&self) -> &Arc<F> {
        &self.inner.fetcher
    }

    /// `client.using_proxy`: the session goes through a proxy now (no browser call, no lock).
    pub fn using_proxy(&self) -> bool {
        self.inner.fetcher.using_proxy()
    }

    /// The client's state (`_loaded_page`, `_native_streets`), taking the client's lock.
    pub async fn loaded(&self) -> tokio::sync::MutexGuard<'_, Loaded<F::Page>> {
        self.inner.state.lock().await
    }

    /// `client._lock.locked()`.
    pub fn is_locked(&self) -> bool {
        self.inner.state.try_lock().is_err()
    }

    /// `await client.catalog()`: the street catalogue, through the proxy after a failure of the
    /// direct channel when allowed.
    pub async fn catalog(&self) -> Result<PyValue, ProxyError> {
        let _park = ParkOnExit(&self.inner);
        self.inner.load_catalog().await
    }

    /// `await client.lookup(settlement, street, update_fact=..., allow_proxy=...)`.
    pub async fn lookup(
        &self,
        settlement: &str,
        street: &str,
        update_fact: Option<&str>,
        allow_proxy: bool,
    ) -> Result<LookupResult, ProxyError> {
        let _park = ParkOnExit(&self.inner);
        (self.inner)
            .lookup(settlement, street, update_fact, allow_proxy)
            .await
    }

    /// [`Self::lookup`] with arguments of any Python type: a settlement or street that is no
    /// `str`, or an `update_fact` that is neither `None` nor `str`, is the original's
    /// `ValueError` (the park is still scheduled).
    pub async fn lookup_values(
        &self,
        settlement: &PyValue,
        street: &PyValue,
        update_fact: &PyValue,
        allow_proxy: bool,
    ) -> Result<LookupResult, ProxyError> {
        let _park = ParkOnExit(&self.inner);
        let (PyValue::Str(settlement), PyValue::Str(street)) = (settlement, street) else {
            return Err(ProxyError::value(
                "Населений пункт і вулиця мають бути рядками",
            ));
        };
        let update_fact = match update_fact {
            PyValue::Null => None,
            PyValue::Str(text) => Some(text.as_str()),
            _ => return Err(ProxyError::value("Час оновлення графіка має бути рядком")),
        };
        (self.inner)
            .lookup(settlement, street, update_fact, allow_proxy)
            .await
    }

    /// `await client.aclose()`.
    pub async fn aclose(&self) -> Result<(), ProxyError> {
        self.inner.cancel_park();
        let mut st = self.inner.state.lock().await;
        {
            let mut guard = self.inner.fetcher.lock().await;
            self.inner.fetcher.aclose_locked(&mut guard).await?;
        }
        st.page = None;
        st.native_streets = None;
        drop(st);
        self.inner.cancel_park();
        Ok(())
    }
}

impl<F: AddressFetcher> Inner<F> {
    fn perf(&self) -> f64 {
        (self.env.perf_counter)()
    }

    fn warn(&self, message: String) {
        (self.env.log)("WARNING", message);
    }

    fn record(&self, r: Rec<'_>) {
        let duration_ms = (self.perf() - r.started) * 1000.0;
        (self.env.record)(ProviderRequest {
            source_id: infer_source_id(&[&self.settings.get().source_url], ""),
            operation: r.operation.into(),
            transport: "browser".into(),
            channel: r.channel.into(),
            status: r.status.into(),
            target: r.target.into(),
            attempt: Some(r.attempt.into()),
            duration_ms: Some(duration_ms),
            proxy_server: r.proxy_server,
            reason: Some(r.reason),
            error: r.error,
            error_code: r.error_code.map(str::to_string),
            ..ProviderRequest::default()
        });
    }

    fn default_proxy(&self) -> String {
        format!(
            "{}:{}",
            self.settings.get().proxy_host,
            self.settings.get().proxy_port
        )
    }

    /// `getattr(fetcher, "_active_proxy", None) or f"{proxy_host}:{proxy_port}"`.
    fn proxy_server(&self) -> String {
        (self.fetcher.active_proxy())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| self.default_proxy())
    }

    fn cancel_park(&self) {
        if let Some((_, task)) = lock(&self.idle).take() {
            task.abort();
        }
    }

    async fn park_when_idle(self: Arc<Self>, delay: f64, id: u64) {
        if let Ok(d) = Duration::try_from_secs_f64(delay) {
            tokio::time::sleep(d).await;
        }
        let mut st = self.state.lock().await;
        {
            let mut idle = lock(&self.idle);
            if idle.as_ref().map(|(current, _)| *current) != Some(id) {
                return;
            }
            *idle = None;
        }
        if st.page.as_ref().is_none_or(|p| p.is_closed()) {
            return;
        }
        // The page is forgotten first: even an interrupted park forces a reload.
        st.page = None;
        let mut guard = self.fetcher.lock().await;
        self.fetcher.park(&mut guard).await;
    }

    fn pool_configs(&self) -> Result<Vec<ProxyConfig>, ProxyError> {
        match &self.env.pool_configs {
            Some(configs) => configs(),
            None => Ok(get_active_proxy_pool()
                .best_configs(10, &Exclude::default(), ConfigTimeouts::default())?
                .into_iter()
                .map(|(_, cfg)| cfg)
                .collect()),
        }
    }

    fn proxy_session_stale(&self, st: &Loaded<F::Page>) -> Result<bool, ProxyError> {
        let require = self.settings.get().provider_proxy_required;
        let Some(active) = self.fetcher.active_proxy() else {
            return Ok(require && st.page.is_some());
        };
        if !self.settings.get().proxy_enabled {
            return Ok(true);
        }
        if self.fetcher.active_proxy_is_bridge() {
            return Ok(false);
        }
        type Identity = (String, Option<(String, String)>);
        let identities = |config: &ProxyConfig| -> Vec<Identity> {
            let auth =
                (config.has_auth()).then(|| (config.username.clone(), config.password.clone()));
            let urls = config.playwright_candidates().into_iter();
            urls.map(|(_, url)| (url, auth.clone())).collect()
        };
        let mut allowed: HashSet<Identity> =
            identities(&ProxyConfig::from_settings(&self.settings.get())?)
                .into_iter()
                .collect();
        if !require {
            for config in self.pool_configs()? {
                allowed.extend(identities(&config));
            }
        }
        Ok(!allowed.contains(&(active, self.fetcher.active_proxy_auth())))
    }

    /// `_request_proxy()`: whether the request goes through a proxy, and which.
    fn request_proxy(&self) -> (bool, Option<String>) {
        let active = self.fetcher.active_proxy();
        if self.settings.get().provider_proxy_required {
            let server = active.filter(|p| !p.is_empty());
            return (true, Some(server.unwrap_or_else(|| self.default_proxy())));
        }
        (self.fetcher.using_proxy(), active)
    }

    fn effective_browser_timeout(&self, using_proxy: bool) -> f64 {
        match using_proxy {
            true => py_max(
                self.settings.get().browser_timeout,
                self.settings.get().proxy_read_timeout,
            ),
            false => self.settings.get().browser_timeout,
        }
    }

    fn effective_operation_timeout(&self, using_proxy: bool) -> f64 {
        let own = (self.env.operation_timeout)(&self.settings.get());
        py_max(own, self.effective_browser_timeout(using_proxy) + 15.0)
    }

    async fn ensure_loaded(
        &self,
        st: &mut Loaded<F::Page>,
        force_proxy: bool,
        allow_proxy: bool,
    ) -> Result<(), ProxyError> {
        let bypass_proxy = !(allow_proxy || self.settings.get().provider_proxy_required);
        if self.proxy_session_stale(st)? || (bypass_proxy && self.fetcher.using_proxy()) {
            self.invalidate_session(st).await;
        }
        let page = F::page(&self.fetcher.lock().await);
        if !force_proxy
            && let (Some(page), Some(loaded)) = (&page, &st.page)
            && Arc::ptr_eq(page, loaded)
            && !page.is_closed()
        {
            return Ok(());
        }
        let settings = self.settings.get();
        let url = settings.source_url.as_str();
        let loaded: Result<Arc<F::Page>, ProxyError> = async {
            if force_proxy && self.fetcher.has_fetch_via_proxy() {
                self.fetcher.fetch_via_proxy(url).await?;
            } else {
                self.fetcher.fetch(url, !bypass_proxy).await?;
            }
            let guard = self.fetcher.lock().await;
            let page = F::page(&guard).filter(|p| !p.is_closed());
            let page =
                page.ok_or_else(|| fetch_error("Браузерна сторінка постачальника закрита"))?;
            let using = self.fetcher.using_proxy();
            let ready_ms = self.effective_browser_timeout(using) * 1000.0;
            let ready = page.wait_for_function(ADDRESS_READY_JS, ready_ms);
            let limit = self.effective_operation_timeout(using);
            bounded(ready, limit, "wait_for_function").await?;
            Ok(page)
        }
        .await;
        st.page = Some(loaded.map_err(|_| fetch_error(NOT_LOADED))?);
        Ok(())
    }

    /// `_context(page)` + `_save_session()` under the fetcher's lock: the full page context;
    /// keeps its street catalogue.
    async fn read_context(&self, st: &mut Loaded<F::Page>) -> Result<(), ProxyError> {
        let guard = self.fetcher.lock().await;
        let page = st.page.clone().ok_or_else(|| {
            ProxyError::new(
                "AttributeError",
                "'NoneType' object has no attribute 'evaluate'",
            )
        })?;
        let limit = self.effective_operation_timeout(self.fetcher.using_proxy());
        let context = bounded(page.evaluate(CONTEXT_JS, None), limit, "evaluate").await?;
        if !matches!(context, PyValue::Dict(_)) {
            return Err(fetch_error(UNREADABLE));
        }
        catalog_of(context.get("streets"))?;
        st.native_streets = context.get("streets").cloned();
        self.save_session(&guard).await;
        Ok(())
    }

    async fn save_session(&self, guard: &F::Guard<'_>) {
        if let Err(e) = self.fetcher.save_storage_state(guard).await {
            // The live session is still usable: a cache problem does not lose the data.
            self.warn(format!(
                "Не вдалося зберегти сесію адресного сервісу: {}",
                e.class
            ));
        }
    }

    async fn invalidate_session(&self, st: &mut Loaded<F::Page>) {
        st.page = None;
        st.native_streets = None;
        if let Err(e) = self.fetcher.aclose().await {
            self.warn(format!(
                "Не вдалося закрити сесію адресного сервісу: {}",
                e.class
            ));
        }
    }

    async fn catalog_once(
        &self,
        st: &mut Loaded<F::Page>,
        force_proxy: bool,
        server: &mut Option<String>,
    ) -> Result<PyValue, ProxyError> {
        self.ensure_loaded(st, force_proxy, true).await?;
        if force_proxy {
            *server = Some(self.proxy_server());
        }
        self.read_context(st).await?;
        catalog_of(st.native_streets.as_ref())
    }

    async fn load_catalog(&self) -> Result<PyValue, ProxyError> {
        let settings = self.settings.get();
        let target = settings.source_url.as_str();
        let mut st = self.state.lock().await;
        let started = self.perf();
        let mut unused = None;
        let primary = match self.catalog_once(&mut st, false, &mut unused).await {
            Ok(result) => {
                let (was_using_proxy, active_proxy) = self.request_proxy();
                self.record(Rec {
                    channel: if was_using_proxy { "proxy" } else { "direct" },
                    proxy_server: active_proxy,
                    reason: "Довідник населених пунктів і вулиць успішно прочитано".into(),
                    ..rec("catalog", target, started)
                });
                return Ok(result);
            }
            Err(e) => e,
        };
        let (was_using_proxy, active_proxy) = self.request_proxy();
        if primary.class == "BrowserTimeout" {
            self.invalidate_session(&mut st).await;
        }
        let can_proxy = !was_using_proxy
            && self.settings.get().proxy_enabled
            && !self.settings.get().provider_proxy_required;
        self.record(Rec {
            channel: if was_using_proxy { "proxy" } else { "direct" },
            proxy_server: active_proxy,
            attempt: if can_proxy { "1/2" } else { "1/1" },
            status: if can_proxy { "retry" } else { "error" },
            reason: match can_proxy {
                true => {
                    "Основний канал не впорався при завантаженні довідника — повтор через проксі"
                }
                false => "Не вдалося отримати довідник адрес",
            }
            .into(),
            error: Some(primary.to_request_error()),
            ..rec("catalog", target, started)
        });
        if !can_proxy {
            return Err(match is_fetch_error(&primary) {
                true => primary,
                false => fetch_error(CATALOG_FAILED),
            });
        }
        let (host, port) = (
            &self.settings.get().proxy_host,
            self.settings.get().proxy_port,
        );
        self.warn(format!(
            "Довідник адрес через основний канал не вдався ({primary}), повтор через проксі {host}:{port}"
        ));
        self.invalidate_session(&mut st).await;
        let proxy_started = self.perf();
        let mut server = None;
        let outcome = self.catalog_once(&mut st, true, &mut server).await;
        let proxy = rec("catalog", target, proxy_started);
        let proxy = Rec {
            channel: "proxy",
            proxy_server: Some(server.unwrap_or_else(|| self.default_proxy())),
            attempt: "2/2",
            ..proxy
        };
        let error = match outcome {
            Ok(result) => {
                self.record(Rec {
                    reason: format!(
                        "Довідник адрес успішно отримано через проксі (причина переходу: {primary})"
                    ),
                    ..proxy
                });
                return Ok(result);
            }
            Err(e) => e,
        };
        let timeout = error.class == "BrowserTimeout";
        self.record(Rec {
            status: "error",
            reason: match timeout {
                true => "Таймаут браузера при отриманні довідника через проксі",
                false => "Помилка отримання довідника через проксі",
            }
            .into(),
            error: Some(error.to_request_error()),
            ..proxy
        });
        if timeout {
            self.invalidate_session(&mut st).await;
        }
        Err(match is_fetch_error(&error) {
            true => error,
            false => fetch_error(CATALOG_FAILED),
        })
    }

    /// `_lookup_once_locked(settlement, street, update_fact=...)`: the result and whether the
    /// answer was a protection stub (the session is then invalidated).
    async fn lookup_once(
        &self,
        st: &mut Loaded<F::Page>,
        settlement: &str,
        street: &str,
        update_fact: Option<&str>,
    ) -> Result<(LookupResult, bool), ProxyError> {
        let mut invalidate = false;
        let outcome = async {
            let guard = self.fetcher.lock().await;
            let page = st.page.clone().ok_or_else(|| {
                ProxyError::new(
                    "AttributeError",
                    "'NoneType' object has no attribute 'evaluate'",
                )
            })?;
            let using = self.fetcher.using_proxy();
            let limit = self.effective_operation_timeout(using);
            let current = bounded(page.evaluate(LOOKUP_STATE_JS, None), limit, "evaluate").await?;
            let mut request_data = Vec::new();
            if catalog_kind(&current)? == "dict" {
                request_data.push(("city".to_string(), settlement.to_string()));
            }
            request_data.push(("street".to_string(), street.to_string()));
            let active_update = current.get("update").filter(|v| v.truthy());
            let value = match update_fact {
                Some(text) => text.to_string(),
                None => active_update.map(PyValue::py_str).unwrap_or_default(),
            };
            request_data.push(("updateFact".to_string(), value));
            // The AJAX call has its own timeout; the limit here catches a hung page.
            let ajax_timeout = match using {
                true => py_max(self.settings.get().request_timeout, self.settings.get().proxy_read_timeout),
                false => self.settings.get().request_timeout,
            };
            let arg = json!({"data": request_data_value(&request_data), "timeout": ajax_timeout * 1000.0});
            let limit = ajax_timeout + (self.env.operation_timeout)(&self.settings.get());
            let packet = bounded(page.evaluate(LOOKUP_JS, Some(&arg)), limit, "evaluate").await?;
            let Ok(packet) = packet.into_dict() else {
                return Err(fetch_error("Браузер повернув некоректну відповідь адресного сервісу"));
            };
            if let Some(error) = packet.get("transport_error").filter(|e| **e != PyValue::Null) {
                let status = match error {
                    PyValue::Dict(e) => e.get("status").cloned(),
                    _ => None,
                };
                let status = status.unwrap_or(PyValue::Int(PyInt::Small(0)));
                invalidate = invalidating_status(&status)?;
                let status = status.py_str();
                return Err(address_http_error(&status));
            }
            let (Some(raw), Some(context @ PyValue::Dict(_))) =
                (packet.get("raw"), packet.get("context"))
            else {
                return Err(fetch_error("Браузер повернув неповну відповідь адресного сервісу"));
            };
            catalog_kind(context)?;
            let fetched_at = (self.env.now)();
            let invalid_json = packet.get("invalid_json").is_some_and(PyValue::truthy);
            invalidate = invalid_json && protection_body(raw);
            if !invalidate {
                self.save_session(&guard).await;
            }
            Ok(LookupResult {
                raw: raw.clone(),
                fetched_at,
                request_data,
                context: context.clone(),
                invalid_json,
            })
        }
        .await;
        let result = match outcome {
            Ok(result) => result,
            Err(e) if is_fetch_error(&e) => {
                if invalidate || e.class == "BrowserTimeout" {
                    self.invalidate_session(st).await;
                }
                return Err(e);
            }
            Err(_) => {
                self.invalidate_session(st).await;
                return Err(fetch_error(LOOKUP_FAILED));
            }
        };
        if invalidate {
            self.invalidate_session(st).await;
        }
        Ok((result, invalidate))
    }

    /// The proxy attempt after a failure or a protection stub: the page loaded through the
    /// proxy, the server it used, and one lookup.
    async fn lookup_via_proxy(
        &self,
        st: &mut Loaded<F::Page>,
        args: (&str, &str, Option<&str>),
        server: &mut String,
    ) -> Result<(LookupResult, bool), ProxyError> {
        self.ensure_loaded(st, true, true).await?;
        *server = self.proxy_server();
        self.lookup_once(st, args.0, args.1, args.2).await
    }

    async fn lookup_via_proxyhub(
        &self,
        st: &mut Loaded<F::Page>,
        args: (&str, &str, Option<&str>),
    ) -> Result<(LookupResult, bool), ProxyError> {
        self.invalidate_session(st).await;
        let url = self.settings.get().source_url.clone();
        self.fetcher.fetch_via_proxyhub(&url).await?;
        let guard = self.fetcher.lock().await;
        let page = F::page(&guard)
            .ok_or_else(|| fetch_error("Сторінка браузера недоступна після завантаження"))?;
        let ready_ms = self
            .settings
            .get()
            .browser_timeout
            .max(self.settings.get().proxy_read_timeout)
            * 1000.0;
        let limit = self.effective_operation_timeout(true);
        bounded(
            page.wait_for_function(ADDRESS_READY_JS, ready_ms),
            limit,
            "wait_for_function",
        )
        .await?;
        st.page = Some(page);
        drop(guard);
        self.lookup_once(st, args.0, args.1, args.2).await
    }

    async fn lookup(
        &self,
        settlement: &str,
        street: &str,
        update_fact: Option<&str>,
        allow_proxy: bool,
    ) -> Result<LookupResult, ProxyError> {
        let parts = [py_text::strip(settlement), py_text::strip(street)];
        let street_part = if parts[1].is_empty() {
            "без вулиці"
        } else {
            parts[1]
        };
        let label: Vec<&str> = [parts[0], street_part]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect();
        let label = label.join(", ");
        let target = label.as_str();
        let args = (settlement, street, update_fact);
        let mut st = self.state.lock().await;
        let started = self.perf();
        let proxy_fallback = allow_proxy
            && self.settings.get().proxy_enabled
            && !self.settings.get().provider_proxy_required;
        let mut before = (false, None);
        let first = async {
            self.ensure_loaded(&mut st, false, allow_proxy).await?;
            before = self.request_proxy();
            self.lookup_once(&mut st, settlement, street, update_fact)
                .await
        }
        .await;
        let (host, port) = (
            &self.settings.get().proxy_host,
            self.settings.get().proxy_port,
        );
        let (result, blocked) = match first {
            Ok(found) => found,
            Err(primary) => {
                let (was_using_proxy, active_proxy) = self.request_proxy();
                let retry_allowed = may_retry_address(&primary);
                let can_proxy = retry_allowed && proxy_fallback && !was_using_proxy;
                self.record(Rec {
                    channel: if was_using_proxy { "proxy" } else { "direct" },
                    proxy_server: active_proxy,
                    attempt: if can_proxy { "1/2" } else { "1/1" },
                    status: if can_proxy { "retry" } else { "error" },
                    reason: match can_proxy {
                        true => "Адресний AJAX-запит не вдався на основному каналі — повтор через проксі",
                        false => "Адресний AJAX-запит не вдався",
                    }
                    .into(),
                    error: Some(primary.to_request_error()),
                    ..rec("address_lookup", target, started)
                });
                if !can_proxy {
                    if retry_allowed && allow_proxy && self.fetcher.has_proxyhub_fallback() {
                        let hub_started = self.perf();
                        match self.lookup_via_proxyhub(&mut st, args).await {
                            Ok((found, false)) => {
                                self.record(Rec {
                                    channel: "proxyhub",
                                    attempt: "2/2",
                                    reason: format!(
                                        "Дані будинків отримано через ProxyHub після помилки основного проксі ({primary})"
                                    ),
                                    ..rec("address_lookup", target, hub_started)
                                });
                                return Ok(found);
                            }
                            Ok((found, true)) => {
                                self.record(Rec {
                                    channel: "proxyhub",
                                    attempt: "2/2",
                                    status: "error",
                                    reason:
                                        "ProxyHub повернув захисну заглушку замість JSON будинків"
                                            .into(),
                                    error: Some(RequestError::Text(STUB_TEXT.into())),
                                    error_code: Some(STUB_CODE),
                                    ..rec("address_lookup", target, hub_started)
                                });
                                return Ok(found);
                            }
                            Err(hub_err) => {
                                self.record(Rec {
                                    channel: "proxyhub",
                                    attempt: "2/2",
                                    status: "error",
                                    reason: format!(
                                        "Повторний адресний запит через ProxyHub не вдався (первинна помилка: {primary})"
                                    ),
                                    error: Some(hub_err.to_request_error()),
                                    ..rec("address_lookup", target, hub_started)
                                });
                            }
                        }
                    }
                    return Err(primary);
                }
                self.warn(format!(
                    "Адресний запит ({settlement}, {street}) через основний канал не вдався ({primary}), повтор через проксі {host}:{port}"
                ));
                self.invalidate_session(&mut st).await;
                let proxy_started = self.perf();
                let mut server = self.default_proxy();
                let retry = self.lookup_via_proxy(&mut st, args, &mut server).await;
                let proxy = Rec {
                    channel: "proxy",
                    attempt: "2/2",
                    ..rec("address_lookup", target, proxy_started)
                };
                return match retry {
                    Ok((found, _)) => {
                        self.record(Rec {
                            proxy_server: Some(server),
                            reason: format!(
                                "Дані будинків успішно отримано через проксі (причина переходу: {primary})"
                            ),
                            ..proxy
                        });
                        Ok(found)
                    }
                    Err(e) => {
                        self.record(Rec {
                            proxy_server: Some(self.proxy_server()),
                            status: "error",
                            reason: format!(
                                "Повторний адресний запит через проксі не вдався (первинна помилка: {primary})"
                            ),
                            error: Some(e.to_request_error()),
                            ..proxy
                        });
                        Err(primary)
                    }
                };
            }
        };
        let (was_using_proxy, active_proxy) = before;
        let can_proxy = proxy_fallback && !was_using_proxy;
        if blocked && !can_proxy && allow_proxy && self.fetcher.has_proxyhub_fallback() {
            let hub_started = self.perf();
            match self.lookup_via_proxyhub(&mut st, args).await {
                Ok((found, false)) => {
                    self.record(Rec {
                        channel: "proxyhub",
                        attempt: "2/2",
                        reason: "Дані будинків отримано через ProxyHub після захисної заглушки на основному проксі".into(),
                        ..rec("address_lookup", target, hub_started)
                    });
                    return Ok(found);
                }
                Ok((_, true)) => {
                    self.record(Rec {
                        channel: "proxyhub",
                        attempt: "2/2",
                        status: "error",
                        reason: "Захисна заглушка повторилася і через ProxyHub".into(),
                        error: Some(RequestError::Text(STUB_TEXT.into())),
                        error_code: Some(STUB_CODE),
                        ..rec("address_lookup", target, hub_started)
                    });
                }
                Err(hub_err) => {
                    self.record(Rec {
                        channel: "proxyhub",
                        attempt: "2/2",
                        status: "error",
                        reason: "Повторний адресний запит через ProxyHub після заглушки не вдався"
                            .into(),
                        error: Some(hub_err.to_request_error()),
                        ..rec("address_lookup", target, hub_started)
                    });
                }
            }
        }
        if !(blocked && can_proxy) {
            self.record(Rec {
                channel: if was_using_proxy { "proxy" } else { "direct" },
                proxy_server: active_proxy,
                status: if blocked { "error" } else { "ok" },
                reason: match blocked {
                    true => "Постачальник повернув захисну заглушку замість JSON будинків",
                    false => "Дані будинків вулиці успішно отримано (AJAX getHomeNum)",
                }
                .into(),
                error: blocked.then(|| RequestError::Text(STUB_TEXT.into())),
                error_code: blocked.then_some(STUB_CODE),
                ..rec("address_lookup", target, started)
            });
            return Ok(result);
        }
        self.record(Rec {
            attempt: "1/2",
            status: "retry",
            reason: "Отримано захисну заглушку (Incapsula/CAPTCHA) у відповіді AJAX — повтор через проксі".into(),
            error: Some(RequestError::Text(STUB_TEXT.into())),
            error_code: Some(STUB_CODE),
            ..rec("address_lookup", target, started)
        });
        self.warn(format!(
            "Адресний запит ({settlement}, {street}) отримав захисну заглушку на основному каналі, повтор через проксі {host}:{port}"
        ));
        let proxy_started = self.perf();
        let mut server = self.default_proxy();
        let retry = self.lookup_via_proxy(&mut st, args, &mut server).await;
        let proxy = Rec {
            channel: "proxy",
            attempt: "2/2",
            status: "error",
            ..rec("address_lookup", target, proxy_started)
        };
        match retry {
            Ok((found, false)) => {
                self.record(Rec {
                    proxy_server: Some(server),
                    status: "ok",
                    reason: "Дані будинків успішно отримано через проксі після захисної заглушки на прямому каналі".into(),
                    ..proxy
                });
                return Ok(found);
            }
            Ok((_, true)) => self.record(Rec {
                proxy_server: Some(server),
                reason: "Проксі також повернув захисну заглушку".into(),
                error: Some(RequestError::Text("Захисна заглушка через проксі".into())),
                error_code: Some(STUB_CODE),
                ..proxy
            }),
            Err(e) => {
                self.record(Rec {
                    proxy_server: Some(self.proxy_server()),
                    reason:
                        "Повторний адресний запит через проксі не вдався після захисної заглушки"
                            .into(),
                    error: Some(e.to_request_error()),
                    ..proxy
                });
                self.warn(format!(
                    "Повторний адресний запит через проксі не вдався: {e}"
                ));
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn denied_address_checks_propagate_to_the_regional_breaker() {
        for status in ["401", "403", "429"] {
            let error = address_http_error(status);
            assert!(!may_retry_address(&error));
            assert!(is_fetch_error(&error));
        }
        for status in ["0", "502", "503"] {
            assert!(may_retry_address(&address_http_error(status)));
        }
    }
}
