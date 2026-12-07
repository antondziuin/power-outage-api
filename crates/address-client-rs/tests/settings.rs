//! `client.settings = settings` and `_apply_settings_to_fetcher(client._fetcher, settings)`
//! (`SourceService.update_proxy`): the client and its browser fetcher each hold the object they
//! were last given, and every read sees it. Nothing here starts a browser.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use address_client_rs::port::api::{AddressEnv, AddressFetcher, DtekAddressClient};
use fetchers_rs::port::api::{BrowserEnv, FetchEnv, Settings};

fn with_host(host: &str) -> Arc<Settings> {
    let vars: HashMap<String, String> = HashMap::new();
    let base = Settings::from_vars(&vars, Path::new(".")).expect("default settings");
    Arc::new(Settings {
        proxy_host: host.into(),
        ..base
    })
}

#[test]
fn client_and_fetcher_take_new_settings_apart() {
    let built = with_host("10.0.0.1");
    let client = DtekAddressClient::for_browser(
        Arc::clone(&built),
        None,
        FetchEnv::default(),
        BrowserEnv::default(),
        AddressEnv::default(),
    );
    assert!(Arc::ptr_eq(&client.settings(), &built));
    let fetcher = client.fetcher();
    assert!(Arc::ptr_eq(&fetcher.settings.get(), &built));
    let edited = with_host("10.0.0.2");
    client.set_settings(Arc::clone(&edited));
    assert!(Arc::ptr_eq(&client.settings(), &edited));
    // `client.settings = ...` leaves the fetcher's own attribute alone.
    assert!(Arc::ptr_eq(&fetcher.settings.get(), &built));
    AddressFetcher::set_settings(&**fetcher, Arc::clone(&edited));
    let seen = AddressFetcher::settings(&**fetcher).expect("a browser fetcher has settings");
    assert!(Arc::ptr_eq(&seen, &edited));
    assert!(!client.using_proxy());
}
