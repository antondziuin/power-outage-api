//! `client.settings = settings` (`SourceService.update_proxy`): the client reads its settings
//! on every use, so the next request sees the new object: a mandatory proxy that is switched
//! off fails before any connection, one on a closed loopback port fails to connect.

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
async fn new_settings_reach_the_next_request() {
    use regional_address_rs::port::api::{Env, RegionalAddressClient, client_class};
    let provider = client_class("oe_outage", "lviv").expect("Lviv client");
    let client = RegionalAddressClient::new(
        provider,
        mandatory(false, 3128),
        "oe-lviv",
        None,
        None,
        Env::default(),
    );
    assert!(client.using_proxy());
    // `catalog()` reports a provider failure as `AddressCatalogError` with the cause's text.
    let switched_off = client.catalog().await.expect_err("no usable proxy");
    assert_eq!(switched_off.class, "AddressCatalogError");
    // A usable proxy on a closed loopback port: the request now goes through it and fails to
    // connect, a different cause.
    let edited = mandatory(true, 1);
    client.settings.set(Arc::clone(&edited));
    assert!(Arc::ptr_eq(&client.settings.get(), &edited));
    let refused = client
        .catalog()
        .await
        .expect_err("nothing listens on port 1");
    assert_ne!(refused.message, switched_off.message, "{refused:?}");
    client.settings.set(Arc::new(base()));
    assert!(!client.using_proxy());
}
