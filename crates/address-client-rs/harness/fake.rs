//! The scripted fake `BrowserFetcher` and pages of the twin (`FakeBrowserFetcher`, `FakePage`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::Duration;

use fetchers_rs::port::api::{BoxFuture, ProxyError};
use py_value::PyValue;
use serde_json::Value;
use tokio::sync::{Mutex, MutexGuard, watch};

use crate::port::api::{AddressFetcher, AddressPage, CONTEXT_JS, LOOKUP_JS, LOOKUP_STATE_JS};

pub type Proxy = Option<(String, Option<(String, String)>)>;

pub fn lock<T>(m: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn assertion() -> ProxyError {
    ProxyError::new("AssertionError", "")
}

/// What a `set` step changes.
pub struct Cfg {
    pub packet: PyValue,
    pub packets: VecDeque<PyValue>,
    pub fetch_errors: VecDeque<Option<ProxyError>>,
    pub errors: std::collections::HashMap<String, ProxyError>,
    pub hold: Option<watch::Sender<bool>>,
    pub initial_context: PyValue,
    pub fetch_proxy: Proxy,
    pub via_proxy: Proxy,
}

/// What the state step shows of the fake.
#[derive(Default)]
pub struct Counts {
    pub fetch_urls: Vec<String>,
    pub proxy_fallbacks: Vec<bool>,
    pub via_proxy_urls: Vec<String>,
    pub request_arguments: Vec<Value>,
    pub active: i64,
    pub max_active: i64,
    pub save_count: i64,
    pub close_count: i64,
    pub park_count: i64,
    pub close_lock_states: Vec<bool>,
}

pub struct Shared {
    pub cfg: StdMutex<Cfg>,
    pub counts: StdMutex<Counts>,
    pub entered: watch::Sender<bool>,
    pub session: Mutex<Option<Arc<FakePage>>>,
    pub proxy: StdMutex<Proxy>,
    pub via_proxy: bool,
    pub park: bool,
}

impl Shared {
    pub fn error(&self, key: &str) -> Option<ProxyError> {
        lock(&self.cfg).errors.get(key).cloned()
    }

    pub fn locked(&self) -> bool {
        self.session.try_lock().is_err()
    }
}

pub struct Fake(pub Arc<Shared>);

pub struct FakePage {
    shared: Weak<Shared>,
    pub closed: AtomicBool,
    pub context: StdMutex<PyValue>,
}

/// `_lookup_state(context)` of the tests.
fn lookup_state(context: &PyValue) -> Result<PyValue, ProxyError> {
    let no_get = |v: &PyValue| {
        ProxyError::new(
            "AttributeError",
            format!("'{}' object has no attribute 'get'", v.type_name()),
        )
    };
    let PyValue::Dict(map) = context else {
        return Err(no_get(context));
    };
    let kind = match map.get("streets") {
        Some(PyValue::List(_)) => PyValue::Str("list".into()),
        Some(PyValue::Dict(_)) => PyValue::Str("dict".into()),
        _ => PyValue::Null,
    };
    let fact = map.get("fact").filter(|f| f.truthy());
    let update = match fact {
        None => None,
        Some(PyValue::Dict(f)) => f.get("update").filter(|u| u.truthy()).cloned(),
        Some(other) => return Err(no_get(other)),
    };
    let update = update.unwrap_or(PyValue::Str(String::new()));
    Ok(PyValue::Dict(
        [
            ("street_catalog".to_string(), kind),
            ("update".to_string(), update),
        ]
        .into(),
    ))
}

/// `owner.active -= 1` in the `finally` of a lookup, also when it is dropped.
struct Active(Arc<Shared>);

impl Drop for Active {
    fn drop(&mut self) {
        lock(&self.0.counts).active -= 1;
    }
}

impl FakePage {
    async fn lookup(
        &self,
        shared: Arc<Shared>,
        arg: Option<&Value>,
    ) -> Result<PyValue, ProxyError> {
        {
            let mut counts = lock(&shared.counts);
            counts
                .request_arguments
                .push(arg.cloned().unwrap_or(Value::Null));
            counts.active += 1;
            counts.max_active = counts.max_active.max(counts.active);
        }
        let active = Active(shared.clone());
        shared.entered.send_replace(true);
        let hold = lock(&shared.cfg)
            .hold
            .as_ref()
            .map(watch::Sender::subscribe);
        if let Some(mut hold) = hold {
            let _ = hold.wait_for(|released| *released).await;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(active);
        if let Some(e) = shared.error("lookup_error") {
            return Err(e);
        }
        let packet = {
            let mut cfg = lock(&shared.cfg);
            cfg.packets
                .pop_front()
                .unwrap_or_else(|| cfg.packet.clone())
        };
        let mut packet = match packet.into_dict() {
            Ok(packet) => packet,
            Err(other) => return Ok(other),
        };
        if !packet.contains_key("transport_error") {
            let mut context = lock(&self.context);
            let value = packet
                .entry("context".to_string())
                .or_insert_with(|| context.clone());
            *context = value.clone();
        }
        Ok(PyValue::Dict(packet))
    }
}

impl AddressPage for FakePage {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn wait_for_function<'a>(
        &'a self,
        js: &'a str,
        _timeout_ms: f64,
    ) -> BoxFuture<'a, Result<(), ProxyError>> {
        Box::pin(async move {
            let shared = self.shared.upgrade().ok_or_else(assertion)?;
            if !shared.locked() || !js.contains("jQuery.ajax") {
                return Err(assertion());
            }
            shared.error("wait_error").map_or(Ok(()), Err)
        })
    }

    fn evaluate<'a>(
        &'a self,
        js: &'a str,
        arg: Option<&'a Value>,
    ) -> BoxFuture<'a, Result<PyValue, ProxyError>> {
        Box::pin(async move {
            let shared = self.shared.upgrade().ok_or_else(assertion)?;
            if !shared.locked() {
                return Err(assertion());
            }
            let context = lock(&self.context).clone();
            match js {
                CONTEXT_JS => shared.error("context_error").map_or(Ok(context), Err),
                LOOKUP_STATE_JS => match shared.error("state_error") {
                    Some(e) => Err(e),
                    None => lookup_state(&context),
                },
                LOOKUP_JS => self.lookup(shared, arg).await,
                _ => Err(assertion()),
            }
        })
    }
}

impl Fake {
    fn new_page(&self) -> Arc<FakePage> {
        Arc::new(FakePage {
            shared: Arc::downgrade(&self.0),
            closed: AtomicBool::new(false),
            context: StdMutex::new(lock(&self.0.cfg).initial_context.clone()),
        })
    }

    /// The page load of `fetch` / `fetch_via_proxy`: under the lock, a new page and its proxy.
    async fn load(&self, url: &str, proxy_fallback: Option<bool>) -> Result<(), ProxyError> {
        // A nested fetcher._lock before fetch() would deadlock.
        if self.0.locked() {
            return Err(assertion());
        }
        let mut session = self.0.session.lock().await;
        {
            let mut counts = lock(&self.0.counts);
            match proxy_fallback {
                Some(fallback) => {
                    counts.fetch_urls.push(url.to_string());
                    counts.proxy_fallbacks.push(fallback);
                }
                None => counts.via_proxy_urls.push(url.to_string()),
            }
        }
        let proxy = {
            let mut cfg = lock(&self.0.cfg);
            let error = match proxy_fallback {
                Some(_) => match cfg.fetch_errors.pop_front() {
                    Some(queued) => queued,
                    None => cfg.errors.get("fetch_error").cloned(),
                },
                None => cfg.errors.get("via_proxy_error").cloned(),
            };
            if let Some(e) = error {
                return Err(e);
            }
            match proxy_fallback {
                Some(true) => cfg.fetch_proxy.clone(),
                Some(false) => None,
                None => cfg.via_proxy.clone(),
            }
        };
        *session = Some(self.new_page());
        *lock(&self.0.proxy) = proxy;
        Ok(())
    }

    fn close(&self, session: &mut Option<Arc<FakePage>>, locked: bool) -> Result<(), ProxyError> {
        {
            let mut counts = lock(&self.0.counts);
            counts.close_lock_states.push(locked);
            counts.close_count += 1;
        }
        if let Some(e) = self.0.error("close_error") {
            return Err(e);
        }
        if let Some(page) = session.take() {
            page.closed.store(true, Ordering::SeqCst);
        }
        *lock(&self.0.proxy) = None;
        Ok(())
    }
}

impl AddressFetcher for Fake {
    type Page = FakePage;
    type Guard<'a> = MutexGuard<'a, Option<Arc<FakePage>>>;

    fn lock(&self) -> BoxFuture<'_, Self::Guard<'_>> {
        Box::pin(self.0.session.lock())
    }

    fn page(guard: &Self::Guard<'_>) -> Option<Arc<FakePage>> {
        (**guard).clone()
    }

    fn using_proxy(&self) -> bool {
        lock(&self.0.proxy).is_some()
    }

    fn active_proxy(&self) -> Option<String> {
        lock(&self.0.proxy)
            .as_ref()
            .map(|(server, _)| server.clone())
    }

    fn active_proxy_auth(&self) -> Option<(String, String)> {
        lock(&self.0.proxy)
            .as_ref()
            .and_then(|(_, auth)| auth.clone())
    }

    fn fetch<'a>(
        &'a self,
        url: &'a str,
        proxy_fallback: bool,
    ) -> BoxFuture<'a, Result<(), ProxyError>> {
        Box::pin(self.load(url, Some(proxy_fallback)))
    }

    fn has_fetch_via_proxy(&self) -> bool {
        self.0.via_proxy
    }

    fn fetch_via_proxy<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<(), ProxyError>> {
        Box::pin(self.load(url, None))
    }

    fn save_storage_state<'a>(
        &'a self,
        _guard: &'a Self::Guard<'_>,
    ) -> BoxFuture<'a, Result<(), ProxyError>> {
        Box::pin(async move {
            lock(&self.0.counts).save_count += 1;
            self.0.error("save_error").map_or(Ok(()), Err)
        })
    }

    fn can_park(&self) -> bool {
        self.0.park
    }

    fn park<'a>(&'a self, _guard: &'a mut Self::Guard<'_>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            lock(&self.0.counts).park_count += 1;
        })
    }

    fn aclose(&self) -> BoxFuture<'_, Result<(), ProxyError>> {
        Box::pin(async move {
            let locked = self.0.locked();
            let mut session = self.0.session.lock().await;
            self.close(&mut session, locked)
        })
    }

    fn aclose_locked<'a>(
        &'a self,
        guard: &'a mut Self::Guard<'_>,
    ) -> BoxFuture<'a, Result<(), ProxyError>> {
        Box::pin(async move { self.close(guard, true) })
    }
}
