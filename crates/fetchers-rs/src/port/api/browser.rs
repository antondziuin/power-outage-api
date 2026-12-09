//! `BrowserPool` and `BrowserFetcher`: one shared Chromium per service, a context of its own for
//! each fetcher, over the own CDP client of ADR-010 (support crate cdp) in place of
//! rebrowser-playwright.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use cdp::{
    Browser, ContextOptions, JsValue, LaunchArgs, LaunchOptions, MessageLog, Page, WaitUntil,
};
use config_rs::port::api::Settings;
use http_client_rs::port::api::{get_active_proxyhub, required_provider_proxy};
use logs_rs::port::api::{ProviderRequest, infer_source_id};
use proxy_hub_rs::{LoopbackProxyBridge, ProxyHubClient, ProxyHubMode, UpstreamRoute, UsageReport};
use proxy_pool_rs::port::api::{ConfigTimeouts, Exclude, UsageError, get_active_proxy_pool};
use proxy_rs::port::api::{PROXY_RETRY_DELAY, ProxyConfig};
use py_value::{PyInt, PyValue};
use serde_json::Value;
use tokio::sync::{Mutex, MutexGuard, OwnedSemaphorePermit, Semaphore};

use super::{
    BoxFuture, BrowserSide, CLOSE_TIMEOUT, FetchEnv, FetchResult, Fetcher, LogFn, MESSAGES_JS,
    NAVIGATION_QUEUE_WAIT, NO_IMPLICIT_PROXY_BYPASS, ProxyError, READY_JS, SettingsCell, bounded,
    default_user_agent, fetch_error, format_0f, operation_timeout, parse_error, rebrowser_env_with,
    sanitize_user_agent,
};

/// Reads an environment variable.
pub type VarsFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Where the browser comes from: the executable (`None`: chromium-headless-shell of the pinned
/// revision under `PLAYWRIGHT_BROWSERS_PATH`, as the driver finds it), the environment the
/// launch reads (`PLAYWRIGHT_BROWSERS_PATH`, `REBROWSER_PATCHES_*`), a log of every CDP
/// message, and how long the browser may take to start (Playwright's launch timeout).
#[derive(Clone)]
pub struct BrowserEnv {
    pub executable: Option<PathBuf>,
    pub vars: VarsFn,
    pub message_log: Option<MessageLog>,
    pub start_timeout: f64,
    /// Where the stale profiles are swept (rust/app: its tracked pool, routes plan 3.8).
    pub blocking: blocking_pool::BlockingPool,
}

impl Default for BrowserEnv {
    fn default() -> Self {
        BrowserEnv {
            executable: None,
            vars: Arc::new(|name: &str| std::env::var(name).ok()),
            message_log: None,
            start_timeout: 180.0,
            blocking: Default::default(),
        }
    }
}

fn cdp_error(e: cdp::Error) -> ProxyError {
    ProxyError::new(&e.class, e.message)
}

/// Default idle recycle period for the shared Chromium browser (6 hours; `<= 0` disables).
const DEFAULT_BROWSER_RECYCLE_SECONDS: f64 = 21_600.0;

/// Curated zero-false-positive third-party trackers, analytics, ads, chat widgets, and
/// audio/video media extensions blocked when `POWER_BROWSER_BLOCK_THIRD_PARTY_URLS=1`.
/// Uses anchored WHATWG `URLPattern` syntax (`urlPatterns`) so DTEK domains,
/// `/_Incapsula_Resource*`, Imperva/reese84, `.mp4.json`, query substrings, CSS, fonts, and
/// CDNs are never false-blocked.
pub const DEFAULT_BLOCKED_THIRD_PARTY_URLS: &[&str] = &[
    "*://googletagmanager.com:*/*",
    "*://*.googletagmanager.com:*/*",
    "*://google-analytics.com:*/*",
    "*://*.google-analytics.com:*/*",
    "*://analytics.google.com:*/*",
    "*://doubleclick.net:*/*",
    "*://*.doubleclick.net:*/*",
    "*://googlesyndication.com:*/*",
    "*://*.googlesyndication.com:*/*",
    "*://googleadservices.com:*/*",
    "*://*.googleadservices.com:*/*",
    "*://connect.facebook.net:*/*",
    "*://facebook.com:*/tr*",
    "*://*.facebook.com:*/tr*",
    "*://hotjar.com:*/*",
    "*://*.hotjar.com:*/*",
    "*://clarity.ms:*/*",
    "*://*.clarity.ms:*/*",
    "*://mc.yandex.ru:*/*",
    "*://analytics.tiktok.com:*/*",
    "*://*.tiktok.com:*/i18n/pixel/*",
    "*://jivosite.com:*/*",
    "*://*.jivosite.com:*/*",
    "*://binotel.ua:*/*",
    "*://*.binotel.ua:*/*",
    "*://youtube.com:*/embed/*",
    "*://*.youtube.com:*/embed/*",
    "*://*:*/*.mp4",
    "*://*:*/*.webm",
    "*://*:*/*.avi",
    "*://*:*/*.m3u8",
    "*://*:*/*.mp3",
    "*://*:*/*.ogg",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwiftShaderMode {
    Default,
    CompositingOnly,
    Disabled,
}

fn parse_bool_env(raw: Option<&str>) -> bool {
    raw.map(str::trim).is_some_and(|v| {
        v.eq_ignore_ascii_case("1")
            || v.eq_ignore_ascii_case("true")
            || v.eq_ignore_ascii_case("yes")
            || v.eq_ignore_ascii_case("on")
    })
}

fn parse_swiftshader_mode(raw: Option<&str>) -> SwiftShaderMode {
    let Some(v) = raw.map(str::trim) else {
        return SwiftShaderMode::Default;
    };
    if v.eq_ignore_ascii_case("compositing") {
        SwiftShaderMode::CompositingOnly
    } else if v.eq_ignore_ascii_case("1")
        || v.eq_ignore_ascii_case("true")
        || v.eq_ignore_ascii_case("on")
        || v.eq_ignore_ascii_case("yes")
        || v.eq_ignore_ascii_case("full")
    {
        SwiftShaderMode::Disabled
    } else {
        SwiftShaderMode::Default
    }
}

fn parse_max_old_space_mb(raw: Option<&str>) -> Option<u32> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty())?;
    let val = trimmed.parse::<u32>().ok()?;
    (64..=4096).contains(&val).then_some(val)
}

fn parse_recycle_seconds(raw: Option<&str>) -> Option<Duration> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Duration::try_from_secs_f64(DEFAULT_BROWSER_RECYCLE_SECONDS).ok();
    };
    match trimmed.parse::<f64>() {
        Ok(secs) if secs.is_finite() && secs > 0.0 => Duration::try_from_secs_f64(secs).ok(),
        Ok(_) => None,
        Err(_) => Duration::try_from_secs_f64(DEFAULT_BROWSER_RECYCLE_SECONDS).ok(),
    }
}

fn parse_idle_shutdown_seconds(raw: Option<&str>) -> Option<Duration> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.parse::<f64>() {
        Ok(secs) if secs.is_finite() && secs >= 30.0 => Duration::try_from_secs_f64(secs).ok(),
        _ => None,
    }
}

/// RAII lease tracking one live `BrowserContext` against the `BrowserPool` generation it was
/// opened in, so graceful browser recycling never interrupts an in-use context.
pub struct BrowserLease {
    active_contexts: Arc<AtomicUsize>,
    last_active: Arc<std::sync::Mutex<Instant>>,
    released: bool,
}

impl BrowserLease {
    fn release_is_idle(mut self) -> bool {
        self.released = true;
        *self.last_active.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        self.active_contexts.fetch_sub(1, Ordering::AcqRel) <= 1
    }
}

impl Drop for BrowserLease {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            *self.last_active.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
            self.active_contexts.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

struct PoolSlot {
    browser: Option<Arc<Browser>>,
    launched_at: Option<Instant>,
    last_active: Arc<std::sync::Mutex<Instant>>,
    active_contexts: Arc<AtomicUsize>,
}

impl Default for PoolSlot {
    fn default() -> Self {
        PoolSlot {
            browser: None,
            launched_at: None,
            last_active: Arc::new(std::sync::Mutex::new(Instant::now())),
            active_contexts: Arc::new(AtomicUsize::new(0)),
        }
    }
}

/// `BrowserPool(settings)`: one headless Chromium for the whole service; fetchers open their
/// contexts in it.
pub struct BrowserPool {
    settings: Option<Arc<Settings>>,
    env: BrowserEnv,
    log: LogFn,
    browser: Mutex<PoolSlot>,
    slots: Option<Arc<Semaphore>>,
    /// Whether the profiles of dead owners were swept (before the first launch).
    swept: AtomicBool,
    dispose_on_park: bool,
    recycle_after: Option<Duration>,
    idle_shutdown_after: Option<Duration>,
    swiftshader_mode: SwiftShaderMode,
    block_third_party_urls: bool,
    max_old_space_mb: Option<u32>,
    bridge: std::sync::RwLock<Option<LoopbackProxyBridge>>,
    bridge_mode_lock: Arc<tokio::sync::RwLock<()>>,
    proxy_hub: std::sync::RwLock<Option<Arc<ProxyHubClient>>>,
}

impl BrowserPool {
    /// With [`BrowserEnv::default`] and the `dtek.fetcher` log of [`FetchEnv::default`].
    pub fn new(settings: Option<Arc<Settings>>) -> Self {
        Self::with_env(settings, BrowserEnv::default(), FetchEnv::default().log)
    }

    pub fn with_env(settings: Option<Arc<Settings>>, env: BrowserEnv, log: LogFn) -> Self {
        let limit = settings.as_ref().map_or(0, |s| s.browser_concurrency);
        let dispose_on_park =
            parse_bool_env((env.vars)("POWER_BROWSER_DISPOSE_ON_PARK").as_deref());
        let recycle_after =
            parse_recycle_seconds((env.vars)("POWER_BROWSER_RECYCLE_SECONDS").as_deref());
        let idle_shutdown_after = parse_idle_shutdown_seconds(
            (env.vars)("POWER_BROWSER_IDLE_SHUTDOWN_SECONDS").as_deref(),
        );
        let swiftshader_mode =
            parse_swiftshader_mode((env.vars)("POWER_BROWSER_DISABLE_SWIFTSHADER").as_deref());
        let block_third_party_urls =
            parse_bool_env((env.vars)("POWER_BROWSER_BLOCK_THIRD_PARTY_URLS").as_deref());
        let max_old_space_mb =
            parse_max_old_space_mb((env.vars)("POWER_BROWSER_MAX_OLD_SPACE_MB").as_deref());
        BrowserPool {
            slots: (limit > 0).then(|| Arc::new(Semaphore::new(limit as usize))),
            settings,
            env,
            log,
            browser: Mutex::new(PoolSlot::default()),
            swept: AtomicBool::new(false),
            dispose_on_park,
            recycle_after,
            idle_shutdown_after,
            swiftshader_mode,
            block_third_party_urls,
            max_old_space_mb,
            bridge: std::sync::RwLock::new(None),
            bridge_mode_lock: Arc::new(tokio::sync::RwLock::new(())),
            proxy_hub: std::sync::RwLock::new(None),
        }
    }

    pub(crate) fn bridge_mode_lock(&self) -> &Arc<tokio::sync::RwLock<()>> {
        &self.bridge_mode_lock
    }

    /// Attaches (or clears) a per-pool `ProxyHubClient` (falls back to process-wide ProxyHub).
    pub fn set_proxy_hub(&self, hub: Option<Arc<ProxyHubClient>>) {
        let mut guard = self.proxy_hub.write().unwrap_or_else(|e| e.into_inner());
        *guard = hub;
    }

    pub fn proxy_hub(&self) -> Option<Arc<ProxyHubClient>> {
        self.proxy_hub
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Attaches (or clears) a local loopback proxy bridge for dynamic HomeProxy/ProxyHub routing.
    pub fn set_bridge(&self, bridge: Option<LoopbackProxyBridge>) {
        let mut guard = self.bridge.write().unwrap_or_else(|e| e.into_inner());
        *guard = bridge;
    }

    /// Returns the attached loopback proxy bridge, if any.
    pub fn bridge(&self) -> Option<LoopbackProxyBridge> {
        self.bridge
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Returns the live Chromium main process PID, if launched and connected.
    pub async fn browser_pid(&self) -> Option<u32> {
        let browser = {
            let slot = self.browser.lock().await;
            slot.browser.clone()
        }?;
        browser.process_info().await.and_then(|(pid, _)| pid)
    }

    /// Whether a live Chromium instance is currently running in this pool.
    pub async fn is_running(&self) -> bool {
        let slot = self.browser.lock().await;
        slot.browser.as_ref().is_some_and(|b| b.is_connected())
    }

    /// Closes the shared browser immediately if zero contexts are active (used by RSS watermark
    /// recycle and Admin UI manual recycle). Returns `true` if a running browser was recycled.
    pub async fn recycle_if_idle_now(&self) -> bool {
        let mut slot = self.browser.lock().await;
        if slot.browser.is_some() && slot.active_contexts.load(Ordering::Acquire) == 0 {
            log::info!(target: "dtek.fetcher", "Chromium: примусовий перезапуск у простої");
            (self.log)("INFO", "Chromium: примусовий перезапуск у простої".into());
            self.close_locked(&mut slot).await;
            return true;
        }
        false
    }

    /// Whether `park_locked` should dispose the page + context (after snapshotting cookies)
    /// instead of keeping an idle `about:blank` renderer alive (`POWER_BROWSER_DISPOSE_ON_PARK`).
    pub fn dispose_on_park(&self) -> bool {
        self.dispose_on_park
    }

    /// Anchored WHATWG `URLPattern` rules passed to CDP `Network.setBlockedURLs` (`urlPatterns`)
    /// when `POWER_BROWSER_BLOCK_THIRD_PARTY_URLS` is enabled (empty by default).
    pub fn blocked_urls(&self) -> Vec<String> {
        if self.block_third_party_urls {
            DEFAULT_BLOCKED_THIRD_PARTY_URLS
                .iter()
                .map(|pattern| (*pattern).to_string())
                .collect()
        } else {
            Vec::new()
        }
    }

    /// Number of active leased contexts currently pinned to the live browser instance.
    pub async fn active_contexts(&self) -> usize {
        self.browser
            .lock()
            .await
            .active_contexts
            .load(Ordering::Acquire)
    }

    fn is_recycle_due(&self, slot: &PoolSlot) -> bool {
        self.recycle_after.is_some_and(|after| {
            slot.launched_at
                .is_some_and(|launched| launched.elapsed() >= after)
        })
    }

    fn is_idle_shutdown_due(&self, slot: &PoolSlot) -> bool {
        self.idle_shutdown_after.is_some_and(|after| {
            slot.last_active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .elapsed()
                >= after
        })
    }

    /// `async with browsers.navigation()`: a page-load slot (`POWER_BROWSER_CONCURRENCY`),
    /// waited for at most [`NAVIGATION_QUEUE_WAIT`] seconds; after that the load goes without.
    pub async fn navigation(&self) -> Option<OwnedSemaphorePermit> {
        let slots = self.slots.clone()?;
        let wait = Duration::from_secs_f64(NAVIGATION_QUEUE_WAIT);
        match tokio::time::timeout(wait, slots.acquire_owned()).await {
            Ok(Ok(permit)) => Some(permit),
            _ => {
                (self.log)(
                    "DEBUG",
                    format!(
                        "Черга завантажень Chromium зайнята понад {} с — завантаження без черги",
                        format_0f(NAVIGATION_QUEUE_WAIT)
                    ),
                );
                None
            }
        }
    }

    /// `await browsers.browser()`: the live browser; launched on the first call and after a
    /// crash (or idle recycle).
    pub async fn browser(&self) -> Result<Arc<Browser>, ProxyError> {
        let mut slot = self.browser.lock().await;
        self.ensure_browser_locked(&mut slot).await
    }

    /// Acquires the live browser together with an RAII [`BrowserLease`] that blocks idle
    /// recycling until the caller's context has closed.
    pub async fn acquire(&self) -> Result<(Arc<Browser>, BrowserLease), ProxyError> {
        let mut slot = self.browser.lock().await;
        let browser = self.ensure_browser_locked(&mut slot).await?;
        *slot.last_active.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        slot.active_contexts.fetch_add(1, Ordering::AcqRel);
        let lease = BrowserLease {
            active_contexts: slot.active_contexts.clone(),
            last_active: slot.last_active.clone(),
            released: false,
        };
        Ok((browser, lease))
    }

    /// Closes the shared browser if its recycle age or idle-shutdown age has elapsed and zero
    /// contexts are active.
    pub async fn recycle_if_idle(&self) {
        if self.recycle_after.is_none() && self.idle_shutdown_after.is_none() {
            return;
        }
        let mut slot = self.browser.lock().await;
        if slot.browser.is_some() && slot.active_contexts.load(Ordering::Acquire) == 0 {
            if self.is_recycle_due(&slot) {
                log::info!(target: "dtek.fetcher", "Chromium: плановий перезапуск після простою");
                (self.log)("INFO", "Chromium: плановий перезапуск після простою".into());
                self.close_locked(&mut slot).await;
            } else if self.is_idle_shutdown_due(&slot) {
                log::info!(target: "dtek.fetcher", "Chromium: зупинка локального браузера через тривалий простій");
                (self.log)(
                    "INFO",
                    "Chromium: зупинка локального браузера через тривалий простій".into(),
                );
                self.close_locked(&mut slot).await;
            }
        }
    }

    async fn ensure_browser_locked(
        &self,
        slot: &mut MutexGuard<'_, PoolSlot>,
    ) -> Result<Arc<Browser>, ProxyError> {
        if let Some(browser) = slot.browser.as_ref().filter(|b| b.is_connected()) {
            if self.is_recycle_due(slot) && slot.active_contexts.load(Ordering::Acquire) == 0 {
                log::info!(target: "dtek.fetcher", "Chromium: плановий перезапуск після простою");
                (self.log)("INFO", "Chromium: плановий перезапуск після простою".into());
            } else {
                return Ok(browser.clone());
            }
        }
        self.close_locked(slot).await;
        let vars = self.env.vars.clone();
        let rebrowser = rebrowser_env_with(|k| vars(k));
        let world = rebrowser
            .iter()
            .find(|(k, _)| *k == "REBROWSER_PATCHES_UTILITY_WORLD_NAME")
            .map_or("util".to_string(), |(_, v)| v.clone());
        let executable = match self.env.executable.clone() {
            Some(path) => path,
            None => {
                let vars_for_resolve = vars.clone();
                self.env
                    .blocking
                    .run(move || cdp::resolve_headless_shell(|k| vars_for_resolve(k)))
                    .await
                    .map_err(|e| ProxyError::new("RuntimeError", e.to_string()))?
            }
        };
        let options = LaunchOptions {
            executable,
            launch: self.launch_args()?,
            utility_world: if world == "0" {
                format!("__playwright_utility_world_{}", hex_id())
            } else {
                world
            },
            message_log: self.env.message_log.clone(),
            start_timeout: Duration::try_from_secs_f64(self.env.start_timeout)
                .unwrap_or(Duration::from_secs(180)),
        };
        if !self.swept.swap(true, Ordering::SeqCst) {
            // Profiles a service left when it ended without running destructors (its browser
            // ended with it, see cdp's launch); the original's Playwright profiles leave no such
            // folders behind.
            let swept = self.env.blocking.run(cdp::sweep_stale_profiles).await;
            if let Ok(count @ 1..) = swept {
                log::debug!("removed {count} stale browser profiles");
            }
        }
        let browser = Browser::launch(options).await.map_err(cdp_error)?;
        slot.browser = Some(browser.clone());
        slot.launched_at = Some(Instant::now());
        slot.active_contexts = Arc::new(AtomicUsize::new(0));
        Ok(browser)
    }

    /// What `browser()` hands `chromium.launch`: the arguments (images off unless
    /// `POWER_BROWSER_IMAGES`; with a mandatory proxy no QUIC, no non-proxied WebRTC UDP and no
    /// local name resolution) and the launch proxy (`<-loopback>` bypassed by nothing).
    pub fn launch_args(&self) -> Result<LaunchArgs, ProxyError> {
        let vars = self.env.vars.clone();
        let mut args: Vec<String> = [
            "--no-sandbox",
            "--disable-dev-shm-usage",
            "--disable-blink-features=AutomationControlled",
            "--disable-gpu",
        ]
        .map(String::from)
        .to_vec();
        if !self.settings.as_ref().is_some_and(|s| s.browser_images) {
            args.push("--blink-settings=imagesEnabled=false".into());
        }
        match self.swiftshader_mode {
            SwiftShaderMode::Default => {}
            SwiftShaderMode::CompositingOnly => {
                args.push("--disable-gpu-compositing".into());
            }
            SwiftShaderMode::Disabled => {
                args.push("--disable-software-rasterizer".into());
                args.push("--disable-gpu-compositing".into());
            }
        }
        if let Some(mb) = self.max_old_space_mb {
            args.push(format!("--js-flags=--max-old-space-size={mb}"));
        }
        let mut proxy = None;
        if let Some(bridge) = self.bridge() {
            proxy = Some(
                proxy_settings(
                    &[("server".to_string(), bridge.proxy_url())],
                    Some(NO_IMPLICIT_PROXY_BYPASS),
                )
                .normalized()
                .map_err(cdp_error)?,
            );
            args.extend([
                "--disable-quic".to_string(),
                "--force-webrtc-ip-handling-policy=disable_non_proxied_udp".to_string(),
                "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1".to_string(),
            ]);
        } else if let Some(config) = required_provider_proxy(self.settings.as_deref())? {
            proxy = Some(
                proxy_settings(
                    &config.playwright_proxy("http")?,
                    Some(NO_IMPLICIT_PROXY_BYPASS),
                )
                .normalized()
                .map_err(cdp_error)?,
            );
            args.extend([
                "--disable-quic".to_string(),
                "--force-webrtc-ip-handling-policy=disable_non_proxied_udp".to_string(),
                format!(
                    "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE {}",
                    config.host
                ),
            ]);
        }
        Ok(LaunchArgs {
            args,
            proxy,
            webdriver_fix: vars("REBROWSER_PATCHES_WEBDRIVER_FIX").as_deref() != Some("0"),
        })
    }

    /// `await browsers.discard(browser)`: closes a hung browser unless it was replaced already.
    pub async fn discard(&self, browser: &Arc<Browser>) {
        let mut slot = self.browser.lock().await;
        if slot
            .browser
            .as_ref()
            .is_some_and(|b| Arc::ptr_eq(b, browser))
        {
            (self.log)(
                "WARNING",
                "Спільний Chromium не відповідає — перезапуск".into(),
            );
            self.close_locked(&mut slot).await;
        }
    }

    /// `await browsers.aclose()`.
    pub async fn aclose(&self) {
        let mut slot = self.browser.lock().await;
        self.close_locked(&mut slot).await;
    }

    async fn close_locked(&self, slot: &mut MutexGuard<'_, PoolSlot>) {
        let Some(browser) = slot.browser.take() else {
            return;
        };
        slot.launched_at = None;
        slot.active_contexts = Arc::new(AtomicUsize::new(0));
        let limit = Duration::from_secs_f64(CLOSE_TIMEOUT);
        // `Browser::close(limit)` splits `limit` between CDP `Browser.close` and graceful
        // process exit, then kills the process tree and cleans up the profile. Give the outer
        // timeout headroom so a hung browser's force-kill + reap step is never cancelled.
        let outer = limit + Duration::from_secs(5);
        if tokio::time::timeout(outer, browser.close(limit))
            .await
            .is_err()
        {
            (self.log)(
                "WARNING",
                format!(
                    "Chromium: браузер не закрився за {} с — процес може лишитися",
                    format_0f(CLOSE_TIMEOUT)
                ),
            );
        }
    }
}

static IDS: AtomicU64 = AtomicU64::new(0);

/// 32 hex digits that differ on every call (`uuid4().hex` of the temporary file's name).
fn hex_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for _ in 0..2 {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(IDS.fetch_add(1, Ordering::SeqCst));
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

/// A `playwright_proxy(...)` dict as the proxy option of the CDP client.
fn proxy_settings(options: &[(String, String)], bypass: Option<&str>) -> cdp::ProxySettings {
    let get = |k: &str| {
        options
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.clone())
    };
    cdp::ProxySettings {
        server: get("server").unwrap_or_default(),
        bypass: get("bypass").or(bypass.map(str::to_string)),
        username: get("username"),
        password: get("password"),
    }
}

struct ParkedCookies {
    host: String,
    saved_at: SystemTime,
    cookies: Vec<Value>,
    proxy: Option<String>,
    proxy_auth: Option<(String, String)>,
}

/// The state `BrowserFetcher._lock` guards: the browser of the context, the context, its page,
/// the proxy of the live context and the proxy the next context should use.
#[derive(Default)]
pub struct Session {
    browser: Option<Arc<Browser>>,
    context: Option<Arc<cdp::Context>>,
    page: Option<Arc<Page>>,
    lease: Option<BrowserLease>,
    parked_cookies: Option<ParkedCookies>,
    active_proxy: Option<String>,
    desired_proxy: Option<String>,
    desired_proxy_options: Option<Vec<(String, String)>>,
    active_proxy_auth: Option<(String, String)>,
}

impl Session {
    /// `fetcher._page`.
    pub fn page(&self) -> Option<Arc<Page>> {
        self.page.clone()
    }

    /// `fetcher._context`.
    pub fn context(&self) -> Option<Arc<cdp::Context>> {
        self.context.clone()
    }

    /// `fetcher._using_proxy`.
    pub fn using_proxy(&self) -> bool {
        self.active_proxy.is_some()
    }

    /// `fetcher._active_proxy`: the proxy server of the live context (`None`: direct).
    pub fn active_proxy(&self) -> Option<&str> {
        self.active_proxy.as_deref()
    }

    /// `fetcher._active_proxy_auth`: the `(username, password)` of the live context's proxy,
    /// `None` without credentials.
    pub fn active_proxy_auth(&self) -> Option<(&str, &str)> {
        self.active_proxy_auth
            .as_ref()
            .map(|(user, password)| (user.as_str(), password.as_str()))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(FileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

#[derive(Default)]
struct SavedStateCache {
    state_path: Option<PathBuf>,
    state_payload: Option<String>,
    state_stamp: Option<FileStamp>,
    meta_path: Option<PathBuf>,
    meta_payload: Option<String>,
    meta_stamp: Option<FileStamp>,
    meta_page_session: Option<String>,
    saved_at: Option<Instant>,
    saved_page_session: Option<String>,
}

/// `BrowserFetcher(settings, browsers, park_idle=...)`: its own context in the shared Chromium;
/// the context and its page are kept between polls.
pub struct BrowserFetcher {
    pub settings: SettingsCell,
    park_idle: bool,
    own_browsers: bool,
    browsers: Arc<BrowserPool>,
    env: FetchEnv,
    session: Mutex<Session>,
    /// The live context's proxy and its credentials, readable without the session's lock (the
    /// original reads `_active_proxy` and `_active_proxy_auth` as plain attributes).
    proxy_now: std::sync::Mutex<ActiveProxy>,
    /// Leaf cache avoiding redundant `<host>.json` / `<host>.metadata.json` disk writes and
    /// `navigator.userAgent` evaluations when nothing changed since the last save.
    last_saved: std::sync::Mutex<SavedStateCache>,
}

type ActiveProxy = (Option<String>, Option<(String, String)>);

/// One provider-log entry of the browser (`operation="schedule"`, `transport="browser"`).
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

fn redacted(config: &ProxyConfig, error: ProxyError) -> ProxyError {
    let safe = config.redact_text(&error.message);
    if safe != error.message {
        fetch_error(safe)
    } else {
        error
    }
}

/// A value the page returned, as Python Playwright hands it over.
pub fn py_value_of(value: &JsValue) -> PyValue {
    match value {
        JsValue::Undefined => PyValue::Null,
        JsValue::Unserializable(text) => match text.as_str() {
            "NaN" => PyValue::Float(f64::NAN),
            "Infinity" => PyValue::Float(f64::INFINITY),
            "-Infinity" => PyValue::Float(f64::NEG_INFINITY),
            "-0" => PyValue::Float(-0.0),
            big => py_value::int_from_str(big.trim_end_matches('n'))
                .map_or(PyValue::Null, PyValue::Int),
        },
        JsValue::Json(v) => from_json(v),
    }
}

/// What `cdp::Page::evaluate_serialized` returned (Playwright's in-page serialization), as
/// Python Playwright hands it over: the driver parses it (`parseEvaluationResultValue`),
/// serializes it again for the client (`serializeResult`) and the client's `parse_value` reads
/// that. A number is an `int` when the driver's JSON writes it without a fraction or exponent.
/// Python types `PyValue` has no variant for become the nearest value: a Date its ISO text (an
/// invalid one the epoch's, as the driver's `new Date(null)`; Python: `datetime`), a URL its
/// text (Python: `urlparse(...)`), an Error its message and a RegExp its source (Python: an
/// `Error` and an `re.Pattern`); a reference back into a container being read (a cycle) is
/// `None` (Python: the container itself).
pub fn py_value_of_serialized(value: &Value) -> PyValue {
    let referenced = collect_referenced_ids(value);
    let mut refs = if referenced.is_empty() {
        HashMap::new()
    } else {
        HashMap::with_capacity(referenced.len())
    };
    serialized(value, &referenced, &mut refs)
}

fn collect_referenced_ids(root: &Value) -> HashSet<u64> {
    let mut referenced = HashSet::new();
    let mut stack = vec![root];
    while let Some(v) = stack.pop() {
        let Value::Object(o) = v else {
            continue;
        };
        if let Some(r) = o.get("ref").and_then(Value::as_u64) {
            referenced.insert(r);
            continue;
        }
        if let Some(items) = o.get("a").and_then(Value::as_array) {
            stack.extend(items.iter());
        } else if let Some(items) = o.get("o").and_then(Value::as_array) {
            for item in items {
                if let Some(child) = item.get("v") {
                    stack.push(child);
                }
            }
        }
    }
    referenced
}

enum SerFrame<'a> {
    Enter(&'a Value),
    FinishArray(u64, usize),
    FinishObject(u64, Vec<&'a str>),
}

fn serialized(
    root: &Value,
    referenced: &HashSet<u64>,
    refs: &mut HashMap<u64, Option<PyValue>>,
) -> PyValue {
    let mut frames = vec![SerFrame::Enter(root)];
    let mut out: Vec<PyValue> = Vec::new();
    while let Some(frame) = frames.pop() {
        match frame {
            SerFrame::FinishArray(id, len) => {
                let list = PyValue::List(out.split_off(out.len() - len));
                if referenced.contains(&id) {
                    refs.insert(id, Some(list.clone()));
                }
                out.push(list);
            }
            SerFrame::FinishObject(id, keys) => {
                let vals = out.split_off(out.len() - keys.len());
                let dict = PyValue::Dict(
                    keys.into_iter()
                        .zip(vals)
                        .map(|(k, v)| (k.to_string(), v))
                        .collect(),
                );
                if referenced.contains(&id) {
                    refs.insert(id, Some(dict.clone()));
                }
                out.push(dict);
            }
            SerFrame::Enter(v) => {
                let Value::Object(o) = v else {
                    out.push(plain(v));
                    continue;
                };
                let id = o.get("id").and_then(Value::as_u64).unwrap_or_default();
                if let Some(r) = o.get("ref") {
                    let found = r.as_u64().and_then(|r| refs.get(&r).cloned().flatten());
                    out.push(found.unwrap_or(PyValue::Null));
                    continue;
                }
                if let Some(tag) = o.get("v") {
                    out.push(match tag.as_str() {
                        Some("NaN") => PyValue::Float(f64::NAN),
                        Some("Infinity") => PyValue::Float(f64::INFINITY),
                        Some("-Infinity") => PyValue::Float(f64::NEG_INFINITY),
                        Some("-0") => PyValue::Float(-0.0),
                        _ => PyValue::Null,
                    });
                    continue;
                }
                if let Some(date) = o.get("d") {
                    let text = date.as_str().unwrap_or("1970-01-01T00:00:00.000Z");
                    out.push(PyValue::Str(text.to_string()));
                    continue;
                }
                if let Some(text) = o.get("u").and_then(Value::as_str) {
                    out.push(PyValue::Str(text.to_string()));
                    continue;
                }
                if let Some(text) = o.get("bi").and_then(Value::as_str) {
                    out.push(py_value::int_from_str(text).map_or(PyValue::Null, PyValue::Int));
                    continue;
                }
                if let Some(error) = o.get("e") {
                    out.push(PyValue::Str(
                        error["m"].as_str().unwrap_or_default().to_string(),
                    ));
                    continue;
                }
                if let Some(regex) = o.get("r") {
                    out.push(PyValue::Str(
                        regex["p"].as_str().unwrap_or_default().to_string(),
                    ));
                    continue;
                }
                if let Some(items) = o.get("a").and_then(Value::as_array) {
                    if referenced.contains(&id) {
                        refs.insert(id, None);
                    }
                    frames.push(SerFrame::FinishArray(id, items.len()));
                    for item in items.iter().rev() {
                        frames.push(SerFrame::Enter(item));
                    }
                    continue;
                }
                if let Some(items) = o.get("o").and_then(Value::as_array) {
                    if referenced.contains(&id) {
                        refs.insert(id, None);
                    }
                    let kept: Vec<(&str, &Value)> = items
                        .iter()
                        .filter_map(|item| {
                            let key = item["k"].as_str().unwrap_or_default();
                            // The driver's parser skips it (`result[k] = ...` would set the prototype).
                            (key != "__proto__").then_some((key, &item["v"]))
                        })
                        .collect();
                    let keys: Vec<&str> = kept.iter().map(|(k, _)| *k).collect();
                    frames.push(SerFrame::FinishObject(id, keys));
                    for (_, child) in kept.into_iter().rev() {
                        frames.push(SerFrame::Enter(child));
                    }
                    continue;
                }
                if let Some(array) = o.get("ta") {
                    out.push(typed_array(array));
                    continue;
                }
                // A Map or Set (only with the extended serialization) and an ArrayBuffer reach the
                // client as objects without own keys; a handle that is not there is `undefined`.
                if ["m", "s", "ab"].iter().any(|k| o.contains_key(*k)) {
                    out.push(PyValue::Dict(Default::default()));
                    continue;
                }
                if ["h", "fn"].iter().any(|k| o.contains_key(*k)) {
                    out.push(PyValue::Null);
                    continue;
                }
                out.push(plain(v));
            }
        }
    }
    out.pop().unwrap_or(PyValue::Null)
}

/// A JS number as the client reads the driver's JSON: an `int` when `JSON.stringify` writes no
/// fraction and no exponent (an integral value below 1e21, with the shortest digits that read
/// back as the same double, as Rust's `Display` writes them), else a `float`.
fn js_number(f: f64) -> PyValue {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e21 {
        return py_value::int_from_str(&format!("{f}")).map_or(PyValue::Float(f), PyValue::Int);
    }
    PyValue::Float(f)
}

enum JsonFrame<'a> {
    Enter(&'a Value),
    FinishArray(usize),
    FinishObject(Vec<&'a str>),
}

fn json_to_py(root: &Value, js_numbers: bool) -> PyValue {
    let mut frames = vec![JsonFrame::Enter(root)];
    let mut out: Vec<PyValue> = Vec::new();
    while let Some(frame) = frames.pop() {
        match frame {
            JsonFrame::FinishArray(len) => {
                let items = out.split_off(out.len() - len);
                out.push(PyValue::List(items));
            }
            JsonFrame::FinishObject(keys) => {
                let vals = out.split_off(out.len() - keys.len());
                out.push(PyValue::Dict(
                    keys.into_iter()
                        .zip(vals)
                        .map(|(k, v)| (k.to_string(), v))
                        .collect(),
                ));
            }
            JsonFrame::Enter(v) => match v {
                Value::Null => out.push(PyValue::Null),
                Value::Bool(b) => out.push(PyValue::Bool(*b)),
                Value::Number(n) if js_numbers => {
                    out.push(js_number(n.as_f64().unwrap_or(f64::NAN)));
                }
                Value::Number(n) => out.push(match (n.as_i64(), n.as_u64()) {
                    (Some(i), _) => PyValue::Int(PyInt::Small(i)),
                    (None, Some(u)) => py_value::int_from_str(&u.to_string())
                        .map_or(PyValue::Float(u as f64), PyValue::Int),
                    _ => PyValue::Float(n.as_f64().unwrap_or(f64::NAN)),
                }),
                Value::String(s) => out.push(PyValue::Str(s.clone())),
                Value::Array(items) => {
                    frames.push(JsonFrame::FinishArray(items.len()));
                    for item in items.iter().rev() {
                        frames.push(JsonFrame::Enter(item));
                    }
                }
                Value::Object(map) => {
                    let keys: Vec<&str> = map.keys().map(String::as_str).collect();
                    frames.push(JsonFrame::FinishObject(keys));
                    for (_, item) in map.iter().rev() {
                        frames.push(JsonFrame::Enter(item));
                    }
                }
            },
        }
    }
    out.pop().unwrap_or(PyValue::Null)
}

/// A value the driver passes on as it is: JSON with the driver's number rule.
fn plain(v: &Value) -> PyValue {
    json_to_py(v, true)
}

/// A typed array (`{"b": base64, "k": kind}`) as the client's `struct.unpack` gives it.
fn typed_array(array: &Value) -> PyValue {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(array["b"].as_str().unwrap_or_default())
        .unwrap_or_default();
    let kind = array["k"].as_str().unwrap_or_default();
    let size = match kind {
        "i8" | "ui8" | "ui8c" => 1,
        "i16" | "ui16" => 2,
        "i32" | "ui32" | "f32" => 4,
        _ => 8,
    };
    let items = bytes.chunks_exact(size).map(|c| {
        let mut word = [0u8; 8];
        word[..size].copy_from_slice(c);
        let bits = u64::from_le_bytes(word);
        let int = |i: i64| PyValue::Int(PyInt::Small(i));
        match kind {
            "i8" => int(i64::from(i8::from_le_bytes([c[0]]))),
            "i16" => int(i64::from(i16::from_le_bytes([c[0], c[1]]))),
            "i32" => int(i64::from(i32::from_le_bytes([c[0], c[1], c[2], c[3]]))),
            "f32" => PyValue::Float(f64::from(f32::from_le_bytes([c[0], c[1], c[2], c[3]]))),
            "f64" => PyValue::Float(f64::from_le_bytes(word)),
            "bi64" => int(i64::from_le_bytes(word)),
            _ => i64::try_from(bits).map_or_else(
                |_| py_value::int_from_str(&bits.to_string()).map_or(PyValue::Null, PyValue::Int),
                int,
            ),
        }
    });
    PyValue::List(items.collect())
}

fn from_json(v: &Value) -> PyValue {
    json_to_py(v, false)
}

/// `json.dumps(value)` (default separators, `ensure_ascii=True`) of a JSON value.
pub fn py_dumps(v: &Value) -> String {
    let mut out = String::new();
    dump(v, &mut out);
    out
}

enum DumpPiece<'a> {
    Value(&'a Value),
    Key(&'a str, bool),
    Sep(&'static str),
    Close(char),
}

fn dump(root: &Value, out: &mut String) {
    let mut todo = vec![DumpPiece::Value(root)];
    while let Some(piece) = todo.pop() {
        match piece {
            DumpPiece::Key(k, first) => {
                if !first {
                    out.push_str(", ");
                }
                py_codecs::json::json_str(k, out);
                out.push_str(": ");
            }
            DumpPiece::Sep(sep) => out.push_str(sep),
            DumpPiece::Close(c) => out.push(c),
            DumpPiece::Value(v) => match v {
                Value::Null => out.push_str("null"),
                Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
                Value::Number(n) => match (n.as_i64(), n.as_u64()) {
                    (Some(i), _) => out.push_str(&i.to_string()),
                    (None, Some(u)) => out.push_str(&u.to_string()),
                    _ => out.push_str(&py_codecs::json::json_float(n.as_f64().unwrap_or(f64::NAN))),
                },
                Value::String(s) => py_codecs::json::json_str(s, out),
                Value::Array(items) => {
                    out.push('[');
                    todo.push(DumpPiece::Close(']'));
                    for (i, item) in items.iter().enumerate().rev() {
                        todo.push(DumpPiece::Value(item));
                        if i > 0 {
                            todo.push(DumpPiece::Sep(", "));
                        }
                    }
                }
                Value::Object(map) => {
                    out.push('{');
                    todo.push(DumpPiece::Close('}'));
                    for (i, (k, item)) in map.iter().enumerate().rev() {
                        todo.push(DumpPiece::Value(item));
                        todo.push(DumpPiece::Key(k, i == 0));
                    }
                }
            },
        }
    }
}

fn os_error(e: std::io::Error) -> ProxyError {
    ProxyError::new("OSError", e.to_string())
}

/// Atomically writes `data` to `target` via an exclusively created temporary file with `0o600`
/// permissions on Unix (`S-09`), removing `temporary` only if we created it and a later step fails.
fn write_private_atomic(target: &Path, temporary: &Path, data: &[u8]) -> Result<(), ProxyError> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(temporary).map_err(os_error)?;
    let written = (|| -> std::io::Result<()> {
        file.write_all(data)?;
        file.flush()?;
        drop(file);
        std::fs::rename(temporary, target)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    written.map_err(os_error)
}

/// `json.loads(Path(path).read_bytes().decode())` as the Python client reads a storage state
/// file: its cookies, or the client's error.
fn read_state(path: &Path) -> Result<Vec<Value>, ProxyError> {
    let bytes = std::fs::read(path).map_err(os_error)?;
    let text =
        py_codecs::decode(&bytes, "utf-8").map_err(|m| ProxyError::new("UnicodeDecodeError", m))?;
    py_value::loads(&text).map_err(|e| match e {
        py_value::DecodeError::Json(message) => ProxyError::new("JSONDecodeError", message),
        py_value::DecodeError::Other(e) => ProxyError::new(e.class, e.message),
    })?;
    let state: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    match state.get("cookies") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(cookies)) => Ok(cookies.clone()),
        Some(_) => Err(ProxyError::new(
            "Error",
            "Browser.new_context: storageState.cookies: expected array",
        )),
    }
}

/// The `user_agent` of the metadata file, `None` when it cannot be read (`OSError`,
/// `ValueError`); an `AttributeError` when the file is JSON but not an object, as
/// `json.loads(...).get` raises.
fn saved_agent(path: &Path) -> Result<Option<PyValue>, ProxyError> {
    let Ok(bytes) = std::fs::read(path) else {
        return Ok(None);
    };
    let Ok(text) = py_codecs::decode(&bytes, "utf-8") else {
        return Ok(None);
    };
    let Ok(value) = py_value::loads(&text) else {
        return Ok(None);
    };
    match value.into_dict() {
        Ok(mut map) => Ok(map.shift_remove("user_agent")),
        Err(other) => Err(ProxyError::new(
            "AttributeError",
            format!("'{}' object has no attribute 'get'", other.type_name()),
        )),
    }
}

/// `sanitize_user_agent(value)` of any value the metadata file holds.
fn sanitize_value(value: Option<&PyValue>) -> Result<String, ProxyError> {
    match value {
        None => Ok(String::new()),
        Some(v) if !v.truthy() => Ok(String::new()),
        Some(PyValue::Str(s)) => Ok(sanitize_user_agent(Some(s))),
        Some(v) => Err(ProxyError::new(
            "AttributeError",
            format!("'{}' object has no attribute 'replace'", v.type_name()),
        )),
    }
}

impl BrowserFetcher {
    pub const NAME: &'static str = "browser";

    /// `BrowserFetcher(settings, browsers, park_idle=park_idle)`; `browsers=None` gives the
    /// fetcher a browser of its own.
    pub fn new(
        settings: Arc<Settings>,
        browsers: Option<Arc<BrowserPool>>,
        park_idle: bool,
        env: FetchEnv,
    ) -> Self {
        Self::with_browser_env(settings, browsers, park_idle, env, BrowserEnv::default())
    }

    /// [`BrowserFetcher::new`] with `browser_env` for the browser of its own.
    pub fn with_browser_env(
        settings: Arc<Settings>,
        browsers: Option<Arc<BrowserPool>>,
        park_idle: bool,
        env: FetchEnv,
        browser_env: BrowserEnv,
    ) -> Self {
        let own_browsers = browsers.is_none();
        let browsers = browsers.unwrap_or_else(|| {
            Arc::new(BrowserPool::with_env(
                Some(settings.clone()),
                browser_env,
                env.log.clone(),
            ))
        });
        BrowserFetcher {
            settings: SettingsCell::new(settings),
            park_idle,
            own_browsers,
            browsers,
            env,
            session: Mutex::new(Session::default()),
            proxy_now: std::sync::Mutex::default(),
            last_saved: std::sync::Mutex::default(),
        }
    }

    /// `async with fetcher._lock`: the session state, for callers that drive the page
    /// themselves (the address client).
    pub async fn lock(&self) -> MutexGuard<'_, Session> {
        self.session.lock().await
    }

    fn publish_proxy(&self, s: &Session) {
        let mut now = self.proxy_now.lock().unwrap_or_else(|e| e.into_inner());
        *now = (s.active_proxy.clone(), s.active_proxy_auth.clone());
    }

    fn proxy_state(&self) -> ActiveProxy {
        self.proxy_now
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// `fetcher._active_proxy` read without the lock, as the original's attribute is read (a
    /// caller that holds the lock can use [`Session::active_proxy`]).
    pub fn active_proxy(&self) -> Option<String> {
        self.proxy_state().0
    }

    /// `fetcher._active_proxy_auth` read without the lock.
    pub fn active_proxy_auth(&self) -> Option<(String, String)> {
        self.proxy_state().1
    }

    /// Whether `active_proxy()` points at this pool's local loopback proxy bridge.
    pub fn active_proxy_is_bridge(&self) -> bool {
        let Some(bridge) = self.browsers.bridge() else {
            return false;
        };
        self.active_proxy().as_deref() == Some(bridge.proxy_url().as_str())
    }

    /// `fetcher._using_proxy` read without the lock.
    pub fn using_proxy(&self) -> bool {
        self.proxy_state().0.is_some()
    }

    fn now(&self) -> f64 {
        (self.env.perf_counter)()
    }

    fn since(&self, started: f64) -> f64 {
        (self.now() - started) * 1000.0
    }

    fn record(&self, url: &str, entry: Entry<'_>) {
        let (proxy_protocol, proxy_server) = entry.proxy.unzip();
        (self.env.record)(ProviderRequest {
            source_id: infer_source_id(&[url, &self.settings.get().source_url], ""),
            operation: "schedule".into(),
            transport: "browser".into(),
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

    fn host(&self) -> Result<String, ProxyError> {
        let parts = py_net::urlsplit::urlsplit(&self.settings.get().source_url)
            .map_err(|e| ProxyError::value(e.message))?;
        Ok(parts.hostname().unwrap_or_else(|| "dtek".into()))
    }

    fn clear_saved_cache(&self) {
        *self.last_saved.lock().unwrap_or_else(|e| e.into_inner()) = SavedStateCache::default();
    }

    async fn close_context(&self, s: &mut Session) {
        let context = s.context.take();
        let lease = s.lease.take();
        (s.browser, s.page, s.active_proxy, s.active_proxy_auth) = (None, None, None, None);
        self.publish_proxy(s);
        if let Some(context) = context {
            let _ =
                tokio::time::timeout(Duration::from_secs_f64(CLOSE_TIMEOUT), context.close()).await;
        }
        // Release the RAII lease strictly AFTER `context.close()` completes, and trigger idle
        // recycle if we were the last active context on an aged browser.
        if lease.is_some_and(BrowserLease::release_is_idle) {
            self.browsers.recycle_if_idle().await;
        }
    }

    /// `_ensure_page(use_saved_state)`: the live page, or a new context (proxy, saved cookies
    /// and agent, `uk-UA`, `Europe/Kyiv`, 1440x900) with a page.
    async fn ensure_page(
        &self,
        s: &mut Session,
        use_saved_state: bool,
    ) -> Result<Arc<Page>, ProxyError> {
        let options = s
            .desired_proxy
            .as_ref()
            .and(s.desired_proxy_options.clone());
        let option = |k: &str| {
            options
                .as_ref()
                .and_then(|o| o.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone()))
        };
        let desired_auth = option("username")
            .filter(|u| !u.is_empty())
            .map(|u| (u, option("password").unwrap_or_default()));
        if let (Some(page), Some(browser)) = (&s.page, &s.browser)
            && !page.is_closed()
            && browser.is_connected()
            && s.active_proxy == s.desired_proxy
            && s.active_proxy_auth == desired_auth
        {
            return Ok(page.clone());
        }
        let proxy_changed = s.active_proxy != s.desired_proxy
            || s.active_proxy_auth != desired_auth
            || s.parked_cookies.as_ref().is_some_and(|parked| {
                parked.proxy != s.desired_proxy || parked.proxy_auth != desired_auth
            });
        if proxy_changed {
            self.clear_saved_cache();
        }
        let current_host = self.host().ok();
        if !use_saved_state
            || proxy_changed
            || s.parked_cookies
                .as_ref()
                .is_some_and(|parked| current_host.as_deref() != Some(parked.host.as_str()))
        {
            s.parked_cookies = None;
        }
        self.close_context(s).await;
        let (browser, lease) = self.browsers.acquire().await?;
        let host = self.host()?;
        let state_path =
            Path::new(&self.settings.get().browser_state_dir).join(format!("{host}.json"));
        let proxy = s.desired_proxy.as_ref().map(|server| match &options {
            Some(o) => proxy_settings(o, None),
            None => cdp::ProxySettings {
                server: server.clone(),
                ..cdp::ProxySettings::default()
            },
        });
        let (file_exists, file_mtime, saved) = if use_saved_state {
            let state_check = state_path.clone();
            let meta_path = state_path.with_file_name(format!("{host}.metadata.json"));
            self.env
                .blocking
                .run(move || {
                    if !state_check.is_file() {
                        return Ok((false, None, None));
                    }
                    let mtime = std::fs::metadata(&state_check)
                        .ok()
                        .and_then(|m| m.modified().ok());
                    let saved = if meta_path.is_file() {
                        saved_agent(&meta_path)?
                    } else {
                        None
                    };
                    Ok::<(bool, Option<SystemTime>, Option<PyValue>), ProxyError>((
                        true, mtime, saved,
                    ))
                })
                .await
                .map_err(|e| ProxyError::new("RuntimeError", e.to_string()))??
        } else {
            (false, None, None)
        };
        let parked_fresher = if use_saved_state {
            s.parked_cookies.as_ref().and_then(|parked| {
                let use_parked =
                    !file_exists || file_mtime.is_none_or(|mtime| parked.saved_at >= mtime);
                use_parked.then(|| parked.cookies.clone())
            })
        } else {
            None
        };
        let limit = operation_timeout(&self.settings.get());
        let blocking = self.env.blocking.clone();
        let result: Result<Arc<Page>, ProxyError> = async {
            let mut agent = sanitize_user_agent(Some(&self.settings.get().user_agent));
            if agent.is_empty() {
                agent = sanitize_value(saved.as_ref())?;
            }
            if agent.is_empty() {
                agent = default_user_agent(Some(browser.version()));
            }
            let context = bounded(
                async {
                    let storage_cookies = if let Some(cookies) = parked_fresher {
                        Some(cookies)
                    } else if use_saved_state && file_exists {
                        let path = state_path.clone();
                        let cookies = blocking
                            .run(move || read_state(&path))
                            .await
                            .map_err(|e| ProxyError::new("RuntimeError", e.to_string()))??;
                        Some(cookies)
                    } else {
                        None
                    };
                    browser
                        .new_context(ContextOptions {
                            locale: Some("uk-UA".into()),
                            timezone_id: Some("Europe/Kyiv".into()),
                            user_agent: Some(agent),
                            viewport: Some((1440, 900)),
                            proxy,
                            storage_cookies,
                            blocked_urls: self.browsers.blocked_urls(),
                        })
                        .await
                        .map_err(cdp_error)
                },
                limit,
                "new_context",
            )
            .await?;
            let mut guard = DisposeContextGuard {
                context: Some(context.clone()),
                lease: Some(lease),
                pool: self.browsers.clone(),
                armed: true,
            };
            context.set_default_timeout(self.settings.get().browser_timeout * 1000.0);
            let page = match bounded(
                async { context.new_page().await.map_err(cdp_error) },
                limit,
                "new_page",
            )
            .await
            {
                Ok(page) => page,
                Err(e) => {
                    guard.armed = false;
                    if e.class != "BrowserTimeout" {
                        s.context = guard.context.take();
                        s.lease = guard.lease.take();
                    }
                    return Err(e);
                }
            };
            let lease = guard.lease.take();
            guard.armed = false;
            s.context = Some(context);
            s.browser = Some(browser.clone());
            s.lease = lease;
            s.parked_cookies = None;
            s.active_proxy = s.desired_proxy.clone();
            s.active_proxy_auth = desired_auth;
            self.publish_proxy(s);
            s.page = Some(page.clone());
            Ok(page)
        }
        .await;
        if let Err(e) = &result {
            if e.class == "BrowserTimeout" {
                s.context = None;
                s.page = None;
                s.browser = None;
                s.lease = None;
                self.publish_proxy(s);
                self.browsers.discard(&browser).await;
            } else {
                self.close_context(s).await;
            }
        }
        result
    }

    /// `await fetcher.save_storage_state()` from a caller that does not hold the fetcher's lock:
    /// takes it, then [`Self::save_storage_state_locked`]. A caller that holds it (the address
    /// client saves its session inside `async with fetcher._lock`) must call the locked variant:
    /// the lock is not reentrant, and this one would wait for itself forever.
    pub async fn save_storage_state(&self) -> Result<(), ProxyError> {
        let s = self.session.lock().await;
        self.save_storage_state_locked(&s).await
    }

    /// `await fetcher.save_storage_state()` under the fetcher's lock, debounced by `min_interval`
    /// for the same page session so per-street AJAX loops do not hammer CDP `storage_state()`.
    pub async fn save_storage_state_debounced_locked(
        &self,
        s: &Session,
        min_interval: Duration,
    ) -> Result<(), ProxyError> {
        let Some(page) = s.page.as_ref() else {
            return Ok(());
        };
        let page_session = page.session();
        {
            let cache = self.last_saved.lock().unwrap_or_else(|e| e.into_inner());
            if cache.saved_page_session.as_deref() == Some(page_session)
                && cache
                    .saved_at
                    .is_some_and(|at| at.elapsed() < min_interval)
            {
                return Ok(());
            }
        }
        self.save_storage_state_locked(s).await?;
        let mut cache = self.last_saved.lock().unwrap_or_else(|e| e.into_inner());
        cache.saved_at = Some(Instant::now());
        cache.saved_page_session = Some(page_session.to_string());
        Ok(())
    }

    /// `await fetcher.save_storage_state()` under the fetcher's lock, which the caller holds
    /// (the original's method takes no lock): the checked session's cookies into
    /// `<POWER_BROWSER_STATE_DIR>/<host>.json` (through an exclusive `0o600` temporary file)
    /// and the agent into `<host>.metadata.json`, running all filesystem I/O on `env.blocking`
    /// and skipping disk writes / `navigator.userAgent` eval when both payload and on-disk
    /// `(len, modified)` stamp match.
    pub async fn save_storage_state_locked(&self, s: &Session) -> Result<(), ProxyError> {
        let (Some(context), Some(page)) = (s.context.clone(), s.page.clone()) else {
            return Ok(());
        };
        let host = self.host()?;
        let folder = PathBuf::from(&self.settings.get().browser_state_dir);
        let target = folder.join(format!("{host}.json"));
        let meta_target = folder.join(format!("{host}.metadata.json"));
        let limit = operation_timeout(&self.settings.get());
        let blocking = self.env.blocking.clone();

        let state_payload = bounded(
            async {
                let state = context.storage_state().await.map_err(cdp_error)?;
                Ok(py_dumps(&state))
            },
            limit,
            "storage_state",
        )
        .await?;

        let expected_state_stamp = {
            let cache = self.last_saved.lock().unwrap_or_else(|e| e.into_inner());
            if cache.state_path.as_ref() == Some(&target)
                && cache.state_payload.as_deref() == Some(state_payload.as_str())
            {
                cache.state_stamp
            } else {
                None
            }
        };
        let state_unchanged = if let Some(expected) = expected_state_stamp {
            let target_check = target.clone();
            self.env
                .blocking
                .run(move || file_stamp(&target_check))
                .await
                .ok()
                .flatten()
                == Some(expected)
        } else {
            false
        };

        if !state_unchanged {
            let folder_to_create = folder.clone();
            let target_for_write = target.clone();
            let temporary = folder.join(format!(".{host}-{}.tmp", hex_id()));
            let temp_for_write = temporary.clone();
            let payload_for_write = state_payload.clone();
            let written = bounded(
                async {
                    blocking
                        .run(move || {
                            std::fs::create_dir_all(&folder_to_create).map_err(os_error)?;
                            write_private_atomic(
                                &target_for_write,
                                &temp_for_write,
                                payload_for_write.as_bytes(),
                            )?;
                            Ok(file_stamp(&target_for_write))
                        })
                        .await
                        .map_err(|e| ProxyError::new("RuntimeError", e.to_string()))?
                },
                limit,
                "storage_state",
            )
            .await;
            let state_stamp = match written {
                Ok(stamp) => stamp,
                Err(err) => {
                    let temp_cleanup = temporary.clone();
                    let _ = self
                        .env
                        .blocking
                        .run(move || {
                            let _ = std::fs::remove_file(&temp_cleanup);
                        })
                        .await;
                    let mut cache = self.last_saved.lock().unwrap_or_else(|e| e.into_inner());
                    cache.state_path = None;
                    cache.state_payload = None;
                    cache.state_stamp = None;
                    return Err(err);
                }
            };
            let mut cache = self.last_saved.lock().unwrap_or_else(|e| e.into_inner());
            cache.state_path = Some(target);
            cache.state_payload = Some(state_payload);
            cache.state_stamp = state_stamp;
        }

        let page_session = page.session().to_string();
        let expected_meta_session_stamp = {
            let cache = self.last_saved.lock().unwrap_or_else(|e| e.into_inner());
            if cache.meta_path.as_ref() == Some(&meta_target)
                && cache.meta_page_session.as_deref() == Some(page_session.as_str())
            {
                cache.meta_stamp
            } else {
                None
            }
        };
        let mut observed_meta_stamp: Option<Option<FileStamp>> = None;
        if let Some(expected) = expected_meta_session_stamp {
            let meta_check = meta_target.clone();
            let actual = self
                .env
                .blocking
                .run(move || file_stamp(&meta_check))
                .await
                .ok()
                .flatten();
            if actual == Some(expected) {
                return Ok(());
            }
            observed_meta_stamp = Some(actual);
        }

        let agent = bounded(
            async {
                page.evaluate("() => navigator.userAgent")
                    .await
                    .map_err(cdp_error)
            },
            limit,
            "evaluate",
        )
        .await?;
        let agent = sanitize_value(Some(&py_value_of(&agent)))?;
        let metadata = py_dumps(&serde_json::json!({ "user_agent": agent }));

        let expected_meta_payload_stamp = {
            let cache = self.last_saved.lock().unwrap_or_else(|e| e.into_inner());
            if cache.meta_path.as_ref() == Some(&meta_target)
                && cache.meta_payload.as_deref() == Some(metadata.as_str())
            {
                cache.meta_stamp
            } else {
                None
            }
        };
        if let Some(expected) = expected_meta_payload_stamp {
            let actual = match observed_meta_stamp {
                Some(actual) => actual,
                None => {
                    let meta_check = meta_target.clone();
                    self.env
                        .blocking
                        .run(move || file_stamp(&meta_check))
                        .await
                        .ok()
                        .flatten()
                }
            };
            if actual == Some(expected) {
                let mut cache = self.last_saved.lock().unwrap_or_else(|e| e.into_inner());
                cache.meta_page_session = Some(page_session);
                return Ok(());
            }
        }

        let folder_for_meta = folder.clone();
        let meta_target_for_write = meta_target.clone();
        let meta_temp = folder.join(format!(".{host}-meta-{}.tmp", hex_id()));
        let metadata_for_write = metadata.clone();
        let meta_written = self
            .env
            .blocking
            .run(move || {
                std::fs::create_dir_all(&folder_for_meta).map_err(os_error)?;
                write_private_atomic(
                    &meta_target_for_write,
                    &meta_temp,
                    metadata_for_write.as_bytes(),
                )?;
                Ok(file_stamp(&meta_target_for_write))
            })
            .await
            .map_err(|e| ProxyError::new("RuntimeError", e.to_string()))
            .and_then(|res| res);
        let meta_stamp = match meta_written {
            Ok(stamp) => stamp,
            Err(err) => {
                let mut cache = self.last_saved.lock().unwrap_or_else(|e| e.into_inner());
                cache.meta_path = None;
                cache.meta_payload = None;
                cache.meta_stamp = None;
                cache.meta_page_session = None;
                return Err(err);
            }
        };
        let mut cache = self.last_saved.lock().unwrap_or_else(|e| e.into_inner());
        cache.meta_path = Some(meta_target);
        cache.meta_payload = Some(metadata);
        cache.meta_stamp = meta_stamp;
        cache.meta_page_session = Some(page_session);
        Ok(())
    }

    /// `fetcher.park()` under the fetcher's lock: when `POWER_BROWSER_DISPOSE_ON_PARK` is set,
    /// snapshots context cookies into memory and disposes the page + context (releasing its
    /// renderer process); otherwise navigates to `about:blank` (Playwright parity default).
    pub async fn park_locked(&self, s: &mut Session) -> bool {
        let Some(page) = s.page.clone().filter(|p| !p.is_closed()) else {
            return false;
        };
        if self.browsers.dispose_on_park() {
            if let Some(context) = s.context.clone()
                && let Ok(host) = self.host()
                && let Ok(Ok(cookies)) =
                    tokio::time::timeout(Duration::from_secs_f64(CLOSE_TIMEOUT), context.cookies())
                        .await
            {
                s.parked_cookies = Some(ParkedCookies {
                    host,
                    saved_at: SystemTime::now(),
                    cookies,
                    proxy: s.active_proxy.clone(),
                    proxy_auth: s.active_proxy_auth.clone(),
                });
            }
            self.close_context(s).await;
            return true;
        }
        let timeout = self.settings.get().browser_timeout * 1000.0;
        let parked = bounded(
            async {
                page.goto("about:blank", WaitUntil::Commit, timeout)
                    .await
                    .map_err(cdp_error)
            },
            CLOSE_TIMEOUT,
            "park",
        )
        .await;
        match parked {
            Ok(()) => true,
            Err(e) => {
                (self.env.log)(
                    "DEBUG",
                    format!("Не вдалося припаркувати сторінку браузера: {}", e.class),
                );
                self.close_context(s).await;
                false
            }
        }
    }

    /// `async with fetcher._lock: await fetcher.park()`.
    pub async fn park(&self) -> bool {
        let mut s = self.session.lock().await;
        self.park_locked(&mut s).await
    }

    /// `await fetcher.fetch(url, proxy_fallback=...)`; the page is parked afterwards when
    /// `park_idle` (a dropped call, the poll deadline, does not park unless
    /// `POWER_BROWSER_DISPOSE_ON_PARK` is enabled).
    pub async fn fetch_with(
        &self,
        url: &str,
        proxy_fallback: bool,
    ) -> Result<FetchResult, ProxyError> {
        self.fetch_with_mode(url, proxy_fallback, true).await
    }

    /// Loads `url` and verifies `DisconSchedule` is present without transferring multi-MB
    /// `outerHTML` or evaluating `MESSAGES_JS` (used by `DtekAddressClient::ensure_loaded_page`).
    pub async fn ensure_loaded_with(
        &self,
        url: &str,
        proxy_fallback: bool,
    ) -> Result<(), ProxyError> {
        self.fetch_with_mode(url, proxy_fallback, false)
            .await
            .map(drop)
    }

    async fn fetch_with_mode(
        &self,
        url: &str,
        proxy_fallback: bool,
        load_content: bool,
    ) -> Result<FetchResult, ProxyError> {
        let mut cancel_dispose = CancelSessionDispose {
            fetcher: self,
            armed: self.park_idle && self.browsers.dispose_on_park(),
        };
        let result = self.fetch_locked(url, proxy_fallback, load_content).await;
        cancel_dispose.armed = false;
        if self.park_idle {
            self.park().await;
        }
        result
    }

    /// `await fetcher.fetch_via_proxy(url)`: the proxy rounds only, then the park.
    pub async fn fetch_via_proxy(&self, url: &str) -> Result<FetchResult, ProxyError> {
        self.fetch_via_proxy_mode(url, true).await
    }

    /// Like [`Self::fetch_via_proxy`] without transferring `outerHTML` or `MESSAGES_JS`.
    pub async fn ensure_loaded_via_proxy(&self, url: &str) -> Result<(), ProxyError> {
        self.fetch_via_proxy_mode(url, false).await.map(drop)
    }

    async fn fetch_via_proxy_mode(
        &self,
        url: &str,
        load_content: bool,
    ) -> Result<FetchResult, ProxyError> {
        let mut cancel_dispose = CancelSessionDispose {
            fetcher: self,
            armed: self.park_idle && self.browsers.dispose_on_park(),
        };
        let mut s = self.session.lock().await;
        let r = self.via_proxy(&mut s, url, None, load_content).await;
        cancel_dispose.armed = false;
        if self.park_idle {
            self.park_locked(&mut s).await;
        }
        r
    }

    pub fn active_proxy_hub(&self) -> Option<Arc<ProxyHubClient>> {
        self.browsers
            .proxy_hub()
            .or_else(get_active_proxyhub)
            .filter(|h| h.is_active())
    }

    /// Loads `url` strictly via ProxyHub (bypassing the primary home proxy); used when an
    /// address AJAX lookup hits an Incapsula/CAPTCHA stub on the primary channel.
    pub async fn fetch_via_proxyhub_only(&self, url: &str) -> Result<FetchResult, ProxyError> {
        self.fetch_via_proxyhub_only_mode(url, true).await
    }

    /// Like [`Self::fetch_via_proxyhub_only`] without transferring `outerHTML` or `MESSAGES_JS`.
    pub async fn ensure_loaded_via_proxyhub_only(&self, url: &str) -> Result<(), ProxyError> {
        self.fetch_via_proxyhub_only_mode(url, false)
            .await
            .map(drop)
    }

    async fn fetch_via_proxyhub_only_mode(
        &self,
        url: &str,
        load_content: bool,
    ) -> Result<FetchResult, ProxyError> {
        let Some(hub) = self.active_proxy_hub() else {
            return Err(fetch_error("ProxyHub не налаштовано"));
        };
        let mut cancel_dispose = CancelSessionDispose {
            fetcher: self,
            armed: self.park_idle && self.browsers.dispose_on_park(),
        };
        let mut s = self.session.lock().await;
        let config = ProxyConfig::from_settings(&self.settings.get())?;
        let nav_timeout = self.settings.get().browser_timeout.max(config.read_timeout);
        let limit = operation_timeout(&self.settings.get()).max(nav_timeout + 15.0);
        let r = match self
            .via_proxyhub(
                &mut s,
                url,
                &config,
                &hub,
                nav_timeout,
                limit,
                true,
                load_content,
            )
            .await?
        {
            Some(result) => Ok(result),
            None => Err(fetch_error(
                "Опитування через ProxyHub у браузері не вдалося",
            )),
        };
        cancel_dispose.armed = false;
        if self.park_idle {
            self.park_locked(&mut s).await;
        }
        r
    }

    /// One page load on `page`: `goto`, the readiness wait and the HTML (when `load_content` is
    /// true) or a lightweight `DisconSchedule` presence probe (when `load_content` is false).
    async fn load(
        &self,
        page: &Page,
        url: &str,
        nav_ms: f64,
        limit: f64,
        load_content: bool,
    ) -> Result<Option<FetchResult>, ProxyError> {
        let goto = async {
            page.goto(url, WaitUntil::DomContentLoaded, nav_ms)
                .await
                .map_err(cdp_error)
        };
        bounded(goto, limit, "goto").await?;
        let ready = async { page.wait_for_function(READY_JS).await.map_err(cdp_error) };
        bounded(ready, limit, "wait_for_function").await?;
        if !load_content {
            const HAS_SCHEDULE_JS: &str = "() => Boolean(typeof DisconSchedule !== 'undefined' || (document.documentElement && document.documentElement.innerHTML.includes('DisconSchedule')))";
            let present = bounded(
                async { page.evaluate(HAS_SCHEDULE_JS).await.map_err(cdp_error) },
                limit,
                "evaluate",
            )
            .await?;
            return if matches!(present, JsValue::Json(Value::Bool(true))) {
                Ok(Some(FetchResult {
                    html: String::new(),
                    messages: PyValue::Null,
                }))
            } else {
                Ok(None)
            };
        }
        let html = bounded(
            async { page.content().await.map_err(cdp_error) },
            limit,
            "content",
        )
        .await?;
        if !html.contains("DisconSchedule") {
            return Ok(None);
        }
        let messages = async {
            page.evaluate_serialized(MESSAGES_JS)
                .await
                .map_err(cdp_error)
        };
        let messages = bounded(messages, limit, "evaluate").await?;
        Ok(Some(FetchResult {
            html,
            messages: py_value_of_serialized(&messages),
        }))
    }

    async fn fetch_locked(
        &self,
        url: &str,
        proxy_fallback: bool,
        load_content: bool,
    ) -> Result<FetchResult, ProxyError> {
        let mut s = self.session.lock().await;
        if self.settings.get().provider_proxy_required {
            return self.via_proxy(&mut s, url, None, load_content).await;
        }
        s.desired_proxy = None;
        s.desired_proxy_options = None;
        let mut last_error: Option<ProxyError> = None;
        let proxy_enabled = proxy_fallback && self.settings.get().proxy_enabled;
        let total = self.settings.get().browser_retries;
        for attempt in 0..total.max(0) {
            let mut started = self.now();
            let outcome = async {
                let _slot = self.browsers.navigation().await;
                started = self.now();
                let last = attempt + 1 == total;
                let page = self.ensure_page(&mut s, !last || attempt == 0).await?;
                let limit = operation_timeout(&self.settings.get());
                let loaded = self.load(
                    &page,
                    url,
                    self.settings.get().browser_timeout * 1000.0,
                    limit,
                    load_content,
                );
                let loaded = loaded.await?;
                if loaded.is_some() {
                    self.record(
                        url,
                        Entry {
                            channel: "direct",
                            proxy: None,
                            attempt: format!("{}/{total}", attempt + 1),
                            status: "ok",
                            duration_ms: self.since(started),
                            reason: "Сторінку успішно завантажено у браузері (прямий канал)".into(),
                            error: None,
                        },
                    );
                }
                Ok::<_, ProxyError>(loaded)
            }
            .await;
            match outcome {
                Ok(Some(result)) => return Ok(result),
                Ok(None) => last_error = Some(parse_error("Заглушка замість даних графіка")),
                Err(e) => {
                    (self.env.log)(
                        "DEBUG",
                        format!(
                            "Опитування через браузер не вдалося (спроба {}): {e}",
                            attempt + 1
                        ),
                    );
                    last_error = Some(e);
                }
            }
            let switch = proxy_enabled && super::browser_connection_failed(last_error.as_ref());
            let will_retry = attempt + 1 < total || proxy_enabled;
            let reason = if attempt + 1 < total && !switch {
                "Скидання контексту браузера та повторна спроба"
            } else if proxy_enabled {
                "Основний канал браузера не впорався — перехід на проксі"
            } else {
                "Усі спроби у браузері вичерпано"
            };
            self.record(
                url,
                Entry {
                    channel: "direct",
                    proxy: None,
                    attempt: format!("{}/{total}", attempt + 1),
                    status: if will_retry { "retry" } else { "error" },
                    duration_ms: self.since(started),
                    reason: reason.into(),
                    error: last_error.as_ref(),
                },
            );
            if switch {
                break;
            }
            if attempt + 1 < total {
                self.close_context(&mut s).await;
                (self.env.sleep)(2.0).await;
            }
        }
        if proxy_enabled {
            return self.via_proxy(&mut s, url, last_error, load_content).await;
        }
        Err(last_error.unwrap_or_else(|| fetch_error("Опитування через браузер не вдалося")))
    }

    /// `_fetch_via_proxy_locked(url, primary_error=...)`: the configured (or mandatory) proxy in
    /// up to two rounds over its Chromium protocols, then up to two proxies of the UA pool
    /// unless the proxy is mandatory.
    async fn via_proxy(
        &self,
        s: &mut Session,
        url: &str,
        primary_error: Option<ProxyError>,
        load_content: bool,
    ) -> Result<FetchResult, ProxyError> {
        let mandatory = required_provider_proxy(Some(&*self.settings.get()))?;
        let config = match &mandatory {
            Some(config) => config.clone(),
            None => ProxyConfig::from_settings(&self.settings.get())?,
        };
        if let Some(primary) = &primary_error {
            (self.env.log)(
                "WARNING",
                format!(
                    "Основний канал браузера не впорався ({primary}), повторний запит через проксі {}:{}",
                    config.host, config.port
                ),
            );
        }
        let transition = primary_error
            .as_ref()
            .map(|e| format!(" (причина переходу на проксі: {e})"))
            .unwrap_or_default();
        let nav_timeout = self.settings.get().browser_timeout.max(config.read_timeout);
        let limit = operation_timeout(&self.settings.get()).max(nav_timeout + 15.0);
        let active_hub = self.active_proxy_hub();
        if let Some(hub) = active_hub.as_ref()
            && hub.mode() == ProxyHubMode::Primary
        {
            if let Some(result) = self
                .via_proxyhub(
                    s,
                    url,
                    &config,
                    hub,
                    nav_timeout,
                    limit,
                    false,
                    load_content,
                )
                .await?
            {
                return Ok(result);
            }
            s.desired_proxy = None;
            return Err(fetch_error(
                "Опитування через ProxyHub у браузері не вдалося",
            ));
        }
        let bridge = self.browsers.bridge();
        let proxy_error = {
            let _bridge_read = if bridge.is_some() {
                Some(self.browsers.bridge_mode_lock().read().await)
            } else {
                None
            };
            let candidates: Vec<(String, String)> = if let Some(b) = bridge.as_ref() {
                if !matches!(b.current_route(), UpstreamRoute::StaticHttp(_)) {
                    b.set_route(UpstreamRoute::StaticHttp(config.clone()));
                }
                vec![("http".to_string(), b.proxy_url())]
            } else {
                config.playwright_candidates()
            };
            let rounds = self.settings.get().browser_retries.clamp(1, 2);
            let mut proxy_error = candidates
                .is_empty()
                .then(|| fetch_error("Chromium не підтримує авторизацію налаштованого SOCKS-проксі"));
            let total = rounds * (candidates.len() as i64).max(1);
            let mut step = 0;
            for round in 0..rounds {
                for (proto, server) in &candidates {
                    step += 1;
                    let mut options = if let Some(b) = bridge.as_ref() {
                        if !matches!(b.current_route(), UpstreamRoute::StaticHttp(_)) {
                            b.set_route(UpstreamRoute::StaticHttp(config.clone()));
                        }
                        vec![("server".into(), b.proxy_url())]
                    } else {
                        config.playwright_proxy(proto)?
                    };
                    if mandatory.is_some() || bridge.is_some() {
                        options.push(("bypass".into(), NO_IMPLICIT_PROXY_BYPASS.into()));
                    } else {
                        self.close_context(s).await;
                    }
                    s.desired_proxy = Some(server.clone());
                    s.desired_proxy_options = Some(options);
                    let mut started = self.now();
                    let outcome = async {
                        let _slot = self.browsers.navigation().await;
                        started = self.now();
                        let page = self.ensure_page(s, round == 0).await?;
                        self.load(&page, url, nav_timeout * 1000.0, limit, load_content)
                            .await
                    }
                    .await;
                    match outcome {
                        Ok(Some(result)) => {
                            let reason = match &primary_error {
                                Some(p) => format!(
                                    "Успішно завантажено через проксі браузера після відмови основного каналу ({p})"
                                ),
                                None => "Сторінку успішно завантажено через проксі браузера".into(),
                            };
                            self.record(
                                url,
                                Entry {
                                    channel: "proxy",
                                    proxy: Some((proto.clone(), server.clone())),
                                    attempt: format!("{step}/{total}"),
                                    status: "ok",
                                    duration_ms: self.since(started),
                                    reason,
                                    error: None,
                                },
                            );
                            return Ok(result);
                        }
                        Ok(None) => {
                            proxy_error = Some(parse_error(
                                "Заглушка замість даних графіка через проксі",
                            ))
                        }
                        Err(e) => {
                            let e = redacted(&config, e);
                            (self.env.log)(
                                "WARNING",
                                format!(
                                    "Опитування через проксі браузера ({proto} -> {server}, спроба {}/{rounds}) не вдалося: {e}",
                                    round + 1
                                ),
                            );
                            proxy_error = Some(e);
                        }
                    }
                    // Since a6a3ed4 the original adds the reason of the switch to every attempt.
                    let reason = if step < total {
                        format!(
                            "Спроба через проксі браузера ({proto}) не вдалася — перехід до наступного варіанта{transition}"
                        )
                    } else {
                        format!("Усі спроби через проксі браузера вичерпано{transition}")
                    };
                    self.record(
                        url,
                        Entry {
                            channel: "proxy",
                            proxy: Some((proto.clone(), server.clone())),
                            attempt: format!("{step}/{total}"),
                            status: if step < total { "retry" } else { "error" },
                            duration_ms: self.since(started),
                            reason,
                            error: proxy_error.as_ref(),
                        },
                    );
                    self.close_context(s).await;
                    if candidates.len() > 1 && candidates.last().is_some_and(|c| &c.1 != server) {
                        (self.env.sleep)(PROXY_RETRY_DELAY.min(1.0)).await;
                    }
                }
                if round + 1 < rounds {
                    (self.env.sleep)(PROXY_RETRY_DELAY * (round + 1) as f64).await;
                }
            }
            proxy_error
        };
        if proxy_error.is_some() {
            if let Some(hub) = active_hub.as_ref() {
                if let Some(result) = self
                    .via_proxyhub(
                        s,
                        url,
                        &config,
                        hub,
                        nav_timeout,
                        limit,
                        !self.park_idle,
                        load_content,
                    )
                    .await?
                {
                    return Ok(result);
                }
            } else if mandatory.is_none()
                && let Some(result) = self
                    .via_pool(s, url, &config, nav_timeout, limit, load_content)
                    .await?
            {
                return Ok(result);
            }
        }
        s.desired_proxy = None;
        Err(proxy_error
            .or(primary_error)
            .unwrap_or_else(|| fetch_error("Опитування через проксі браузера не вдалося")))
    }

    #[allow(clippy::too_many_arguments)]
    async fn via_proxyhub(
        &self,
        s: &mut Session,
        url: &str,
        primary_config: &ProxyConfig,
        hub: &Arc<ProxyHubClient>,
        nav_timeout: f64,
        limit: f64,
        keep_bridge_route_on_success: bool,
        load_content: bool,
    ) -> Result<Option<FetchResult>, ProxyError> {
        let cfg = hub.config();
        let max_attempts = cfg.max_retries.max(1);
        let scope = infer_source_id(&[url, &self.settings.get().source_url], "");
        let target_host = proxy_rs::port::api::Url::parse(url)
            .map(|u| u.host)
            .unwrap_or_else(|_| scope.clone());
        let bridge = self.browsers.bridge();
        let _bridge_write = if bridge.is_some() {
            Some(self.browsers.bridge_mode_lock().write().await)
        } else {
            None
        };
        struct BridgeRouteRestoreGuard {
            bridge: Option<LoopbackProxyBridge>,
            primary: ProxyConfig,
            armed: bool,
        }
        impl Drop for BridgeRouteRestoreGuard {
            fn drop(&mut self) {
                if self.armed
                    && let Some(ref b) = self.bridge
                {
                    b.set_route(UpstreamRoute::StaticHttp(self.primary.clone()));
                }
            }
        }
        let mut restore_guard = BridgeRouteRestoreGuard {
            bridge: bridge.clone(),
            primary: primary_config.clone(),
            armed: bridge.is_some(),
        };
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
            let proto = lease.normalized_protocol();
            let server_label = format!("{}:{}", lease.host, lease.port);

            if let Some(b) = bridge.as_ref() {
                b.set_route(UpstreamRoute::ProxyHub(lease.clone()));
                s.desired_proxy = Some(b.proxy_url());
                s.desired_proxy_options = Some(vec![
                    ("server".into(), b.proxy_url()),
                    ("bypass".into(), NO_IMPLICIT_PROXY_BYPASS.into()),
                ]);
            } else {
                let lease_cfg = match lease.to_proxy_config(
                    primary_config.connect_timeout,
                    primary_config.read_timeout,
                    primary_config.write_timeout,
                ) {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                let Some((p, srv)) = lease_cfg.playwright_candidates().into_iter().next() else {
                    continue;
                };
                s.desired_proxy = Some(srv);
                s.desired_proxy_options = Some(lease_cfg.playwright_proxy(&p)?);
            }
            self.close_context(s).await;
            let mut started = self.now();
            let outcome = async {
                let _slot = self.browsers.navigation().await;
                started = self.now();
                let page = self.ensure_page(s, false).await?;
                self.load(&page, url, nav_timeout * 1000.0, limit, load_content)
                    .await
            }
            .await;
            let dur = self.since(started);
            let (sent, recv) = bridge.as_ref().map(|b| b.take_traffic()).unwrap_or((0, 0));
            match outcome {
                Ok(Some(result)) => {
                    let mut rep = UsageReport::for_lease(&lease, true);
                    rep.latency_ms = Some(dur.max(0.0) as u64);
                    rep.bytes_sent = Some(sent);
                    rep.bytes_received = Some(recv);
                    rep.target = Some(target_host.clone());
                    hub.enqueue_report(rep);
                    self.record(
                        url,
                        Entry {
                            channel: "proxyhub",
                            proxy: Some((proto, server_label)),
                            attempt,
                            status: "ok",
                            duration_ms: dur,
                            reason: format!(
                                "Успішно завантажено у браузері через ProxyHub ({})",
                                lease.redacted_label()
                            ),
                            error: None,
                        },
                    );
                    if keep_bridge_route_on_success {
                        restore_guard.armed = false;
                    }
                    return Ok(Some(result));
                }
                Ok(None) => {
                    hub.invalidate_sticky(&scope, lease.id);
                    let err = parse_error("Заглушка Incapsula у браузері через ProxyHub");
                    let mut rep = UsageReport::for_lease(&lease, false);
                    rep.latency_ms = Some(dur.max(0.0) as u64);
                    rep.bytes_sent = Some(sent);
                    rep.bytes_received = Some(recv);
                    rep.error = Some(err.message.clone());
                    rep.target = Some(target_host.clone());
                    hub.enqueue_report(rep);
                    self.record(
                        url,
                        Entry {
                            channel: "proxyhub",
                            proxy: Some((proto, server_label)),
                            attempt,
                            status: if idx + 1 < max_attempts {
                                "retry"
                            } else {
                                "error"
                            },
                            duration_ms: dur,
                            reason: "ProxyHub-проксі отримав заглушку Incapsula у браузері".into(),
                            error: Some(&err),
                        },
                    );
                    self.close_context(s).await;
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
                            proxy: Some((proto, server_label)),
                            attempt,
                            status: if idx + 1 < max_attempts {
                                "retry"
                            } else {
                                "error"
                            },
                            duration_ms: dur,
                            reason: "ProxyHub-проксі не впорався у браузері".into(),
                            error: Some(&err),
                        },
                    );
                    self.close_context(s).await;
                }
            }
        }
        drop(restore_guard);
        Ok(None)
    }

    /// The UA pool's part of the proxy path: the first Chromium protocol of up to two of its
    /// best proxies other than the configured one, each rated with `report_usage`.
    async fn via_pool(
        &self,
        s: &mut Session,
        url: &str,
        config: &ProxyConfig,
        nav_timeout: f64,
        limit: f64,
        load_content: bool,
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
        let count = candidates.len();
        for (idx, (item, cfg)) in candidates.iter().enumerate() {
            let idx = idx + 1;
            for (proto, server) in cfg.playwright_candidates().into_iter().take(1) {
                s.desired_proxy = Some(server.clone());
                s.desired_proxy_options = Some(cfg.playwright_proxy(&proto)?);
                self.close_context(s).await;
                let mut started = self.now();
                let outcome = async {
                    let _slot = self.browsers.navigation().await;
                    started = self.now();
                    let page = self.ensure_page(s, false).await?;
                    let loaded = self
                        .load(&page, url, nav_timeout * 1000.0, limit, load_content)
                        .await?;
                    let dur = self.since(started);
                    let Some(result) = loaded else {
                        return Ok(None);
                    };
                    pool.report_usage(&cfg.host, cfg.port, true, Some(dur), Some(&proto), None)?;
                    self.record(url, Entry {
                        channel: "proxy",
                        proxy: Some((proto.clone(), server.clone())),
                        attempt: format!("UA-пул #{idx}/{count}"),
                        status: "ok",
                        duration_ms: dur,
                        reason: format!(
                            "Успішно завантажено через резервний UA-проксі з пулу (рейтинг {}, основний проксі недоступний)",
                            score_text(item)
                        ),
                        error: None,
                    });
                    Ok(Some(result))
                }
                .await;
                let pool_err = match outcome {
                    Ok(Some(result)) => return Ok(Some(result)),
                    Ok(None) => {
                        parse_error("Заглушка замість даних графіка через UA-проксі з пулу")
                    }
                    Err(e) => redacted(cfg, e),
                };
                let dur = self.since(started);
                pool.report_usage(
                    &cfg.host,
                    cfg.port,
                    false,
                    Some(dur),
                    Some(&proto),
                    Some(&UsageError::Exception(pool_err.message.clone())),
                )?;
                self.record(
                    url,
                    Entry {
                        channel: "proxy",
                        proxy: Some((proto.clone(), server.clone())),
                        attempt: format!("UA-пул #{idx}/{count}"),
                        status: if idx < count { "retry" } else { "error" },
                        duration_ms: dur,
                        reason: format!(
                            "Резервний UA-проксі з пулу (рейтинг {}) не впорався у браузері",
                            score_text(item)
                        ),
                        error: Some(&pool_err),
                    },
                );
                self.close_context(s).await;
            }
        }
        Ok(None)
    }

    /// `await fetcher.aclose()`: the context, and the browser when the fetcher owns it.
    pub async fn aclose(&self) {
        let mut s = self.session.lock().await;
        self.aclose_locked(&mut s).await;
    }

    /// `await fetcher.aclose()` from a caller that holds the fetcher's lock (the address client
    /// closes its session inside `async with fetcher._lock`; the original's method takes no
    /// lock, and [`Self::aclose`] would wait for itself).
    pub async fn aclose_locked(&self, s: &mut Session) {
        s.parked_cookies = None;
        self.clear_saved_cache();
        self.close_context(s).await;
        if self.own_browsers {
            self.browsers.aclose().await;
        }
    }
}

impl Fetcher for BrowserFetcher {
    fn name(&self) -> String {
        Self::NAME.to_string()
    }

    fn fetch<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<FetchResult, ProxyError>> {
        Box::pin(self.fetch_with(url, true))
    }

    fn aclose(&self) -> BoxFuture<'_, ()> {
        Box::pin(BrowserFetcher::aclose(self))
    }

    fn settings(&self) -> Option<Arc<Settings>> {
        Some(self.settings.get())
    }

    fn set_settings(&self, settings: Arc<Settings>) {
        self.settings.set(settings);
        self.clear_saved_cache();
    }
}

struct DisposeContextGuard {
    context: Option<Arc<cdp::Context>>,
    lease: Option<BrowserLease>,
    pool: Arc<BrowserPool>,
    armed: bool,
}

impl Drop for DisposeContextGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        spawn_dispose_context(self.context.take(), self.lease.take(), self.pool.clone());
    }
}

struct CancelSessionDispose<'a> {
    fetcher: &'a BrowserFetcher,
    armed: bool,
}

impl Drop for CancelSessionDispose<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut s) = self.fetcher.session.try_lock() {
            let context = s.context.take();
            let lease = s.lease.take();
            (s.browser, s.page, s.active_proxy, s.active_proxy_auth) = (None, None, None, None);
            self.fetcher.publish_proxy(&s);
            spawn_dispose_context(context, lease, self.fetcher.browsers.clone());
        }
    }
}

fn spawn_dispose_context(
    context: Option<Arc<cdp::Context>>,
    lease: Option<BrowserLease>,
    pool: Arc<BrowserPool>,
) {
    if (context.is_some() || lease.is_some())
        && let Ok(handle) = tokio::runtime::Handle::try_current()
    {
        handle.spawn(async move {
            if let Some(ctx) = context {
                let _ =
                    tokio::time::timeout(Duration::from_secs_f64(CLOSE_TIMEOUT), ctx.close()).await;
            }
            if lease.is_some_and(BrowserLease::release_is_idle) {
                pool.recycle_if_idle().await;
            }
        });
    }
}

/// The browser side of `build_fetcher`: fetchers in one shared [`BrowserPool`] (the service's
/// `browsers`), or each with its own (`browsers=None`).
pub struct Browsers {
    pub pool: Option<Arc<BrowserPool>>,
    pub env: FetchEnv,
    /// For the browsers of fetchers without a shared pool.
    pub browser_env: BrowserEnv,
}

impl BrowserSide for Browsers {
    fn browser_fetcher(&self, settings: Arc<Settings>, park_idle: bool) -> Arc<dyn Fetcher> {
        Arc::new(BrowserFetcher::with_browser_env(
            settings,
            self.pool.clone(),
            park_idle,
            self.env.clone(),
            self.browser_env.clone(),
        ))
    }

    fn pool(&self) -> Option<proxy_pool_rs::port::api::UkrainianProxyPool> {
        self.env.pool.clone()
    }

    fn env(&self) -> Option<FetchEnv> {
        Some(self.env.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_private_atomic_creates_0600_file_replaces_and_refuses_existing_temp() {
        let root = std::env::temp_dir().join(format!(
            "fetchers-private-write-test-{}-{}",
            std::process::id(),
            hex_id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let target = root.join("dtek.json");
        let temp1 = root.join(".dtek-1.tmp");

        write_private_atomic(&target, &temp1, br#"{"cookies":[{"name":"a"}]}"#).unwrap();
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            r#"{"cookies":[{"name":"a"}]}"#
        );
        assert!(!temp1.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Atomic replacement of existing target succeeds with new content.
        let temp2 = root.join(".dtek-2.tmp");
        write_private_atomic(&target, &temp2, br#"{"cookies":[{"name":"b"}]}"#).unwrap();
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            r#"{"cookies":[{"name":"b"}]}"#
        );
        assert!(!temp2.exists());

        // Pre-existing temp file must be rejected by `create_new(true)` (no symlink follow)
        // and left untouched on disk.
        let occupied = root.join(".dtek-occupied.tmp");
        std::fs::write(&occupied, b"trap").unwrap();
        let err = write_private_atomic(&target, &occupied, b"secret").unwrap_err();
        assert_eq!(err.class, "OSError");
        assert_eq!(std::fs::read_to_string(&occupied).unwrap(), "trap");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            r#"{"cookies":[{"name":"b"}]}"#
        );

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn browser_pool_resolves_executable_via_blocking_pool_and_env_override() {
        let blocking_calls = Arc::new(AtomicU64::new(0));
        let counter = blocking_calls.clone();
        let blocking = blocking_pool::BlockingPool::new(move |job| {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::task::spawn_blocking(job)
        });
        let missing = std::env::temp_dir().join(format!("missing-browser-{}", hex_id()));
        let missing_str = missing.to_string_lossy().into_owned();
        let vars: VarsFn = Arc::new(move |name: &str| match name {
            "POWER_BROWSER_EXECUTABLE" => Some(missing_str.clone()),
            _ => None,
        });
        let pool = BrowserPool::with_env(
            None,
            BrowserEnv {
                executable: None,
                vars,
                message_log: None,
                start_timeout: 5.0,
                blocking,
            },
            Arc::new(|_, _| {}),
        );
        let Err(err) = pool.browser().await else {
            panic!("expected launch failure for missing explicit executable");
        };
        assert!(
            err.message.contains(&missing.display().to_string()),
            "expected explicit POWER_BROWSER_EXECUTABLE in error, got: {}",
            err.message
        );
        assert!(
            blocking_calls.load(Ordering::SeqCst) >= 1,
            "resolve_headless_shell must execute on BlockingPool"
        );
    }

    #[test]
    fn parse_swiftshader_mode_handles_all_variants() {
        for raw in [
            None,
            Some(""),
            Some("0"),
            Some("false"),
            Some("off"),
            Some("other"),
        ] {
            assert_eq!(parse_swiftshader_mode(raw), SwiftShaderMode::Default);
        }
        for raw in [Some("compositing"), Some(" COMPOSITING ")] {
            assert_eq!(
                parse_swiftshader_mode(raw),
                SwiftShaderMode::CompositingOnly
            );
        }
        for raw in [
            Some("1"),
            Some("true"),
            Some("on"),
            Some("yes"),
            Some("full"),
            Some(" FULL "),
        ] {
            assert_eq!(parse_swiftshader_mode(raw), SwiftShaderMode::Disabled);
        }
    }
}
