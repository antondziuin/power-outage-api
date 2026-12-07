//! `fetcher.settings = settings` (`SourceService.update_proxy`): the fetcher reads its settings
//! on every use, so the next request sees the new object. Two settings that fail before any
//! connection tell the reads apart: a mandatory proxy that is switched off, and one whose port is
//! out of range.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use config_rs::port::api::Settings;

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

#[tokio::test]
async fn new_settings_reach_the_next_fetch() {
    use fetchers_rs::port::api::Fetcher;
    let fetcher = oe_outage_rs::port::api::OeOutageFetcher::new(mandatory(false, 3128));
    let dynamic: &dyn Fetcher = &fetcher;
    let fail = || async {
        match dynamic.fetch("https://raw.githubusercontent.com/yaroslav2901/OE_OUTAGE_DATA/main/data/Lvivoblenergo.json").await {
            Ok(_) => panic!("fetched without a usable proxy"),
            Err(e) => (e.class, e.message),
        }
    };
    let switched_off = fail().await;
    assert_eq!(switched_off.0, "ValueError");
    let edited = mandatory(true, 0);
    dynamic.set_settings(Arc::clone(&edited));
    assert!(Arc::ptr_eq(&dynamic.settings().expect("settings"), &edited));
    assert!(dynamic.children().is_empty());
    let bad_port = fail().await;
    assert_eq!(bad_port.0, "ValueError");
    assert_ne!(bad_port.1, switched_off.1);
}
