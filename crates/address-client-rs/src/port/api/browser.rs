//! The client over fetchers-rs's `BrowserFetcher` and its cdp pages (ADR-010).

use std::sync::Arc;

use config_rs::port::api::Settings;
use fetchers_rs::port::api::{
    BoxFuture, BrowserEnv, BrowserFetcher, BrowserPool, FetchEnv, ProxyError, PyValue, Session,
    py_value_of_serialized,
};
use serde_json::Value;
use tokio::sync::MutexGuard;

use super::{AddressEnv, AddressFetcher, AddressPage, DtekAddressClient};

/// A cdp error as the Python client raises it (class and text).
pub fn cdp_error(e: cdp::Error) -> ProxyError {
    ProxyError::new(&e.class, e.message)
}

impl AddressPage for cdp::Page {
    fn is_closed(&self) -> bool {
        cdp::Page::is_closed(self)
    }

    fn wait_for_function<'a>(
        &'a self,
        js: &'a str,
        timeout_ms: f64,
    ) -> BoxFuture<'a, Result<(), ProxyError>> {
        Box::pin(async move {
            (self.wait_for_function_timeout(js, timeout_ms).await).map_err(cdp_error)
        })
    }

    fn evaluate<'a>(
        &'a self,
        js: &'a str,
        arg: Option<&'a Value>,
    ) -> BoxFuture<'a, Result<PyValue, ProxyError>> {
        Box::pin(async move {
            let arg = arg.unwrap_or(&Value::Null);
            let value = self.evaluate_serialized_with(js, arg).await;
            Ok(py_value_of_serialized(&value.map_err(cdp_error)?))
        })
    }
}

impl AddressFetcher for BrowserFetcher {
    type Page = cdp::Page;
    type Guard<'a> = MutexGuard<'a, Session>;

    fn settings(&self) -> Option<Arc<Settings>> {
        Some(self.settings.get())
    }

    fn set_settings(&self, settings: Arc<Settings>) {
        fetchers_rs::port::api::Fetcher::set_settings(self, settings);
    }

    fn lock(&self) -> BoxFuture<'_, Self::Guard<'_>> {
        Box::pin(BrowserFetcher::lock(self))
    }

    fn page(guard: &Self::Guard<'_>) -> Option<Arc<cdp::Page>> {
        guard.page()
    }

    fn using_proxy(&self) -> bool {
        BrowserFetcher::using_proxy(self)
    }

    fn active_proxy(&self) -> Option<String> {
        BrowserFetcher::active_proxy(self)
    }

    fn active_proxy_auth(&self) -> Option<(String, String)> {
        BrowserFetcher::active_proxy_auth(self)
    }

    fn active_proxy_is_bridge(&self) -> bool {
        BrowserFetcher::active_proxy_is_bridge(self)
    }

    fn fetch<'a>(
        &'a self,
        url: &'a str,
        proxy_fallback: bool,
    ) -> BoxFuture<'a, Result<(), ProxyError>> {
        Box::pin(async move { self.ensure_loaded_with(url, proxy_fallback).await })
    }

    fn has_fetch_via_proxy(&self) -> bool {
        true
    }

    fn fetch_via_proxy<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<(), ProxyError>> {
        Box::pin(async move { BrowserFetcher::ensure_loaded_via_proxy(self, url).await })
    }

    fn has_proxyhub_fallback(&self) -> bool {
        BrowserFetcher::active_proxy_hub(self).is_some()
    }

    fn fetch_via_proxyhub<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<(), ProxyError>> {
        Box::pin(async move { BrowserFetcher::ensure_loaded_via_proxyhub_only(self, url).await })
    }

    fn save_storage_state<'a>(
        &'a self,
        guard: &'a Self::Guard<'_>,
    ) -> BoxFuture<'a, Result<(), ProxyError>> {
        Box::pin(self.save_storage_state_debounced_locked(guard, std::time::Duration::from_secs(60)))
    }

    fn can_park(&self) -> bool {
        true
    }

    fn park<'a>(&'a self, guard: &'a mut Self::Guard<'_>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let _ = self.save_storage_state_locked(guard).await;
            self.park_locked(guard).await;
        })
    }

    fn aclose(&self) -> BoxFuture<'_, Result<(), ProxyError>> {
        Box::pin(async move {
            BrowserFetcher::aclose(self).await;
            Ok(())
        })
    }

    fn aclose_locked<'a>(
        &'a self,
        guard: &'a mut Self::Guard<'_>,
    ) -> BoxFuture<'a, Result<(), ProxyError>> {
        Box::pin(async move {
            BrowserFetcher::aclose_locked(self, guard).await;
            Ok(())
        })
    }
}

impl DtekAddressClient<BrowserFetcher> {
    /// `DtekAddressClient(settings, browsers)`: a context of its own in the shared Chromium
    /// (`browsers=None`: a browser of its own), not parked by the fetcher (`park_idle=False`).
    pub fn for_browser(
        settings: Arc<Settings>,
        browsers: Option<Arc<BrowserPool>>,
        fetch_env: FetchEnv,
        browser_env: BrowserEnv,
        env: AddressEnv,
    ) -> Self {
        let fetcher = BrowserFetcher::with_browser_env(
            settings.clone(),
            browsers,
            false,
            fetch_env,
            browser_env,
        );
        DtekAddressClient::new(settings, fetcher, env)
    }
}
