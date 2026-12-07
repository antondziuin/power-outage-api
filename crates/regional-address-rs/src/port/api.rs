//! The typed Rust API of `app/regional_address.py`: the address lookups of the regional
//! providers (not DTEK). Each client collects the provider's settlement -> streets catalog and
//! answers a street in the shape of DTEK's `getHomeNum` (GLOSSARY: regional address client).
//!
//! The HTTP side goes through proxy-rs's [`ProxyClient`] (httpx's `AsyncClient`: default
//! headers, redirects, decoding) over an injected [`Transport`] or the one
//! http-client-rs's `provider_http_options` picks; errors are proxy-rs's [`ProxyError`] (class
//! and `str(exc)`), with the original's `FetchError` / `AddressCatalogError`.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;

use config_rs::port::api::Settings;
use http_client_rs::port::api::{
    VerifyArg, prepare_ssl_context_on, provider_http_options, verify_of,
};
use indexmap::IndexMap;
use logs_rs::port::api::ProviderRequest;
use proxy_rs::port::api::{
    ClientStream, HeaderList, ProxyClient, RecordFn, SleepFn, Timeouts, Transport, Verify,
};
use py_value::PyValue;

pub mod catalog;
mod providers;
pub mod sheets;
pub mod text;

pub use catalog::{CatalogBuilder, House, HouseCollector, hydra_members};
pub use providers::{hydra_catalog, hydra_rows, parse_sheet, parse_sheets};
pub use proxy_rs::port::api::ProxyError as Error;
pub use sheets::{csv_rows, html_rows, select_options, xlsx_rows};

pub use py_formats::json::dumps;
pub use text::{clean, gpv_code, gpv_code_of, iri_id, split_houses};

pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const REQUEST_RETRIES: u32 = 3;
pub const RETRY_PAUSE: f64 = 1.0;
/// Requests to one provider at a time (a street's houses, the catalog).
pub const CONCURRENCY: usize = 3;
/// Seconds the queue tables (xlsx, Google Sheets) stay fresh for street requests.
pub const TABLE_TTL: f64 = 3600.0;
pub const UNSUPPORTED_DEFAULT: &str = "Пошук за адресою для цього постачальника не підтримується";
#[rustfmt::skip]
pub const UNSUPPORTED_REASONS: [(&str, &str); 4] = [
    ("chernihiv", "Чернігівобленерго показує чергу за адресою лише після перевірки CAPTCHA (Cloudflare Turnstile)"),
    ("kharkiv", "Харківобленерго показує чергу за адресою лише після перевірки CAPTCHA (Cloudflare Turnstile)"),
    ("rivne", "Рівнеобленерго публікує черги лише у PDF без машиночитаного довідника адрес"),
    ("ivano-frankivsk", "Прикарпаттяобленерго не публікує довідника населених пунктів, вулиць і будинків"),
];
/// The Sectigo intermediate Cherkasyoblenergo's server does not send (`SECTIGO_DV_R36`).
pub const SECTIGO_DV_R36: &str = include_str!("sectigo_dv_r36.pem");

/// `FetchError(message)`.
pub fn fetch_error(message: impl Into<String>) -> Error {
    fetchers_rs::port::api::fetch_error(message)
}

/// `AddressCatalogError(message)`: the provider's catalog is incomplete or wrong (a `FetchError`).
pub fn catalog_error(message: &str) -> Error {
    Error::new("AddressCatalogError", message)
}

/// `isinstance(error, FetchError)`.
pub fn is_fetch_error(error: &Error) -> bool {
    error.class == "AddressCatalogError" || fetchers_rs::port::api::is_fetch_error(error)
}

pub(crate) fn py(error: py_value::PyError) -> Error {
    Error::new(error.class, error.message)
}

/// The provider clients of `CLIENTS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Mykolaiv,
    Cherkasy,
    Khmelnytskyi,
    Lviv,
    Poltava,
    Ternopil,
    Zakarpattia,
    Zaporizhzhia,
    Zhytomyr,
}

impl Provider {
    pub const ALL: [Provider; 9] = {
        use Provider::*;
        [
            Mykolaiv,
            Cherkasy,
            Khmelnytskyi,
            Lviv,
            Poltava,
            Ternopil,
            Zakarpattia,
            Zaporizhzhia,
            Zhytomyr,
        ]
    };

    /// The `CLIENTS` key (a source's `region`), the class name, `provider`, `base_url`.
    fn row(self) -> (&'static str, &'static str, &'static str, &'static str) {
        match self {
            Provider::Mykolaiv => (
                "mykolaiv",
                "MykolaivAddressClient",
                "Миколаївобленерго",
                "https://off.energy.mk.ua/api/addr/",
            ),
            Provider::Cherkasy => (
                "cherkasy",
                "CherkasyAddressClient",
                "Черкасиобленерго",
                "https://cabinet.cherkasyoblenergo.com/api_new/disconn.php",
            ),
            Provider::Khmelnytskyi => (
                "khmelnytskyi",
                "KhmelnytskyiAddressClient",
                "Хмельницькобленерго",
                "https://hoe.com.ua/",
            ),
            Provider::Lviv => (
                "lviv",
                "LvivAddressClient",
                "Львівобленерго",
                "https://power-api.loe.lviv.ua/api/",
            ),
            Provider::Poltava => (
                "poltava",
                "PoltavaAddressClient",
                "Полтаваобленерго",
                "https://www.poe.pl.ua/customs/",
            ),
            Provider::Ternopil => (
                "ternopil",
                "TernopilAddressClient",
                "Тернопільобленерго",
                "https://api-poweron.toe.com.ua/api/",
            ),
            Provider::Zakarpattia => (
                "zakarpattia",
                "ZakarpattiaAddressClient",
                "Закарпаттяобленерго",
                "https://api-outage-zakarpat-energy.inneti.net/api/",
            ),
            Provider::Zaporizhzhia => (
                "zaporizhzhia",
                "ZaporizhzhiaAddressClient",
                "Запоріжжяобленерго",
                "https://www.zoe.com.ua/",
            ),
            Provider::Zhytomyr => (
                "zhytomyr",
                "ZhytomyrAddressClient",
                "Житомиробленерго",
                "https://www.ztoe.com.ua/unhooking-search.php",
            ),
        }
    }

    pub fn region(self) -> &'static str {
        self.row().0
    }

    pub fn class_name(self) -> &'static str {
        self.row().1
    }

    /// `provider`: the provider's name.
    pub fn name(self) -> &'static str {
        self.row().2
    }

    pub fn base_url(self) -> &'static str {
        self.row().3
    }

    /// `targeted_lookup`: each house's queue is its own request, so a poll can check only the
    /// subscribed houses.
    pub fn targeted_lookup(self) -> bool {
        matches!(
            self,
            Provider::Mykolaiv | Provider::Cherkasy | Provider::Poltava
        )
    }

    /// A `TableAddressClient` (whole published tables, cached for [`TABLE_TTL`]).
    pub fn is_table(self) -> bool {
        matches!(self, Provider::Khmelnytskyi | Provider::Zaporizhzhia)
    }

    /// `HydraAddressClient.endpoint` for the PowerOn (Hydra) APIs.
    fn hydra_endpoint(self) -> Option<&'static str> {
        match self {
            Provider::Lviv | Provider::Ternopil => Some("pw_accounts"),
            Provider::Zakarpattia => Some("pw_address_queues"),
            _ => None,
        }
    }

    /// `CLIENTS.get(region)`.
    pub fn of_region(region: &str) -> Option<Provider> {
        Provider::ALL.into_iter().find(|p| p.region() == region)
    }
}

/// `client_class(source)` of a source's adapter and region: `None` for the DTEK adapter.
pub fn client_class(adapter: &str, region: &str) -> Option<Provider> {
    if adapter == "dtek" {
        return None;
    }
    Provider::of_region(region)
}

/// `unsupported_reason(source)` of a source's region.
pub fn unsupported_reason(region: &str) -> &'static str {
    UNSUPPORTED_REASONS
        .iter()
        .find(|(r, _)| *r == region)
        .map_or(UNSUPPORTED_DEFAULT, |(_, reason)| reason)
}

/// What the refs callback returns for `(settlement, street)`: the provider's ids of the street
/// (from the stored catalog), or `None`.
pub type RefsFn = Arc<dyn Fn(&str, &str) -> Result<Option<Vec<String>>, Error> + Send + Sync>;
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// Where a client sleeps, reads its clocks, records provider requests; the module globals
/// `RETRY_PAUSE` and `MAX_RESPONSE_BYTES`; whether blocking steps (JSON, tables, the refs
/// callback) run on the caller's task (`inline`, the recordings' `to_thread`) or in tokio's
/// blocking pool. [`Env::default`] is the process's.
#[derive(Clone)]
pub struct Env {
    pub sleep: SleepFn,
    pub perf_counter: Clock,
    /// `time.monotonic` of the table clients.
    pub monotonic: Clock,
    pub now: Arc<dyn Fn() -> jiff::Timestamp + Send + Sync>,
    pub record: RecordFn,
    pub inline: bool,
    pub retry_pause: f64,
    pub max_response_bytes: usize,
    pub ssl_env: py_ssl::Env,
    /// `asyncio.to_thread` (rust/app: its tracked pool, routes plan 3.8).
    pub blocking: blocking_pool::BlockingPool,
}

impl Default for Env {
    fn default() -> Self {
        let start = std::time::Instant::now();
        Env {
            sleep: Arc::new(|secs: f64| {
                Box::pin(async move {
                    if let Ok(d) = std::time::Duration::try_from_secs_f64(secs) {
                        tokio::time::sleep(d).await;
                    }
                })
            }),
            perf_counter: Arc::new(move || start.elapsed().as_secs_f64()),
            monotonic: Arc::new(move || start.elapsed().as_secs_f64()),
            now: Arc::new(jiff::Timestamp::now),
            record: Arc::new(|request: ProviderRequest| {
                logs_rs::port::api::record_provider_request(request, None);
            }),
            inline: false,
            retry_pause: RETRY_PAUSE,
            max_response_bytes: MAX_RESPONSE_BYTES,
            ssl_env: py_ssl::process_env(),
            blocking: Default::default(),
        }
    }
}

/// A response with its body read (the `httpx.Response` `_request` returns): content-encoding,
/// content-length and transfer-encoding dropped from the headers.
pub struct Page {
    pub status: u16,
    pub headers: HeaderList,
    pub content: Vec<u8>,
}

impl Page {
    /// `response.text`.
    pub fn text(&self) -> String {
        let raw = self
            .headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect::<Vec<_>>();
        py_httpx::text(&py_httpx::Headers::from_pairs(&raw), &self.content)
    }
}

/// A response header `_request` keeps: the body it holds is decoded and whole.
fn kept(name: &str) -> bool {
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "content-encoding" | "content-length" | "transfer-encoding"
    )
}

/// A request's `params=` or `data=` (a mapping): key and value as httpx encodes them.
pub type Params = Vec<(String, PyValue)>;

/// httpx's `primitive_value_to_str`, a list or tuple value giving one pair per item.
fn encode_params(params: &[(String, PyValue)]) -> Vec<(String, String)> {
    let text = |v: &PyValue| match v {
        PyValue::Bool(true) => "true".to_string(),
        PyValue::Bool(false) => "false".to_string(),
        PyValue::Null => String::new(),
        other => other.py_str(),
    };
    let mut out = Vec::new();
    for (k, v) in params {
        match v {
            PyValue::List(items) => out.extend(items.iter().map(|i| (k.clone(), text(i)))),
            other => out.push((k.clone(), text(other))),
        }
    }
    out
}

/// The answer of `lookup`.
#[derive(Clone, Debug)]
pub struct Lookup {
    pub raw: PyValue,
    pub fetched_at: jiff::Timestamp,
    pub request_data: PyValue,
    pub context: PyValue,
}

/// `_Table`: one load of a table client's tables.
pub struct Table {
    pub loaded_at: f64,
    pub fetched_at: jiff::Timestamp,
    pub catalog: PyValue,
    pub houses: TableHouses,
}

/// The house collectors of a table load, per (settlement label, cleaned street).
pub type TableHouses = IndexMap<(String, String), HouseCollector>;
type Task<'a, T> = Option<Pin<Box<dyn Future<Output = Result<T, Error>> + Send + 'a>>>;

/// One row of a table client: `(settlement key, name, qualifier, street, houses, code, note)`.
pub type TableRow = (
    String,
    String,
    String,
    String,
    Vec<String>,
    Option<String>,
    Option<String>,
);

/// `RegionalAddressClient` and its provider subclasses.
pub struct RegionalAddressClient {
    pub provider: Provider,
    /// `client.settings` (`SourceService.update_proxy` replaces it).
    pub settings: fetchers_rs::port::api::SettingsCell,
    pub source_id: String,
    refs: RefsFn,
    transport: Option<Arc<dyn Transport>>,
    client: tokio::sync::Mutex<Option<(Arc<Settings>, Arc<ProxyClient>)>>,
    requests: AtomicUsize,
    pub env: Env,
    loading: tokio::sync::Mutex<()>,
    table: Mutex<Option<Arc<Table>>>,
    fresh: Mutex<Option<PyValue>>,
}

/// `lookup`'s keyword arguments: `allow_proxy` (accepted, unused here) and `buildings` (only
/// these houses, for a provider with `targeted_lookup`).
#[derive(Clone, Debug, Default)]
pub struct LookupOptions {
    pub allow_proxy: bool,
    pub buildings: Option<Vec<PyValue>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn dict(items: Vec<(&str, PyValue)>) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// `cls(settings, source_id, refs=..., transport=...)`.
impl RegionalAddressClient {
    pub fn new(
        provider: Provider,
        settings: Arc<Settings>,
        source_id: &str,
        refs: Option<RefsFn>,
        transport: Option<Arc<dyn Transport>>,
        env: Env,
    ) -> Self {
        RegionalAddressClient {
            provider,
            settings: fetchers_rs::port::api::SettingsCell::new(settings),
            source_id: source_id.to_string(),
            refs: refs.unwrap_or_else(|| Arc::new(|_: &str, _: &str| Ok(None))),
            transport,
            client: tokio::sync::Mutex::new(None),
            requests: AtomicUsize::new(0),
            env,
            loading: tokio::sync::Mutex::new(()),
            table: Mutex::new(None),
            fresh: Mutex::new(None),
        }
    }

    /// `requests`: provider answers received so far.
    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    /// `using_proxy`.
    pub fn using_proxy(&self) -> bool {
        self.transport.is_none() && self.settings.get().provider_proxy_required
    }

    /// `fresh_catalog` of a table client: the catalog of tables reloaded by a street request
    /// (`None` after `catalog()`); `AttributeError` for the other clients.
    pub fn fresh_catalog(&self) -> Result<Option<PyValue>, Error> {
        if !self.provider.is_table() {
            return Err(Error::new(
                "AttributeError",
                format!(
                    "'{}' object has no attribute 'fresh_catalog'",
                    self.provider.class_name()
                ),
            ));
        }
        Ok(lock(&self.fresh).clone())
    }

    /// `client.fresh_catalog = value` (the address service sets `None` once it adopted it).
    pub fn set_fresh_catalog(&self, value: Option<PyValue>) {
        *lock(&self.fresh) = value;
    }

    fn sectigo() -> Result<Verify, Error> {
        use rustls::pki_types::CertificateDer;
        use rustls::pki_types::pem::PemObject;
        let tls = |e: rustls::Error| Error::new("SSLError", e.to_string());
        let mut store = rustls::RootCertStore::empty();
        store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        store.add_parsable_certificates(
            CertificateDer::pem_slice_iter(SECTIGO_DV_R36.as_bytes()).filter_map(Result::ok),
        );
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(tls)?
            .with_root_certificates(store)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Verify::Config(Arc::new(config)))
    }

    /// `_http()`: the client, made on first use and rebuilt when `self.settings` changes.
    async fn http(&self) -> Result<Arc<ProxyClient>, Error> {
        let settings = self.settings.get();
        let mut slot = self.client.lock().await;
        if let Some((built_for, client)) = &*slot
            && Arc::ptr_eq(built_for, &settings)
        {
            return Ok(client.clone());
        }
        if let Some((_, stale)) = slot.take() {
            stale.transport.close();
        }
        let agent = match settings.user_agent.as_str() {
            "" => "Mozilla/5.0 (compatible; power-api/1.0)",
            agent => agent,
        };
        let accept = if self.provider.hydra_endpoint().is_some() {
            "application/json"
        } else {
            "application/json, text/html;q=0.9, */*;q=0.8"
        };
        let headers: HeaderList = vec![
            ("Accept".into(), accept.into()),
            ("User-Agent".into(), agent.into()),
        ];
        let options = provider_http_options(Some(&*settings), self.transport.clone(), true)?;
        let verify = if self.transport.is_some() {
            Verify::Default
        } else if self.provider == Provider::Cherkasy {
            Self::sectigo()?
        } else {
            let trust_env = !matches!(
                options,
                http_client_rs::port::api::ProviderHttpOptions::Proxy { .. }
            );
            let ctx = prepare_ssl_context_on(
                &self.env.blocking,
                VerifyArg::Bool(true),
                None,
                trust_env,
                self.env.ssl_env.clone(),
            )
            .await
            .map_err(py)?;
            verify_of(&ctx)
        };
        let t = settings.request_timeout;
        let t = Some(if 60.0 < t { 60.0 } else { t });
        let timeout = Timeouts {
            connect: t,
            read: t,
            write: t,
            pool: t,
        };
        // `httpx.AsyncClient(headers=...)` encodes them as ASCII before anything else.
        if let Some(message) = py_httpx::request_header_error(&headers) {
            return Err(Error::new("UnicodeEncodeError", message));
        }
        let client = Arc::new(ProxyClient::new(
            options.transport(verify)?,
            Some(&headers),
            timeout,
            true,
        ));
        *slot = Some((settings, client.clone()));
        Ok(client)
    }

    /// `_request(method, url, params=..., data=...)`: three attempts on transport errors, 429
    /// and 5xx; other HTTP errors and an oversized body are a `FetchError` at once.
    pub async fn request(
        &self,
        method: &str,
        url: &str,
        params: &Params,
        form: Option<&Params>,
    ) -> Result<Page, Error> {
        let name = self.provider.name();
        let url = proxy_rs::port::api::urljoin(self.provider.base_url(), url);
        let full = py_httpx::with_params(&url, &encode_params(params));
        let (headers, body) = match form {
            Some(form) => {
                let body = py_httpx::urlencode(&encode_params(form)).into_bytes();
                let headers: HeaderList = vec![
                    ("Content-Length".into(), body.len().to_string()),
                    (
                        "Content-Type".into(),
                        "application/x-www-form-urlencoded".into(),
                    ),
                ];
                (Some(headers), Some(body))
            }
            None => (None, None),
        };
        let mut error = None;
        for attempt in 0..REQUEST_RETRIES {
            let client = self.http().await?;
            match client
                .stream(method, &full, headers.as_deref(), body.clone())
                .await
            {
                Ok(mut response) => {
                    self.requests.fetch_add(1, Ordering::SeqCst);
                    if response.status == 429 || response.status >= 500 {
                        error = Some(fetch_error(format!("HTTP {}", response.status)));
                    } else {
                        if let Err(e) = response.raise_for_status() {
                            return Err(match e.class.as_str() {
                                "HTTPStatusError" => fetch_error(format!(
                                    "{name}: HTTP {} ({})",
                                    response.status,
                                    text::unquote(&url)
                                )),
                                _ => e,
                            });
                        }
                        match self.body(&mut response).await? {
                            Ok(content) => {
                                let headers = response
                                    .headers
                                    .iter()
                                    .filter(|(k, _)| kept(k))
                                    .cloned()
                                    .collect();
                                return Ok(Page {
                                    status: response.status,
                                    headers,
                                    content,
                                });
                            }
                            Err(e) => error = Some(e),
                        }
                    }
                }
                Err(e) if e.is_a("TransportError") => error = Some(e),
                Err(e) => return Err(e),
            }
            if attempt + 1 < REQUEST_RETRIES {
                (self.env.sleep)(self.env.retry_pause * f64::from(attempt + 1)).await;
            }
        }
        let (class, message) = error.map_or(("NoneType".to_string(), "None".to_string()), |e| {
            (e.class, e.message)
        });
        Err(fetch_error(format!(
            "{name}: сервіс не відповідає ({class}: {message})"
        )))
    }

    /// The body (`aiter_bytes()`) up to the size limit; `Ok(Err(..))` is a transport error,
    /// which `_request` retries.
    async fn body(&self, response: &mut ClientStream) -> Result<Result<Vec<u8>, Error>, Error> {
        let mut content = Vec::new();
        loop {
            match response.next_bytes(None).await {
                Ok(Some(chunk)) => {
                    content.extend(chunk);
                    if content.len() > self.env.max_response_bytes {
                        return Err(fetch_error(format!(
                            "{}: відповідь завелика",
                            self.provider.name()
                        )));
                    }
                }
                Ok(None) => return Ok(Ok(content)),
                Err(e) if e.is_a("TransportError") => return Ok(Err(e)),
                Err(e) => return Err(e),
            }
        }
    }

    /// `_json(method, url, ...)`: `response.json()` off the event loop; a `ValueError` is a
    /// `FetchError`.
    pub async fn json(
        &self,
        method: &str,
        url: &str,
        params: &Params,
        form: Option<&Params>,
    ) -> Result<PyValue, Error> {
        let page = self.request(method, url, params, form).await?;
        let name = self.provider.name();
        match self
            .blocking(move || py_httpx::json(&page.content).map_err(py))
            .await
        {
            Err(e) if py_httpx::is_value_error(&e.class) => {
                Err(fetch_error(format!("{name}: відповідь не у форматі JSON")))
            }
            other => other,
        }
    }

    /// `await asyncio.to_thread(f)`: on the blocking pool, or at once with [`Env::inline`].
    pub async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce() -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        if self.env.inline {
            return f();
        }
        let done = self.env.blocking.run(f).await;
        done.map_err(|e| Error::new("RuntimeError", e.to_string()))?
    }

    /// `_map(items, worker)`: at most [`CONCURRENCY`] workers at a time, results in item order;
    /// the first error (in the order the workers end) drops the others.
    pub async fn map<I, T, F, Fut>(&self, items: Vec<I>, worker: F) -> Result<Vec<T>, Error>
    where
        F: Fn(I) -> Fut,
        Fut: Future<Output = Result<T, Error>> + Send,
        T: Send,
    {
        let semaphore = tokio::sync::Semaphore::new(CONCURRENCY);
        let mut tasks: Vec<Task<'_, T>> = items
            .into_iter()
            .map(|item| {
                let run = worker(item);
                let semaphore = &semaphore;
                let task: Pin<Box<dyn Future<Output = Result<T, Error>> + Send + '_>> =
                    Box::pin(async move {
                        let _permit = semaphore.acquire().await;
                        run.await
                    });
                Some(task)
            })
            .collect();
        let mut results: Vec<Option<T>> = tasks.iter().map(|_| None).collect();
        std::future::poll_fn(|cx| {
            let mut failed = None;
            for (slot, result) in tasks.iter_mut().zip(results.iter_mut()) {
                if let Some(task) = slot
                    && let Poll::Ready(out) = task.as_mut().poll(cx)
                {
                    *slot = None;
                    match out {
                        Ok(value) => *result = Some(value),
                        Err(e) => {
                            failed.get_or_insert(e);
                        }
                    }
                }
            }
            match failed {
                Some(e) => Poll::Ready(Err(e)),
                None if tasks.iter().all(Option::is_none) => Poll::Ready(Ok(())),
                None => Poll::Pending,
            }
        })
        .await?;
        Ok(results.into_iter().flatten().collect())
    }

    fn log(
        &self,
        operation: &str,
        target: &str,
        started: f64,
        _requests: usize,
        error: Option<&Error>,
        reason: String,
    ) {
        (self.env.record)(ProviderRequest {
            source_id: self.source_id.clone(),
            operation: operation.into(),
            transport: "http".into(),
            channel: "direct".into(),
            status: if error.is_some() { "error" } else { "ok" }.into(),
            target: target.into(),
            attempt: Some("1/1".into()),
            duration_ms: Some(((self.env.perf_counter)() - started) * 1000.0),
            reason: Some(reason),
            error: error.map(Error::to_request_error),
            ..ProviderRequest::default()
        });
    }

    /// `catalog()`: the provider's catalog (`{"streets", "address_catalog", "address_refs"?}`).
    pub async fn catalog(&self) -> Result<PyValue, Error> {
        let name = self.provider.name();
        let (started, before) = ((self.env.perf_counter)(), self.requests());
        let result = self.collect_catalog().await;
        let n = self.requests() - before;
        match result {
            Err(e) => {
                self.log(
                    "catalog",
                    self.provider.base_url(),
                    started,
                    n,
                    Some(&e),
                    format!("{name}: не вдалося зібрати довідник адрес"),
                );
                Err(if is_fetch_error(&e) {
                    e
                } else {
                    catalog_error(&format!("{name}: некоректний довідник адрес ({})", e.class))
                })
            }
            Ok(result) => {
                let settlements = match result.get("address_catalog") {
                    Some(PyValue::Dict(map)) => map.len(),
                    _ => 0,
                };
                self.log(
                    "catalog",
                    self.provider.base_url(),
                    started,
                    n,
                    None,
                    format!("{name}: довідник адрес зібрано ({settlements} населених пунктів, {n} запит(ів))"),
                );
                Ok(result)
            }
        }
    }

    /// `lookup(settlement, street, ...)`: the street's houses as `{"raw", "fetched_at",
    /// "request_data", "context"}`.
    pub async fn lookup(
        &self,
        settlement: &str,
        street: &str,
        options: LookupOptions,
    ) -> Result<Lookup, Error> {
        if self.provider.is_table() && options.buildings.is_some() {
            return Err(Error::new(
                "TypeError",
                "TableAddressClient.lookup() got an unexpected keyword argument 'buildings'",
            ));
        }
        let name = self.provider.name();
        let wanted = match options.buildings {
            Some(buildings) if self.provider.targeted_lookup() => {
                let mut wanted: Vec<String> = buildings
                    .iter()
                    .filter(|b| matches!(b, PyValue::Str(_)))
                    .map(|b| clean(Some(b)))
                    .filter(|b| !b.is_empty())
                    .collect();
                wanted.sort();
                wanted.dedup();
                if wanted.is_empty() {
                    return Err(Error::new(
                        "ValueError",
                        "Перелік будинків для перевірки порожній",
                    ));
                }
                Some(wanted)
            }
            _ => None,
        };
        let (started, before) = ((self.env.perf_counter)(), self.requests());
        let target = [settlement, street]
            .iter()
            .filter(|p| !p.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        let refs_fn = self.refs.clone();
        let (s, st) = (settlement.to_string(), street.to_string());
        let refs = self
            .blocking(move || refs_fn(&s, &st))
            .await?
            .unwrap_or_default();
        let raw = match self
            .street(settlement, street, &refs, wanted.as_deref())
            .await
        {
            Ok(raw) => raw,
            Err(e) => {
                let n = self.requests() - before;
                self.log(
                    "address_lookup",
                    &target,
                    started,
                    n,
                    Some(&e),
                    format!("{name}: не вдалося отримати будинки вулиці"),
                );
                return Err(if is_fetch_error(&e) {
                    e
                } else {
                    fetch_error(format!(
                        "{name}: некоректна відповідь сервісу ({})",
                        e.class
                    ))
                });
            }
        };
        let n = self.requests() - before;
        let scope = if wanted.is_some() {
            "вибрані будинки вулиці"
        } else {
            "будинки вулиці"
        };
        let houses = match raw.get("data") {
            Some(PyValue::Dict(map)) => map.len(),
            _ => 0,
        };
        self.log(
            "address_lookup",
            &target,
            started,
            n,
            None,
            format!("{name}: {scope} отримано ({houses}, {n} запит(ів))"),
        );
        let mut fetched_at = (self.env.now)();
        if self.provider.is_table()
            && let Some(table) = &*lock(&self.table)
        {
            fetched_at = table.fetched_at;
        }
        let refs = PyValue::List(refs.into_iter().map(PyValue::Str).collect());
        Ok(Lookup {
            raw,
            fetched_at,
            request_data: PyValue::List(vec![dict(vec![
                ("name", PyValue::Str("refs".into())),
                ("value", refs),
            ])]),
            context: PyValue::Dict(IndexMap::new()),
        })
    }

    /// `_missing()`: the street is not in the stored catalog.
    fn missing(&self) -> PyValue {
        dict(vec![
            ("result", PyValue::Bool(false)),
            ("provider", PyValue::Str(self.provider.name().into())),
            (
                "error",
                PyValue::Str("Вулиці немає в збереженому довіднику постачальника".into()),
            ),
        ])
    }

    /// `aclose()`.
    pub async fn aclose(&self) {
        if let Some((_, client)) = self.client.lock().await.take() {
            client.transport.close();
        }
    }

    /// `_load(force=...)` of a table client: the cached tables while fresh, else a new load.
    async fn load(&self, force: bool) -> Result<Arc<Table>, Error> {
        let _loading = self.loading.lock().await;
        let cached = lock(&self.table).clone();
        if let Some(table) = cached
            && !force
            && (self.env.monotonic)() - table.loaded_at < TABLE_TTL
        {
            return Ok(table);
        }
        let rows = self.table_rows().await?;
        let (catalog, houses) = self.blocking(move || build_table(&rows)).await?;
        let table = Arc::new(Table {
            loaded_at: (self.env.monotonic)(),
            fetched_at: (self.env.now)(),
            catalog: catalog.clone(),
            houses,
        });
        *lock(&self.table) = Some(table.clone());
        *lock(&self.fresh) = (!force).then_some(catalog);
        Ok(table)
    }
}

/// `TableAddressClient._build_table(rows)`: the catalog and a house collector per (settlement
/// label, cleaned street), in first-seen order.
pub fn build_table(rows: &[TableRow]) -> Result<(PyValue, TableHouses), Error> {
    let mut builder = CatalogBuilder::new();
    let value = |s: &str| PyValue::Str(s.to_string());
    for (key, name, qualifier, street, ..) in rows {
        builder.settlement(&value(key), Some(&value(name)), Some(&value(qualifier)));
        builder.street(&value(key), Some(&value(street)), None);
    }
    let catalog = builder.build()?;
    let labels = builder.labels();
    let mut houses: TableHouses = IndexMap::new();
    for (key, _, _, street, names, code, note) in rows {
        let label = labels
            .get(key)
            .ok_or_else(|| Error::new("KeyError", py_text::repr(key)))?;
        let id = (label.clone(), text::clean_text(street));
        let collector = houses.entry(id).or_default();
        let note = note.as_ref().map(|n| value(n));
        for house in names {
            collector.add(
                House::Value(Some(&value(house))),
                code.as_deref(),
                note.as_ref(),
                None,
            );
        }
        if names.is_empty() {
            collector.add(House::Street, code.as_deref(), note.as_ref(), None);
        }
    }
    Ok((catalog, houses))
}
