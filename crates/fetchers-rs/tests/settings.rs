//! `fetcher.settings = settings` (`SourceService.update_proxy` through
//! `_apply_settings_to_fetcher`): a fetcher reads its settings on every use, so the next fetch
//! sees the new object. Two settings that fail before any connection tell the reads apart: a
//! mandatory proxy that is switched off, and one whose port is out of range.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use fetchers_rs::port::api::{
    BrowserFetcher, FallbackFetcher, FetchEnv, Fetcher, HttpFetcher, ProxyError, SCHEDULE_URL,
    Settings,
};

fn base() -> Settings {
    let vars: HashMap<String, String> = HashMap::new();
    Settings::from_vars(&vars, Path::new(".")).expect("default settings")
}

/// A mandatory HTTP proxy on `port`, switched on or off.
fn mandatory(enabled: bool, port: i64) -> Arc<Settings> {
    Arc::new(Settings {
        provider_proxy_required: true,
        proxy_enabled: enabled,
        proxy_type: "http".into(),
        proxy_host: "127.0.0.1".into(),
        proxy_port: port,
        ..base()
    })
}

async fn failure(fetcher: &dyn Fetcher) -> ProxyError {
    match fetcher.fetch(SCHEDULE_URL).await {
        Ok(_) => panic!("{} fetched without a usable proxy", fetcher.name()),
        Err(e) => e,
    }
}

#[tokio::test]
async fn new_settings_reach_the_next_fetch() {
    let http = Arc::new(HttpFetcher::new(mandatory(false, 3128)));
    let browser = Arc::new(BrowserFetcher::new(
        mandatory(false, 3128),
        None,
        false,
        FetchEnv::default(),
    ));
    let switched_off = failure(&*http).await;
    assert_eq!(switched_off.class, "ValueError");
    assert_eq!(failure(&*browser).await, switched_off);
    let fallback = FallbackFetcher::new(http.clone(), browser.clone());
    // `hasattr(fallback, "settings")` is false; its children are the primary and secondary.
    assert!(fallback.settings().is_none());
    fallback.set_settings(mandatory(true, 0));
    let children = fallback.children();
    assert_eq!(children.len(), 2);
    assert!(Arc::ptr_eq(
        &children[0].settings().expect("http settings"),
        &http.settings.get()
    ));
    for child in &children {
        assert!(!child.settings().expect("settings").proxy_enabled);
        child.set_settings(mandatory(true, 0));
    }
    let bad_port = failure(&*http).await;
    assert_eq!(bad_port.class, "ValueError");
    assert_ne!(bad_port.message, switched_off.message);
    assert_eq!(failure(&*browser).await, bad_port);
    assert!(http.settings.get().proxy_enabled);
    assert!(browser.settings.get().proxy_enabled);
}
