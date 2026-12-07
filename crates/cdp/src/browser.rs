//! Browser, context and page: the Playwright calls app/fetchers.py makes, over raw CDP and
//! with Playwright 1.64's semantics, never sending `Runtime.enable` (ADR-010).
//!
//! Page JS runs in the page's main world through `Runtime.evaluate` without a context id
//! (`wait_for_function`, `evaluate`), so the top-level `let DisconSchedule` is visible and no
//! execution-context event is needed; `content()` and the storage-state collection run in an
//! isolated world named like rebrowser-patches' utility world. No script is injected into new
//! documents and no `//# sourceURL` is added.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};

use crate::conn::{Connection, Event, MessageLog};
use crate::emulation::{Platform, emulated_media, user_agent_metadata};
use crate::error::Error;
use crate::launch::{LaunchArgs, Process, ProxySettings, default_args, should_proxy_loopback};

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// How to start the browser.
#[derive(Clone)]
pub struct LaunchOptions {
    pub executable: PathBuf,
    pub launch: LaunchArgs,
    /// The isolated world of `content()` (`REBROWSER_PATCHES_UTILITY_WORLD_NAME`, `util`).
    pub utility_world: String,
    /// Sees every CDP message.
    pub message_log: Option<MessageLog>,
    /// How long the browser may take to open its DevTools port.
    pub start_timeout: Duration,
}

/// A started Chromium (`browser`).
pub struct Browser {
    conn: Arc<Connection>,
    version: String,
    platform: Platform,
    process: tokio::sync::Mutex<Option<Process>>,
    launch_proxy: Option<ProxySettings>,
    utility_world: String,
    pages: Mutex<HashMap<String, Arc<watch::Sender<PageState>>>>,
}

impl Browser {
    /// `chromium.launch(headless=True, args=..., proxy=...)`.
    pub async fn launch(options: LaunchOptions) -> Result<Arc<Browser>, Error> {
        let fail = |e: Error| e.in_call("BrowserType.launch", &[]);
        let args = default_args(&options.launch).map_err(fail)?;
        let (process, url) = Process::start(&options.executable, &args, options.start_timeout)
            .await
            .map_err(fail)?;
        let conn = match Connection::connect(&url, options.message_log.clone()).await {
            Ok(conn) => conn,
            Err(e) => {
                process.finish(Duration::ZERO).await;
                return Err(fail(e));
            }
        };
        let version = match conn.send(None, "Browser.getVersion", json!({})).await {
            Ok(v) => v,
            Err(e) => {
                conn.shut();
                process.finish(Duration::ZERO).await;
                return Err(fail(e));
            }
        };
        let product = version["product"].as_str().unwrap_or_default();
        let browser = Arc::new(Browser {
            version: product.split_once('/').map_or(product, |p| p.1).to_string(),
            platform: Platform::of_user_agent(version["userAgent"].as_str().unwrap_or_default()),
            process: tokio::sync::Mutex::new(Some(process)),
            launch_proxy: options.launch.proxy.clone(),
            utility_world: options.utility_world.clone(),
            pages: Mutex::new(HashMap::new()),
            conn: conn.clone(),
        });
        let mut root = conn.listen("");
        let weak = Arc::downgrade(&browser);
        tokio::spawn(async move {
            while let Some(event) = root.recv().await {
                let Some(browser) = weak.upgrade() else {
                    return;
                };
                if event.method == "Target.detachedFromTarget"
                    && let Some(session) = event.params["sessionId"].as_str()
                {
                    browser.conn.forget(session);
                    if let Some(state) = lock(&browser.pages).remove(session) {
                        state.send_modify(|s| s.closed = true);
                    }
                }
            }
        });
        Ok(browser)
    }

    /// `browser.version`: the product version (`151.0.7922.34`).
    pub fn version(&self) -> &str {
        &self.version
    }

    /// `browser.is_connected()`.
    pub fn is_connected(&self) -> bool {
        !self.conn.is_closed()
    }

    /// The connection (for tests and diagnostics).
    pub fn connection(&self) -> &Arc<Connection> {
        &self.conn
    }

    /// `browser.close()`: `Browser.close` (up to half of `grace`), tears down the CDP connection,
    /// then waits up to the remaining `grace` before force-killing the browser process tree and
    /// removing its temporary profile off Tokio worker threads.
    pub async fn close(&self, grace: Duration) {
        let process = self.process.lock().await.take();
        let cdp_grace = grace / 2;
        let exit_grace = grace.saturating_sub(cdp_grace);
        if !self.conn.is_closed() {
            let _ =
                tokio::time::timeout(cdp_grace, self.conn.send(None, "Browser.close", json!({})))
                    .await;
        }
        self.conn.shut();
        if let Some(process) = process {
            process.finish(exit_grace).await;
        }
    }

    /// The browser process's id and temporary profile folder, while it has not been closed.
    pub async fn process_info(&self) -> Option<(Option<u32>, PathBuf)> {
        self.process
            .lock()
            .await
            .as_ref()
            .map(|p| (p.pid(), p.profile().to_path_buf()))
    }

    /// Whether the browser process has ended.
    pub async fn exited(&self) -> bool {
        match self.process.lock().await.as_mut() {
            Some(process) => process.exited(),
            None => true,
        }
    }

    /// `browser.new_context(...)`.
    pub async fn new_context(
        self: &Arc<Self>,
        options: ContextOptions,
    ) -> Result<Arc<Context>, Error> {
        let fail = |e: Error| e.in_call("Browser.new_context", &[]);
        let proxy = match &options.proxy {
            Some(p) => Some(p.normalized().map_err(fail)?),
            None => None,
        };
        let cookies = match &options.storage_cookies {
            Some(cookies) => Some(chromium_cookies(cookies).map_err(fail)?),
            None => None,
        };
        let mut params = json!({"disposeOnDetach": true});
        if let Some(proxy) = &proxy {
            params["proxyServer"] = json!(proxy.server);
            let bypass = proxy.bypass.as_deref().filter(|b| !b.is_empty());
            let list = if should_proxy_loopback(proxy.bypass.as_deref()) {
                Some(match bypass {
                    Some(b) => format!("<-loopback>,{b}"),
                    None => "<-loopback>".into(),
                })
            } else {
                bypass.map(str::to_string)
            };
            if let Some(list) = list {
                params["proxyBypassList"] = json!(list);
            }
        }
        let reply = self
            .conn
            .send(None, "Target.createBrowserContext", params)
            .await
            .map_err(fail)?;
        let id = reply["browserContextId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let credentials = proxy.as_ref().or(self.launch_proxy.as_ref()).and_then(|p| {
            let user = p.username.clone().filter(|u| !u.is_empty())?;
            Some((user, p.password.clone().unwrap_or_default()))
        });
        let context = Arc::new(Context {
            browser: self.clone(),
            id,
            options,
            credentials,
            shared: Arc::new(ContextShared {
                default_timeout: Mutex::new(30000.0),
                origins: Mutex::new(Vec::new()),
            }),
            pages: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        });
        if let Some(cookies) = cookies.filter(|c| !c.is_empty()) {
            let set = self
                .conn
                .send(
                    None,
                    "Storage.setCookies",
                    json!({"cookies": cookies, "browserContextId": context.id}),
                )
                .await;
            if let Err(e) = set {
                context.dispose().await;
                return Err(fail(e));
            }
        }
        Ok(context)
    }
}

/// Playwright's `rewriteCookies` checks and `toChromiumCookie` for `Storage.setCookies`.
fn chromium_cookies(cookies: &[Value]) -> Result<Vec<Value>, Error> {
    let mut out = Vec::new();
    for c in cookies {
        let has = |k: &str| {
            c.get(k)
                .is_some_and(|v| !v.is_null() && v != "" && v != &json!(false))
        };
        if !(has("url") || (has("domain") && has("path"))) {
            return Err(Error::plain(
                "Cookie should have a url or a domain/path pair",
            ));
        }
        if has("url") && has("domain") {
            return Err(Error::plain("Cookie should have either url or domain"));
        }
        if has("url") && has("path") {
            return Err(Error::plain("Cookie should have either url or path"));
        }
        if let Some(e) = c.get("expires").and_then(Value::as_f64)
            && ((e < 0.0 && e != -1.0) || e > 253_402_300_799.0)
        {
            return Err(Error::plain(
                "Cookie should have a valid expires, only -1 or a positive number for the unix timestamp in seconds is allowed",
            ));
        }
        let mut copy = Map::new();
        for key in [
            "name", "value", "url", "domain", "path", "expires", "httpOnly", "secure", "sameSite",
        ] {
            if let Some(v) = c.get(key).filter(|v| !v.is_null()) {
                copy.insert(key.into(), v.clone());
            }
        }
        if let Some(site) = c.get("partitionKey").filter(|v| !v.is_null()) {
            let cross = c
                .get("_crHasCrossSiteAncestor")
                .cloned()
                .unwrap_or(json!(true));
            copy.insert(
                "partitionKey".into(),
                json!({"topLevelSite": site, "hasCrossSiteAncestor": cross}),
            );
        }
        out.push(Value::Object(copy));
    }
    Ok(out)
}

/// The options of `browser.new_context` the app uses.
#[derive(Clone, Debug, Default)]
pub struct ContextOptions {
    pub locale: Option<String>,
    pub timezone_id: Option<String>,
    pub user_agent: Option<String>,
    pub viewport: Option<(u32, u32)>,
    pub proxy: Option<ProxySettings>,
    /// The `cookies` of a storage state (its `origins` are not restored, ADR-010).
    pub storage_cookies: Option<Vec<Value>>,
    /// WHATWG `URLPattern` rules passed to CDP `Network.setBlockedURLs` (`urlPatterns`) on each
    /// new page (`Default`: none).
    pub blocked_urls: Vec<String>,
}

struct ContextShared {
    default_timeout: Mutex<f64>,
    origins: Mutex<Vec<String>>,
}

/// A browser context (`BrowserContext`).
pub struct Context {
    browser: Arc<Browser>,
    id: String,
    options: ContextOptions,
    credentials: Option<(String, String)>,
    shared: Arc<ContextShared>,
    pages: Mutex<Vec<Arc<Page>>>,
    closed: AtomicBool,
}

struct OpenPageGuard<'a> {
    browser: &'a Browser,
    target_id: String,
    session: Option<String>,
    events_task: Option<tokio::task::AbortHandle>,
    armed: bool,
}

impl Drop for OpenPageGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(abort) = self.events_task.take() {
            abort.abort();
        }
        if let Some(session) = self.session.take() {
            self.browser.conn.forget(&session);
            lock(&self.browser.pages).remove(&session);
        }
        if !self.target_id.is_empty()
            && !self.browser.conn.is_closed()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let conn = self.browser.conn.clone();
            let target_id = std::mem::take(&mut self.target_id);
            handle.spawn(async move {
                let _ = conn
                    .send(None, "Target.closeTarget", json!({"targetId": target_id}))
                    .await;
            });
        }
    }
}

impl Context {
    /// The CDP `browserContextId`.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// `context.set_default_timeout(ms)`.
    pub fn set_default_timeout(&self, ms: f64) {
        *lock(&self.shared.default_timeout) = ms;
    }

    async fn dispose(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self
            .browser
            .conn
            .send(
                None,
                "Target.disposeBrowserContext",
                json!({"browserContextId": self.id}),
            )
            .await;
        for page in lock(&self.pages).drain(..) {
            page.state.send_modify(|s| s.closed = true);
        }
    }

    /// `context.close()`.
    pub async fn close(&self) {
        self.dispose().await;
    }

    /// `context.new_page()`.
    pub async fn new_page(&self) -> Result<Arc<Page>, Error> {
        self.open_page()
            .await
            .map_err(|e| e.in_call("BrowserContext.new_page", &[]))
    }

    async fn open_page(&self) -> Result<Arc<Page>, Error> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(Error::closed());
        }
        let conn = self.browser.conn.clone();
        let target = conn
            .send(
                None,
                "Target.createTarget",
                json!({"url": "about:blank", "browserContextId": self.id}),
            )
            .await?;
        let target_id = target["targetId"].as_str().unwrap_or_default().to_string();
        let mut guard = OpenPageGuard {
            browser: &self.browser,
            target_id: target_id.clone(),
            session: None,
            events_task: None,
            armed: true,
        };
        let attached = conn
            .send(
                None,
                "Target.attachToTarget",
                json!({"targetId": target_id, "flatten": true}),
            )
            .await?;
        let session = attached["sessionId"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        guard.session = Some(session.clone());
        let events = conn.listen(&session);
        let s = Some(session.as_str());
        let window = conn
            .send(s, "Browser.getWindowForTarget", json!({}))
            .await?;
        conn.send(s, "Page.enable", json!({})).await?;
        let tree = conn.send(s, "Page.getFrameTree", json!({})).await?;
        let frame = &tree["frameTree"]["frame"];
        let main_frame = frame["id"].as_str().unwrap_or_default().to_string();
        let state = Arc::new(watch::Sender::new(PageState {
            url: frame["url"].as_str().unwrap_or_default().to_string(),
            ..PageState::default()
        }));
        lock(&self.browser.pages).insert(session.clone(), state.clone());
        let page = Arc::new(Page {
            conn: conn.clone(),
            session: session.clone(),
            main_frame: main_frame.clone(),
            state: state.clone(),
            shared: self.shared.clone(),
            utility_world: self.browser.utility_world.clone(),
            utility_context: Mutex::new(None),
        });
        let events_handle = tokio::spawn(page_events(
            events,
            state.clone(),
            conn.clone(),
            session.clone(),
            main_frame,
            self.credentials.clone(),
            Arc::downgrade(&self.shared),
        ));
        guard.events_task = Some(events_handle.abort_handle());
        conn.send(
            s,
            "Page.setLifecycleEventsEnabled",
            json!({"enabled": true}),
        )
        .await?;
        // Enable the Network domain only when proxy credentials or URL blocking require it;
        // set all Network buffers to 0 so Chromium never buffers response bodies.
        if self.credentials.is_some() || !self.options.blocked_urls.is_empty() {
            conn.send(
                s,
                "Network.enable",
                json!({
                    "maxTotalBufferSize": 0,
                    "maxResourceBufferSize": 0,
                    "maxPostDataSize": 0
                }),
            )
            .await?;
        }
        if !self.options.blocked_urls.is_empty() {
            let patterns: Vec<Value> = self
                .options
                .blocked_urls
                .iter()
                .map(|p| json!({"urlPattern": p, "block": true}))
                .collect();
            conn.send(
                s,
                "Network.setBlockedURLs",
                json!({"urlPatterns": patterns}),
            )
            .await?;
        }
        if self.credentials.is_some() {
            conn.send(
                s,
                "Network.setCacheDisabled",
                json!({"cacheDisabled": true}),
            )
            .await?;
            conn.send(
                s,
                "Fetch.enable",
                json!({"handleAuthRequests": true, "patterns": [{"urlPattern": "*", "requestStage": "Request"}]}),
            )
            .await?;
        }
        conn.send(
            s,
            "Emulation.setFocusEmulationEnabled",
            json!({"enabled": true}),
        )
        .await?;
        let o = &self.options;
        if let Some((width, height)) = o.viewport {
            conn.send(
                s,
                "Browser.setWindowBounds",
                json!({"windowId": window["windowId"], "bounds": {"width": width, "height": height}}),
            )
            .await?;
            conn.send(
                s,
                "Emulation.setDeviceMetricsOverride",
                json!({"mobile": false, "width": width, "height": height, "screenWidth": width,
                       "screenHeight": height, "deviceScaleFactor": 1,
                       "screenOrientation": {"angle": 0, "type": "landscapePrimary"}}),
            )
            .await?;
        }
        if o.user_agent.is_some() || o.locale.is_some() {
            let agent = o.user_agent.clone().unwrap_or_default();
            let mut params = json!({"userAgent": agent});
            if let Some(locale) = &o.locale {
                params["acceptLanguage"] = json!(locale);
            }
            if !agent.is_empty() {
                params["userAgentMetadata"] = user_agent_metadata(&agent);
            }
            conn.send(s, "Emulation.setUserAgentOverride", params)
                .await?;
        }
        if let Some(locale) = &o.locale {
            conn.send(s, "Emulation.setLocaleOverride", json!({"locale": locale}))
                .await?;
        }
        if let Some(zone) = &o.timezone_id {
            conn.send(
                s,
                "Emulation.setTimezoneOverride",
                json!({"timezoneId": zone}),
            )
            .await?;
        }
        conn.send(
            s,
            "Page.setFontFamilies",
            self.browser.platform.font_families(),
        )
        .await?;
        conn.send(s, "Emulation.setEmulatedMedia", emulated_media())
            .await?;
        lock(&self.pages).push(page.clone());
        guard.armed = false;
        Ok(page)
    }

    /// `context.cookies()`: every cookie of the context, as Playwright gives them.
    pub async fn cookies(&self) -> Result<Vec<Value>, Error> {
        let reply = self
            .browser
            .conn
            .send(
                None,
                "Storage.getCookies",
                json!({"browserContextId": self.id}),
            )
            .await
            .map_err(|e| e.in_call("BrowserContext.cookies", &[]))?;
        let cookies = reply["cookies"].as_array().cloned().unwrap_or_default();
        Ok(cookies.iter().map(playwright_cookie).collect())
    }

    /// `context.storage_state()`: the cookies, and the `localStorage` of each page's origin
    /// that the context visited (read in the utility world). Origins no page shows any more
    /// are not visited again, as Playwright would.
    pub async fn storage_state(&self) -> Result<Value, Error> {
        let cookies = self.cookies().await.map_err(|e| {
            Error::new(
                e.class,
                e.message
                    .replace("BrowserContext.cookies", "BrowserContext.storage_state"),
            )
        })?;
        let visited = lock(&self.shared.origins).clone();
        let mut origins = Vec::new();
        let pages: Vec<Arc<Page>> = lock(&self.pages).clone();
        let mut seen = HashSet::new();
        for page in pages.iter().filter(|p| !p.is_closed()) {
            let Some(origin) = origin_of(&page.url()) else {
                continue;
            };
            if !visited.contains(&origin) || !seen.insert(origin.clone()) {
                continue;
            }
            if let Ok(JsValue::Json(items)) = page.utility_eval(LOCAL_STORAGE_JS).await
                && items.as_array().is_some_and(|a| !a.is_empty())
            {
                origins.push(json!({"origin": origin, "localStorage": items}));
            }
        }
        Ok(json!({"cookies": cookies, "origins": origins}))
    }
}

/// `new URL(url).origin` for http(s) URLs.
fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = rest.split(['/', '?', '#']).next()?;
    let host = host.rsplit_once('@').map_or(host, |p| p.1);
    Some(format!("{scheme}://{host}"))
}

/// A cookie of `Storage.getCookies` in Playwright's shape (`doGetCookies`).
fn playwright_cookie(c: &Value) -> Value {
    let mut out = Map::new();
    for key in [
        "name", "value", "domain", "path", "expires", "httpOnly", "secure",
    ] {
        out.insert(key.into(), c.get(key).cloned().unwrap_or(Value::Null));
    }
    out.insert(
        "sameSite".into(),
        c.get("sameSite").cloned().unwrap_or(json!("Lax")),
    );
    if let Some(key) = c.get("partitionKey").filter(|v| !v.is_null()) {
        out.insert(
            "_crHasCrossSiteAncestor".into(),
            key["hasCrossSiteAncestor"].clone(),
        );
        out.insert("partitionKey".into(), key["topLevelSite"].clone());
    }
    Value::Object(out)
}

const LOCAL_STORAGE_JS: &str = "(() => Object.keys(localStorage).map(name => ({ name, value: localStorage.getItem(name) })))()";

/// `page.content()` (Playwright's `documentContent(false)`).
const CONTENT_JS: &str = "(() => { let content = ''; if (document.doctype) content = new XMLSerializer().serializeToString(document.doctype); const root = document.documentElement; if (!root) return content; return content + root.outerHTML; })()";

/// Playwright 1.64's in-page serializer of evaluation results (`utilityScriptSerializers.ts`,
/// `serializeAsCallArgument` without the extended serialization, as `UtilityScript.jsonValue`
/// calls it), as an arrow function taking the value. `undefined`, `NaN`, `±Infinity`, `-0`,
/// BigInt, Date, URL, RegExp, Error, typed arrays, shared references and DOM objects get the
/// tags the driver understands; JSON alone would drop or change them.
const SERIALIZE_JS: &str = r#"(() => {
const tagged = (obj, ctor, tag) => { try { return obj instanceof ctor || Object.prototype.toString.call(obj) === tag; } catch (e) { return false; } };
const isError = (obj) => { try { return obj instanceof Error || obj && Object.getPrototypeOf(obj)?.name === "Error"; } catch (e) { return false; } };
const kinds = { i8: Int8Array, ui8: Uint8Array, ui8c: Uint8ClampedArray, i16: Int16Array, ui16: Uint16Array, i32: Int32Array, ui32: Uint32Array, f32: Float32Array, f64: Float64Array, bi64: BigInt64Array, bui64: BigUint64Array };
const base64 = (array) => { if ("toBase64" in array) return array.toBase64(); return btoa(Array.from(new Uint8Array(array.buffer, array.byteOffset, array.byteLength)).map((b) => String.fromCharCode(b)).join("")); };
const serialize = (value, info) => {
  if (value && typeof value === "object") {
    if (typeof globalThis.Window === "function" && value instanceof globalThis.Window) return "ref: <Window>";
    if (typeof globalThis.Document === "function" && value instanceof globalThis.Document) return "ref: <Document>";
    if (typeof globalThis.Node === "function" && value instanceof globalThis.Node) return "ref: <Node>";
  }
  return inner(value, info);
};
const inner = (value, info) => {
  if (typeof value === "symbol") return { v: "undefined" };
  if (Object.is(value, undefined)) return { v: "undefined" };
  if (Object.is(value, null)) return { v: "null" };
  if (Object.is(value, NaN)) return { v: "NaN" };
  if (Object.is(value, Infinity)) return { v: "Infinity" };
  if (Object.is(value, -Infinity)) return { v: "-Infinity" };
  if (Object.is(value, -0)) return { v: "-0" };
  if (typeof value === "boolean" || typeof value === "number" || typeof value === "string") return value;
  if (typeof value === "bigint") return { bi: value.toString() };
  if (isError(value)) {
    const stack = value.stack?.startsWith(value.name + ": " + value.message) ? value.stack : value.name + ": " + value.message + "\n" + value.stack;
    return { e: { n: value.name, m: value.message, s: stack } };
  }
  if (tagged(value, Date, "[object Date]")) return { d: value.toJSON() };
  if (tagged(value, URL, "[object URL]")) return { u: value.toJSON() };
  if (tagged(value, RegExp, "[object RegExp]")) return { r: { p: value.source, f: value.flags } };
  for (const [k, ctor] of Object.entries(kinds)) {
    if (tagged(value, ctor, "[object " + ctor.name + "]")) return { ta: { b: base64(value), k } };
  }
  if (tagged(value, ArrayBuffer, "[object ArrayBuffer]")) return { ab: { b: base64(new Uint8Array(value)) } };
  const id = info.visited.get(value);
  if (id) return { ref: id };
  if (Array.isArray(value)) {
    const a = [];
    const id2 = ++info.lastId;
    info.visited.set(value, id2);
    for (let i = 0; i < value.length; ++i) a.push(serialize(value[i], info));
    return { a, id: id2 };
  }
  if (typeof value === "object") {
    const o = [];
    const id2 = ++info.lastId;
    info.visited.set(value, id2);
    for (const name of Object.keys(value)) {
      let item;
      try { item = value[name]; } catch (e) { continue; }
      if (name === "toJSON" && typeof item === "function") o.push({ k: name, v: { o: [], id: 0 } });
      else o.push({ k: name, v: serialize(item, info) });
    }
    let wrapper;
    try { if (o.length === 0 && value.toJSON && typeof value.toJSON === "function") wrapper = { value: value.toJSON() }; } catch (e) {}
    if (wrapper) return inner(wrapper.value, info);
    return { o, id: id2 };
  }
  if (typeof value === "function" && value.name.startsWith("__pw_fn_")) return { fn: value.name };
};
return (value) => { if (value === undefined) return undefined; try { return serialize(value, { visited: new Map(), lastId: 0 }); } catch (e) { return undefined; } };
})()"#;

/// A value a page evaluation returned by value.
#[derive(Clone, Debug, PartialEq)]
pub enum JsValue {
    Undefined,
    Json(Value),
    /// `NaN`, `Infinity`, `-Infinity`, `-0` or a BigInt (`123n`).
    Unserializable(String),
}

/// `waitUntil` of `page.goto`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitUntil {
    Commit,
    DomContentLoaded,
    Load,
}

impl WaitUntil {
    fn name(self) -> &'static str {
        match self {
            WaitUntil::Commit => "commit",
            WaitUntil::DomContentLoaded => "domcontentloaded",
            WaitUntil::Load => "load",
        }
    }
}

#[derive(Clone, Debug)]
struct Commit {
    seq: u64,
    loader: String,
    url: String,
}

#[derive(Clone, Debug, Default)]
struct PageState {
    url: String,
    fired: Vec<&'static str>,
    commits: Vec<Commit>,
    commit_seq: u64,
    same_document: u64,
    closed: bool,
}

impl PageState {
    /// The main frame reached a lifecycle event (Playwright's `onLifecycleEvent`; its
    /// "event fired" lines go to the debug log only, never into an error's call log).
    fn fire(&mut self, event: &'static str) {
        if !self.fired.contains(&event) {
            self.fired.push(event);
        }
    }
}

/// A page of a context.
pub struct Page {
    conn: Arc<Connection>,
    session: String,
    main_frame: String,
    state: Arc<watch::Sender<PageState>>,
    shared: Arc<ContextShared>,
    utility_world: String,
    /// Cached `(commit_seq, executionContextId)` for `self.utility_world` so repeated
    /// `content()` / `storage_state()` calls on the same document reuse one isolated world.
    utility_context: Mutex<Option<(u64, Value)>>,
}

/// The texts of errors that mean the evaluation's document went away (a navigation).
fn context_lost(e: &Error) -> bool {
    [
        "Execution context was destroyed",
        "Cannot find context with specified id",
        "Cannot find default execution context",
        "Inspected target navigated or closed",
        "Promise was collected",
    ]
    .iter()
    .any(|m| e.message.contains(m))
}

/// `helper.completeUserURL`.
fn complete_user_url(url: &str) -> String {
    if url.starts_with("localhost") || url.starts_with("127.0.0.1") {
        format!("http://{url}")
    } else {
        url.to_string()
    }
}

fn remaining(deadline: Option<Instant>) -> Option<Duration> {
    deadline.map(|d| d.saturating_duration_since(Instant::now()))
}

impl Page {
    /// `page.is_closed()`.
    pub fn is_closed(&self) -> bool {
        self.state.borrow().closed
    }

    /// `page.url`: the main frame's URL as of its last commit.
    pub fn url(&self) -> String {
        self.state.borrow().url.clone()
    }

    /// The CDP session of the page.
    pub fn session(&self) -> &str {
        &self.session
    }

    async fn send(&self, method: &str, params: Value) -> Result<Value, Error> {
        self.conn.send(Some(&self.session), method, params).await
    }

    /// `page.goto(url, wait_until=..., timeout=ms)`. HTTP error statuses are not errors.
    pub async fn goto(
        &self,
        url: &str,
        wait_until: WaitUntil,
        timeout_ms: f64,
    ) -> Result<(), Error> {
        let url = complete_user_url(url);
        let log = [format!(
            "navigating to \"{url}\", waiting until \"{}\"",
            wait_until.name()
        )];
        let result = match (timeout_ms > 0.0)
            .then(|| Duration::try_from_secs_f64(timeout_ms / 1000.0).ok())
            .flatten()
        {
            Some(limit) => tokio::time::timeout(limit, self.navigate(&url, wait_until))
                .await
                .unwrap_or_else(|_| Err(Error::timeout(timeout_ms))),
            None => self.navigate(&url, wait_until).await,
        };
        result.map_err(|e| e.in_call("Page.goto", &log))
    }

    async fn navigate(&self, url: &str, wait_until: WaitUntil) -> Result<(), Error> {
        let mut rx = self.state.subscribe();
        let (seq, same) = {
            let s = rx.borrow_and_update();
            if s.closed {
                return Err(Error::closed());
            }
            (s.commit_seq, s.same_document)
        };
        let reply = self
            .send(
                "Page.navigate",
                json!({"url": url, "frameId": self.main_frame, "referrerPolicy": "unsafeUrl"}),
            )
            .await?;
        if let Some(text) = reply["errorText"].as_str().filter(|t| !t.is_empty()) {
            return Err(Error::plain(format!("{text} at {url}")));
        }
        match reply["loaderId"].as_str() {
            Some(loader) => {
                let state = rx
                    .wait_for(|s| s.closed || s.commits.iter().any(|c| c.seq > seq))
                    .await
                    .map_err(|_| Error::closed())?;
                let Some(first) = state.commits.iter().find(|c| c.seq > seq).cloned() else {
                    return Err(Error::closed());
                };
                if first.loader != loader {
                    return Err(Error::plain(format!(
                        "Navigation to \"{url}\" is interrupted by another navigation to \"{}\"",
                        first.url
                    )));
                }
            }
            None => {
                rx.wait_for(|s| s.closed || s.same_document > same)
                    .await
                    .map_err(|_| Error::closed())?;
            }
        }
        let name = wait_until.name();
        let state = rx
            .wait_for(|s| s.closed || s.fired.contains(&name))
            .await
            .map_err(|_| Error::closed())?;
        if state.closed && !state.fired.contains(&name) {
            return Err(Error::closed());
        }
        Ok(())
    }

    /// `Runtime.evaluate` of `expression` in the main world, by value, awaiting a promise,
    /// with a user gesture as Playwright's evaluations have.
    async fn main_eval(&self, expression: &str) -> Result<JsValue, Error> {
        let reply = self
            .send(
                "Runtime.evaluate",
                json!({"expression": expression, "returnByValue": true, "awaitPromise": true,
                       "userGesture": true}),
            )
            .await?;
        remote_value(&reply)
    }

    async fn utility_eval(&self, expression: &str) -> Result<JsValue, Error> {
        let seq = self.state.borrow().commit_seq;
        let cached = lock(&self.utility_context)
            .as_ref()
            .and_then(|(cached_seq, id)| (*cached_seq == seq).then(|| id.clone()));
        if let Some(context_id) = cached {
            match self
                .send(
                    "Runtime.evaluate",
                    json!({"expression": expression, "contextId": context_id,
                           "returnByValue": true, "awaitPromise": true, "userGesture": true}),
                )
                .await
            {
                Ok(reply) => return remote_value(&reply),
                Err(e) if context_lost(&e) => {
                    let mut guard = lock(&self.utility_context);
                    if guard.as_ref().is_some_and(|(s, _)| *s == seq) {
                        *guard = None;
                    }
                }
                Err(e) => return Err(e),
            }
        }
        let seq = self.state.borrow().commit_seq;
        let world = self
            .send(
                "Page.createIsolatedWorld",
                json!({"frameId": self.main_frame, "worldName": self.utility_world,
                       "grantUniveralAccess": true}),
            )
            .await?;
        let context_id = world["executionContextId"].clone();
        if !context_id.is_null() && self.state.borrow().commit_seq == seq {
            *lock(&self.utility_context) = Some((seq, context_id.clone()));
        }
        let reply = self
            .send(
                "Runtime.evaluate",
                json!({"expression": expression, "contextId": context_id,
                       "returnByValue": true, "awaitPromise": true, "userGesture": true}),
            )
            .await?;
        remote_value(&reply)
    }

    /// `page.wait_for_function(js)` with the context's default timeout: polls the predicate in
    /// the main world on every animation frame (Playwright's `raf` polling) until it returns a
    /// truthy value; a navigation in between starts it again in the new document.
    pub async fn wait_for_function(&self, js: &str) -> Result<(), Error> {
        let timeout_ms = *lock(&self.shared.default_timeout);
        self.wait_for_function_timeout(js, timeout_ms).await
    }

    /// `page.wait_for_function(js, timeout=ms)` (0: no limit).
    pub async fn wait_for_function_timeout(&self, js: &str, timeout_ms: f64) -> Result<(), Error> {
        let deadline = (timeout_ms > 0.0)
            .then(|| Duration::try_from_secs_f64(timeout_ms / 1000.0).ok())
            .flatten()
            .map(|d| Instant::now() + d);
        let result = self.poll(js, deadline, timeout_ms).await;
        result.map_err(|e| e.in_call("Page.wait_for_function", &[]))
    }

    async fn poll(
        &self,
        js: &str,
        deadline: Option<Instant>,
        timeout_ms: f64,
    ) -> Result<(), Error> {
        loop {
            if self.is_closed() {
                return Err(Error::closed());
            }
            let left = remaining(deadline);
            if left.is_some_and(|d| d.is_zero()) {
                return Err(Error::timeout(timeout_ms));
            }
            let page_ms = left.map_or(-1.0, |d| d.as_secs_f64() * 1000.0);
            let expression = format!(
                "(() => {{ const predicate = ({js}); return new Promise((resolve, reject) => {{ \
                 const end = {page_ms} < 0 ? Infinity : performance.now() + {page_ms}; \
                 const poll = () => {{ let value; try {{ value = predicate(); }} catch (error) {{ reject(error); return; }} \
                 if (value) {{ resolve(true); return; }} if (performance.now() >= end) {{ resolve(false); return; }} \
                 setTimeout(poll, end === Infinity ? 50 : Math.max(1, Math.min(50, Math.ceil(end - performance.now())))); }}; poll(); }}); }})()"
            );
            let attempt = self.main_eval(&expression);
            let outcome = match left {
                Some(d) => match tokio::time::timeout(d, attempt).await {
                    Ok(outcome) => outcome,
                    Err(_) => return Err(Error::timeout(timeout_ms)),
                },
                None => attempt.await,
            };
            match outcome {
                Ok(JsValue::Json(Value::Bool(true))) => return Ok(()),
                Ok(_) => {}
                Err(e) if context_lost(&e) => {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// `page.content()`: the document's HTML with its doctype, read in the utility world.
    pub async fn content(&self) -> Result<String, Error> {
        loop {
            if self.is_closed() {
                return Err(Error::closed().in_call("Page.content", &[]));
            }
            match self.utility_eval(CONTENT_JS).await {
                Ok(JsValue::Json(Value::String(html))) => return Ok(html),
                Ok(_) => return Ok(String::new()),
                Err(e) if context_lost(&e) => {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                Err(e) => return Err(e.in_call("Page.content", &[])),
            }
        }
    }

    /// `page.evaluate(js)` for a function text without arguments, in the main world.
    pub async fn evaluate(&self, js: &str) -> Result<JsValue, Error> {
        if self.is_closed() {
            return Err(Error::closed().in_call("Page.evaluate", &[]));
        }
        match self.main_eval(&format!("({js})()")).await {
            Err(e) if context_lost(&e) => Err(Error::plain(
                "Execution context was destroyed, most likely because of a navigation",
            )
            .in_call("Page.evaluate", &[])),
            other => other.map_err(|e| e.in_call("Page.evaluate", &[])),
        }
    }
}

impl Page {
    /// `page.evaluate(js)` as Playwright runs it: the expression is evaluated in the main world,
    /// a function is called, a promise awaited, and the result serialized in the page by
    /// Playwright's serializer (`SERIALIZE_JS`); returns that serialized value (`{"v":
    /// "undefined"}` for `undefined`), which the driver parses and hands to the client again.
    pub async fn evaluate_serialized(&self, js: &str) -> Result<Value, Error> {
        self.serialized_call(js, "").await
    }

    /// `page.evaluate(js, arg)` as Playwright runs it: [`Self::evaluate_serialized`] with the
    /// function called with `arg`. The argument arrives as Playwright's in-page parser
    /// (`parseEvaluationResultValue`) builds it from Python's `serialize_argument`: JSON values,
    /// objects rebuilt key by key with `__proto__` keys dropped. Python's `page.evaluate(js)`
    /// passes `None`: `evaluate_serialized_with(js, &Value::Null)` is that call.
    pub async fn evaluate_serialized_with(&self, js: &str, arg: &Value) -> Result<Value, Error> {
        let text = Value::String(arg.to_string()).to_string();
        let parsed = [
            "((v) => { const parse = (v) => { if (Array.isArray(v)) return v.map(parse); \
             if (v && typeof v === \"object\") { const r = {}; for (const k of Object.keys(v)) \
             { if (k === \"__proto__\") continue; r[k] = parse(v[k]); } return r; } return v; }; \
             return parse(v); })(JSON.parse(",
            &text,
            "))",
        ]
        .concat();
        self.serialized_call(js, &parsed).await
    }

    /// The evaluation of [`Self::evaluate_serialized`], calling a function result with the
    /// expression `arg` (empty: no argument).
    async fn serialized_call(&self, js: &str, arg: &str) -> Result<Value, Error> {
        if self.is_closed() {
            return Err(Error::closed().in_call("Page.evaluate", &[]));
        }
        let expression = [
            "(() => { const jsonValue = ",
            SERIALIZE_JS,
            "; let result = (",
            js,
            "\n); if (typeof result === \"function\") result = result(",
            arg,
            "); if (result && typeof result === \"object\" && typeof result.then === \"function\") \
             return (async () => jsonValue(await result))(); return jsonValue(result); })()",
        ]
        .concat();
        match self.main_eval(&expression).await {
            Ok(JsValue::Json(value)) => Ok(value),
            Ok(_) => Ok(json!({"v": "undefined"})),
            Err(e) if context_lost(&e) => Err(Error::plain(
                "Execution context was destroyed, most likely because of a navigation",
            )
            .in_call("Page.evaluate", &[])),
            Err(e) => Err(e.in_call("Page.evaluate", &[])),
        }
    }
}

/// The value of a `Runtime.evaluate` reply, or its exception.
fn remote_value(reply: &Value) -> Result<JsValue, Error> {
    if let Some(details) = reply.get("exceptionDetails") {
        let exception = &details["exception"];
        let text = exception["description"]
            .as_str()
            .or_else(|| exception["value"].as_str())
            .or_else(|| details["text"].as_str())
            .unwrap_or("Error");
        return Err(Error::plain(text));
    }
    let result = &reply["result"];
    if let Some(value) = result.get("value") {
        return Ok(JsValue::Json(value.clone()));
    }
    if let Some(text) = result["unserializableValue"].as_str() {
        return Ok(JsValue::Unserializable(text.to_string()));
    }
    Ok(JsValue::Undefined)
}

const MAX_AUTH_ATTEMPTS: usize = 256;

/// The page's event loop: frame commits and lifecycle of the main frame, visited origins,
/// proxy authentication (`Fetch.authRequired`) and the continuation of paused requests.
async fn page_events(
    mut events: mpsc::Receiver<Event>,
    state: Arc<watch::Sender<PageState>>,
    conn: Arc<Connection>,
    session: String,
    main_frame: String,
    credentials: Option<(String, String)>,
    shared: Weak<ContextShared>,
) {
    let mut attempted: HashSet<String> = HashSet::new();
    let mut attempted_order: VecDeque<String> = VecDeque::new();
    while let Some(event) = events.recv().await {
        let p = &event.params;
        match event.method.as_str() {
            "Page.frameNavigated" if p["frame"]["id"] == main_frame.as_str() => {
                attempted.clear();
                attempted_order.clear();
                let frame = &p["frame"];
                let url = format!(
                    "{}{}",
                    frame["url"].as_str().unwrap_or_default(),
                    frame["urlFragment"].as_str().unwrap_or_default()
                );
                if let (Some(origin), Some(shared)) = (origin_of(&url), shared.upgrade()) {
                    let mut origins = lock(&shared.origins);
                    if !origins.contains(&origin) {
                        origins.push(origin);
                    }
                }
                let loader = frame["loaderId"].as_str().unwrap_or_default().to_string();
                state.send_modify(|s| {
                    s.url = url.clone();
                    s.commit_seq += 1;
                    let seq = s.commit_seq;
                    s.commits.push(Commit { seq, loader, url });
                    if s.commits.len() > 32 {
                        s.commits.remove(0);
                    }
                    s.fired.clear();
                    s.fire("commit");
                });
            }
            "Page.navigatedWithinDocument" if p["frameId"] == main_frame.as_str() => {
                let url = p["url"].as_str().unwrap_or_default().to_string();
                state.send_modify(|s| {
                    s.url = url;
                    s.same_document += 1;
                });
            }
            "Page.lifecycleEvent" if p["frameId"] == main_frame.as_str() => {
                let name = match p["name"].as_str() {
                    Some("DOMContentLoaded") => Some("domcontentloaded"),
                    Some("load") => Some("load"),
                    _ => None,
                };
                if let Some(name) = name {
                    state.send_modify(|s| s.fire(name));
                }
            }
            "Fetch.requestPaused" => {
                let id = p["requestId"].clone();
                let (conn, session) = (conn.clone(), session.clone());
                tokio::spawn(async move {
                    let _ = conn
                        .send(
                            Some(&session),
                            "Fetch.continueRequest",
                            json!({"requestId": id}),
                        )
                        .await;
                });
            }
            "Fetch.authRequired" => {
                let id = p["requestId"].as_str().unwrap_or_default().to_string();
                let is_proxy = p["authChallenge"]["source"].as_str() == Some("Proxy");
                let response = if !is_proxy {
                    json!({"response": "Default"})
                } else if attempted.contains(&id) {
                    json!({"response": "CancelAuth"})
                } else if let Some((user, password)) = &credentials {
                    if attempted.insert(id.clone()) {
                        if attempted_order.len() >= MAX_AUTH_ATTEMPTS
                            && let Some(oldest) = attempted_order.pop_front()
                        {
                            attempted.remove(&oldest);
                        }
                        attempted_order.push_back(id.clone());
                    }
                    json!({"response": "ProvideCredentials", "username": user, "password": password})
                } else {
                    json!({"response": "Default"})
                };
                let (conn, session) = (conn.clone(), session.clone());
                tokio::spawn(async move {
                    let _ = conn
                        .send(
                            Some(&session),
                            "Fetch.continueWithAuth",
                            json!({"requestId": id, "authChallengeResponse": response}),
                        )
                        .await;
                });
            }
            "Inspector.detached" => break,
            _ => {}
        }
    }
    state.send_modify(|s| s.closed = true);
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_kills_hung_browser_shuts_conn_and_removes_profile_within_budget() {
        // Silent WS server: never responds to `Browser.close` (simulates a hung Chromium).
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            while let Some(Ok(msg)) = ws.next().await {
                if msg.is_close() {
                    break;
                }
            }
        });

        let ws_url = format!("ws://127.0.0.1:{port}/devtools/browser/hung");
        let conn = Connection::connect(&ws_url, None).await.expect("connect");
        let process = Process::spawn_sleeper_for_test().expect("spawn sleeper");
        let pid = process.pid().expect("pid");
        let profile = process.profile().to_path_buf();
        assert!(profile.is_dir());

        let browser = Arc::new(Browser {
            conn,
            version: "test".into(),
            platform: Platform::Linux,
            process: tokio::sync::Mutex::new(Some(process)),
            launch_proxy: None,
            utility_world: "util".into(),
            pages: Mutex::new(HashMap::new()),
        });

        let grace = Duration::from_millis(200);
        let started = Instant::now();
        // Even wrapped in an outer timeout slightly larger than `grace` (as BrowserPool does),
        // `Browser::close` splits `grace`, shuts the CDP connection, kills the hung process tree,
        // and removes the temporary profile without being cancelled before `process.finish()`.
        tokio::time::timeout(grace + Duration::from_secs(4), browser.close(grace))
            .await
            .expect("close must finish within budget");

        assert!(!browser.is_connected(), "close must call conn.shut()");
        assert!(browser.exited().await);
        assert!(
            !profile.exists(),
            "temporary profile {} should have been removed",
            profile.display()
        );
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "hung close took {:?}",
            started.elapsed()
        );
        // Confirm the sleeper process is dead (give OS a brief moment to reap).
        let mut dead = false;
        for _ in 0..20 {
            if crate::launch::process_alive(pid) == Some(false) {
                dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(dead, "hung process {pid} survived Browser::close");
        server.abort();
    }
}
