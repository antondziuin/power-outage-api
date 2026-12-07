//! The typed Rust API of the port of `app/fetchers.py` (GLOSSARY names). Depend with
//! `fetchers-rs = { path = "../fetchers-rs", features = ["port-only"] }`.
//!
//! An exception of the original is a [`ProxyError`] (its class name and `str(exc)`): the HTTP
//! side raises proxy-rs's and httpx's exceptions as they are, the browser side Playwright's
//! (`Error`, `TimeoutError`, `TargetClosedError`, as the CDP client words them), and
//! [`fetch_error`], [`browser_timeout`] and [`parse_error`] make the module's own. The browser
//! side ([`BrowserPool`], [`BrowserFetcher`], ADR-010) runs over the support crate cdp;
//! [`build_fetcher`] reaches it through [`BrowserSide`] ([`Browsers`]).

mod browser;
mod http;

use std::future::Future;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

pub use browser::{
    BrowserEnv, BrowserFetcher, BrowserPool, Browsers, Session, VarsFn, py_dumps, py_value_of,
    py_value_of_serialized,
};
pub use config_rs::port::api::Settings;
pub use http::{FetchEnv, HttpFetcher, PerfCounter};
pub use proxy_rs::port::api::{BoxFuture, LogFn, ProxyError};
pub use py_value::PyValue;
pub use scraper_rs::port::api::SCHEDULE_URL;

/// The variables rebrowser-patches reads, and the values `configure_rebrowser_env` gives them
/// when they are unset or blank: the main-world context id comes from an isolated world and
/// `DOM.resolveNode`, never from `Runtime.enable` (ADR-010).
pub const REBROWSER_DEFAULT_ENV: [(&str, &str); 2] = [
    ("REBROWSER_PATCHES_RUNTIME_FIX_MODE", "addBinding"),
    ("REBROWSER_PATCHES_UTILITY_WORLD_NAME", "util"),
];
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                              (KHTML, like Gecko) Chrome/156.0.0.0 Safari/537.36";
/// The pause of the HTTP fetcher between attempts, times the attempt's number.
pub const HTTP_RETRY_DELAY: f64 = 2.0;
/// Chromium's proxy bypass rule that removes the implicit loopback bypass.
pub const NO_IMPLICIT_PROXY_BYPASS: &str = "<-loopback>";
/// The longest wait for a hung context or browser to close.
pub const CLOSE_TIMEOUT: f64 = 10.0;
/// The longest wait for the browser driver to start.
pub const DRIVER_START_TIMEOUT: f64 = 60.0;
/// The longest wait in the page-load queue (`POWER_BROWSER_CONCURRENCY`).
pub const NAVIGATION_QUEUE_WAIT: f64 = 15.0;
/// The headers of an ordinary browser, which Incapsula does not answer with its stub.
pub const BROWSER_HEADERS: [(&str, &str); 9] = [
    (
        "Accept",
        "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8",
    ),
    (
        "Accept-Language",
        "uk-UA,uk;q=0.9,ru;q=0.8,en-US;q=0.7,en;q=0.6",
    ),
    ("Cache-Control", "no-cache"),
    ("Pragma", "no-cache"),
    ("Sec-Fetch-Dest", "document"),
    ("Sec-Fetch-Mode", "navigate"),
    ("Sec-Fetch-Site", "none"),
    ("Sec-Fetch-User", "?1"),
    ("Upgrade-Insecure-Requests", "1"),
];
/// The page is ready once `DisconSchedule` (a top-level `let` binding of the main world) has
/// its `preset`.
pub const READY_JS: &str = "() => typeof DisconSchedule !== 'undefined' && !!DisconSchedule.preset";
/// `DisconSchedule.messages`, a JS `Map` that the page's markup does not hold, as JSON.
pub const MESSAGES_JS: &str = "() => {
    const m = DisconSchedule.messages;
    if (!m) return [];
    if (m instanceof Map) return Object.fromEntries(m);
    return m;
}";
/// The markers of a failed network connection in a browser error (`browser_connection_failed`).
const CONNECTION_MARKERS: [&str; 7] = [
    "net::ERR_TIMED_OUT",
    "net::ERR_CONNECTION_TIMED_OUT",
    "net::ERR_CONNECTION_REFUSED",
    "net::ERR_NAME_NOT_RESOLVED",
    "net::ERR_ADDRESS_UNREACHABLE",
    "net::ERR_INTERNET_DISCONNECTED",
    "net::ERR_PROXY_CONNECTION_FAILED",
];
/// Characters with `str.isdigit()` that are not `str.isdecimal()` (CPython 3.13, Unicode 15.1;
/// the table of manual-group-override-rs).
#[rustfmt::skip]
const DIGITS: [(u32, u32); 20] = [(0xb2, 0xb3), (0xb9, 0xb9), (0x1369, 0x1371), (0x19da, 0x19da), (0x2070, 0x2070), (0x2074, 0x2079), (0x2080, 0x2089), (0x2460, 0x2468), (0x2474, 0x247c), (0x2488, 0x2490), (0x24ea, 0x24ea), (0x24f5, 0x24fd), (0x24ff, 0x24ff), (0x2776, 0x277e), (0x2780, 0x2788), (0x278a, 0x2792), (0x10a40, 0x10a43), (0x10e60, 0x10e68), (0x11052, 0x1105a), (0x1f100, 0x1f10a)];

/// `FetchError(message)`: the page could not be fetched (a `RuntimeError`).
pub fn fetch_error(message: impl Into<String>) -> ProxyError {
    ProxyError::new("FetchError", message)
}

/// `BrowserTimeout(message)`: a browser operation did not end in time (a `FetchError`).
pub fn browser_timeout(message: impl Into<String>) -> ProxyError {
    ProxyError::new("BrowserTimeout", message)
}

/// scraper's `ParseError(message)` (a `ValueError`): the Incapsula stub instead of the page.
pub fn parse_error(message: impl Into<String>) -> ProxyError {
    ProxyError::new("ParseError", message)
}

/// `isinstance(error, FetchError)`.
pub fn is_fetch_error(error: &ProxyError) -> bool {
    matches!(error.class.as_str(), "FetchError" | "BrowserTimeout")
}

/// The values of the two rebrowser-patches variables after `configure_rebrowser_env()`, with
/// `lookup` reading the environment: a variable that is unset or blank (`str.strip()`) gets its
/// default. The port hands them to its own CDP client instead of changing the process
/// environment.
pub fn rebrowser_env_with(lookup: impl Fn(&str) -> Option<String>) -> Vec<(&'static str, String)> {
    REBROWSER_DEFAULT_ENV
        .iter()
        .map(|&(key, default)| {
            let value = lookup(key).unwrap_or_default();
            let value = if py_text::strip(&value).is_empty() {
                default.to_string()
            } else {
                value
            };
            (key, value)
        })
        .collect()
}

/// [`rebrowser_env_with`] over the process environment.
pub fn rebrowser_env() -> Vec<(&'static str, String)> {
    rebrowser_env_with(|key| std::env::var(key).ok())
}

/// `sanitize_user_agent(agent)`: the `HeadlessChrome/` marker, which rebrowser-patches leaves,
/// written as `Chrome/`; `""` for no agent.
pub fn sanitize_user_agent(agent: Option<&str>) -> String {
    match agent {
        Some(agent) if !agent.is_empty() => {
            py_text::strip(&agent.replace("HeadlessChrome/", "Chrome/")).to_string()
        }
        _ => String::new(),
    }
}

/// `str.isdigit()` of one character.
pub fn is_digit(c: char) -> bool {
    py_text::is_decimal(c) || DIGITS.iter().any(|&(a, b)| (a..=b).contains(&u32::from(c)))
}

/// `default_user_agent(browser)` for a browser whose `version` is `version` (`None`: not a
/// `str`): the Windows Chrome agent of the browser's major version, else [`USER_AGENT`].
pub fn default_user_agent(version: Option<&str>) -> String {
    let version = version.map(py_text::strip).unwrap_or_default();
    if !version.is_empty() {
        let major = version.split('.').next().unwrap_or_default();
        if !major.is_empty() && major.chars().all(is_digit) {
            return format!(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
            );
        }
    }
    USER_AGENT.to_string()
}

/// `browser_connection_failed(error)`: whether the browser's error says the network connection
/// itself failed (a fresh context cannot repair that): a `Page.goto:` `TimeoutError`, or one of
/// Chromium's `net::ERR_*` connection errors in its text.
pub fn browser_connection_failed(error: Option<&ProxyError>) -> bool {
    let Some(error) = error else {
        return false;
    };
    if error.class == "TimeoutError" && error.message.starts_with("Page.goto:") {
        return true;
    }
    CONNECTION_MARKERS
        .iter()
        .any(|marker| error.message.contains(marker))
}

/// `operation_timeout(settings)`: the limit of one browser operation, a little longer than the
/// browser's own timeouts, so it only catches a hang.
pub fn operation_timeout(settings: &Settings) -> f64 {
    settings.browser_timeout + 15.0
}

/// `f"{x:.0f}"`.
pub fn format_0f(x: f64) -> String {
    if x.is_nan() {
        "nan".to_string()
    } else {
        format!("{x:.0}")
    }
}

/// The text of the `BrowserTimeout` that `bounded` raises.
pub fn bounded_message(timeout: f64, what: &str) -> String {
    format!("Браузер не відповів за {} с ({what})", format_0f(timeout))
}

/// `deadline(operation, timeout, error)`: the operation's own result or error, or `error` once
/// `timeout` seconds have passed (the operation is then dropped, which cancels it). A timeout
/// of zero, below zero or NaN still lets the operation run up to its first wait; an infinite or
/// unrepresentably long one never expires. The original also waits up to [`CLOSE_TIMEOUT`] for
/// the cancelled operation's cleanup; a dropped Rust future has finished its cleanup.
pub async fn deadline<T, E>(
    operation: impl Future<Output = Result<T, E>>,
    timeout: f64,
    error: E,
) -> Result<T, E> {
    let limit = if timeout.is_nan() || timeout <= 0.0 {
        Some(Duration::ZERO)
    } else {
        Duration::try_from_secs_f64(timeout).ok()
    };
    match limit {
        Some(limit) => tokio::time::timeout(limit, operation)
            .await
            .unwrap_or(Err(error)),
        None => operation.await,
    }
}

/// `bounded(operation, timeout, what)`: [`deadline`] with a [`browser_timeout`] that names the
/// operation (`content()`, `evaluate()`, `new_context()` and closing have no limit of their own).
pub async fn bounded<T>(
    operation: impl Future<Output = Result<T, ProxyError>>,
    timeout: f64,
    what: &str,
) -> Result<T, ProxyError> {
    let error = browser_timeout(bounded_message(timeout, what));
    deadline(operation, timeout, error).await
}

/// `FetchResult`: the page's HTML and, when the fetcher can read it, `DisconSchedule.messages`
/// from the page's JS context (a list, a dict made from the `Map`, or `None`).
#[derive(Clone, Debug, PartialEq)]
pub struct FetchResult {
    pub html: String,
    pub messages: PyValue,
}

impl FetchResult {
    /// `FetchResult(html)`.
    pub fn new(html: impl Into<String>) -> Self {
        FetchResult {
            html: html.into(),
            messages: PyValue::Null,
        }
    }
}

/// The `Fetcher` protocol: a fetcher of the schedule page (`fetch(url=SCHEDULE_URL)`).
pub trait Fetcher: Send + Sync {
    /// `fetcher.name` (`http`, `browser`, `browser->http`).
    fn name(&self) -> String;
    /// `await fetcher.fetch(url)`.
    fn fetch<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<FetchResult, ProxyError>>;
    /// `await fetcher.aclose()`.
    fn aclose(&self) -> BoxFuture<'_, ()>;
    /// `getattr(fetcher, "settings", None)`.
    fn settings(&self) -> Option<Arc<Settings>> {
        None
    }
    /// `fetcher.settings = settings`; nothing for a fetcher without the attribute.
    fn set_settings(&self, _settings: Arc<Settings>) {}
    /// `fetcher.primary` and `fetcher.secondary`, those it has (`_apply_settings_to_fetcher`).
    fn children(&self) -> Vec<Arc<dyn Fetcher>> {
        Vec::new()
    }
}

/// `obj.settings` of a fetcher or client, which `SourceService.update_proxy` replaces while it
/// lives: [`SettingsCell::get`] reads the current object each time, as the original reads the
/// attribute.
pub struct SettingsCell(RwLock<Arc<Settings>>);

impl SettingsCell {
    pub fn new(settings: Arc<Settings>) -> Self {
        SettingsCell(RwLock::new(settings))
    }

    pub fn get(&self) -> Arc<Settings> {
        Arc::clone(&self.0.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// `obj.settings = settings`.
    pub fn set(&self, settings: Arc<Settings>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = settings;
    }
}

/// The browser side of `build_fetcher`: `BrowserFetcher(settings, browsers, park_idle=...)`, a
/// fetcher with its own context in the shared Chromium (`BrowserPool`). The CDP port of ADR-010
/// implements it; an implementation decides whether its fetchers share one browser (the
/// original's `browsers` argument) or own one each (`browsers=None`).
pub trait BrowserSide: Send + Sync {
    fn browser_fetcher(&self, settings: Arc<Settings>, park_idle: bool) -> Arc<dyn Fetcher>;
    /// The pool `get_active_proxy_pool()` gives the fetchers built beside this side (the
    /// source service's, which it sets as the active pool); `None`: the process global.
    fn pool(&self) -> Option<proxy_pool_rs::port::api::UkrainianProxyPool> {
        None
    }
    /// The environment of the fetchers built beside this side (the source service's: its
    /// clocks, hooks, blocking pool and pool); `None`: each fetcher's own default.
    fn env(&self) -> Option<FetchEnv> {
        None
    }
}

/// `FallbackFetcher(primary, secondary)`: the primary fetcher, and on its failure the secondary;
/// when both fail, a `FetchError` with both errors.
pub struct FallbackFetcher {
    pub primary: Arc<dyn Fetcher>,
    pub secondary: Arc<dyn Fetcher>,
    name: String,
    log: LogFn,
}

impl FallbackFetcher {
    /// With the `dtek.fetcher` log of [`FetchEnv::default`].
    pub fn new(primary: Arc<dyn Fetcher>, secondary: Arc<dyn Fetcher>) -> Self {
        Self::with_log(primary, secondary, FetchEnv::default().log)
    }

    /// With `log` as the `dtek.fetcher` logger.
    pub fn with_log(primary: Arc<dyn Fetcher>, secondary: Arc<dyn Fetcher>, log: LogFn) -> Self {
        let name = format!("{}->{}", primary.name(), secondary.name());
        FallbackFetcher {
            primary,
            secondary,
            name,
            log,
        }
    }
}

impl Fetcher for FallbackFetcher {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn children(&self) -> Vec<Arc<dyn Fetcher>> {
        vec![Arc::clone(&self.primary), Arc::clone(&self.secondary)]
    }

    fn fetch<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<FetchResult, ProxyError>> {
        Box::pin(async move {
            let mut errors = Vec::new();
            for fetcher in [&self.primary, &self.secondary] {
                match fetcher.fetch(url).await {
                    Ok(result) => return Ok(result),
                    Err(e) => {
                        let name = fetcher.name();
                        (self.log)("WARNING", format!("Збирач {name} не впорався: {e}"));
                        errors.push(format!("{name}: {e}"));
                    }
                }
            }
            Err(fetch_error(errors.join("; ")))
        })
    }

    fn aclose(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.primary.aclose().await;
            self.secondary.aclose().await;
        })
    }
}

/// `build_fetcher(settings, browsers)` by `settings.fetcher` (`DTEK_FETCHER`): `http`, `browser`,
/// anything else `browser->http`.
pub fn build_fetcher(
    settings: Arc<Settings>,
    browsers: &dyn BrowserSide,
    env: FetchEnv,
) -> Arc<dyn Fetcher> {
    let mode = py_case::lower(py_text::strip(&settings.fetcher));
    let log = env.log.clone();
    let http: Arc<dyn Fetcher> = Arc::new(HttpFetcher::with_env(settings.clone(), env));
    let park_idle = settings.browser_park_idle;
    match mode.as_str() {
        "http" => http,
        "browser" => browsers.browser_fetcher(settings, park_idle),
        _ => Arc::new(FallbackFetcher::with_log(
            browsers.browser_fetcher(settings, park_idle),
            http,
            log,
        )),
    }
}
