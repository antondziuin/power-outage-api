//! The typed API as the service will call it: the registry, the adapters behind the trait, the
//! fetcher each one builds and the DTEK page check. The recorded cases (tests/cases.rs) prove
//! the behaviour against the original; these tests pin the Rust signatures.

use std::sync::Arc;

use adapters_rs::port::api::{
    self, Browsers, DtekAdapter, FetchEnv, FetchResult, ProviderAdapter, Registry, Settings,
};
use fetchers_rs::port::api::BrowserEnv;

fn settings(fetcher: &str, source_url: &str) -> Arc<Settings> {
    let vars: std::collections::BTreeMap<String, String> = Default::default();
    let mut settings = Settings::from_vars(&vars, std::path::Path::new(".")).expect("defaults");
    settings.fetcher = fetcher.into();
    settings.source_url = source_url.into();
    Arc::new(settings)
}

fn own_browsers() -> Browsers {
    Browsers {
        pool: None,
        env: FetchEnv::default(),
        browser_env: BrowserEnv::default(),
    }
}

fn page(streets: &str) -> String {
    format!(
        "<script>DisconSchedule.streets = {streets}</script>\
         <script>DisconSchedule.preset = {{\"data\": {{}}}}</script>\
         <script>DisconSchedule.fact = {{\"data\": {{}}}}</script>"
    )
}

#[test]
fn the_registry_holds_the_built_in_adapters_and_refuses_taken_names() {
    let mut registry = Registry::default();
    let names: Vec<&String> = registry.0.keys().collect();
    assert_eq!(names, ["dtek", "mykolaiv", "oe_outage"]);
    let taken = registry.register_adapter("dtek", Arc::new(|| Box::new(DtekAdapter::default())));
    let taken = taken.expect_err("taken");
    assert_eq!(
        taken.message,
        "Назва адаптера порожня або вже зареєстрована: 'dtek'"
    );
    assert!(
        registry
            .register_adapter("", Arc::new(|| Box::new(DtekAdapter::default())))
            .is_err()
    );
    let added = registry.register_adapter("other", Arc::new(|| Box::new(DtekAdapter::default())));
    assert!(added.is_ok());
    assert_eq!(
        registry.get_adapter("other").map(|a| a.class()).ok(),
        Some("DtekAdapter")
    );
    let missing = registry.get_adapter("x").err().map(|e| e.message);
    assert_eq!(missing.as_deref(), Some("Адаптер 'x' не зареєстровано"));
}

#[test]
fn the_process_registry_gives_a_new_adapter_each_time() {
    let mut first = api::get_adapter("oe_outage").expect("built in");
    let second = api::get_adapter("oe_outage").expect("built in");
    assert!(!first.provides_catalog() && first.validates_snapshots());
    let url = "https://raw.githubusercontent.com/yaroslav2901/OE_OUTAGE_DATA/main/data/Chernihivoblenergo.json";
    let fetcher = first.build_fetcher(settings("http", url), &own_browsers());
    assert_eq!(fetcher.map(|f| f.name()).ok().as_deref(), Some("http"));
    assert_eq!(
        first.attributes()["expected_region"].py_str(),
        "Chernihivoblenergo"
    );
    assert_eq!(second.attributes()["expected_region"].py_str(), "None");
}

#[test]
fn dtek_builds_the_fetcher_its_mode_names() {
    let mut adapter = DtekAdapter::default();
    for (mode, name) in [
        ("http", "http"),
        ("browser", "browser"),
        ("auto", "browser->http"),
    ] {
        let fetcher = adapter.build_fetcher(settings(mode, ""), &own_browsers());
        assert_eq!(fetcher.map(|f| f.name()).ok().as_deref(), Some(name));
    }
    assert!(adapter.provides_catalog() && !adapter.validates_snapshots());
}

#[test]
fn dtek_adapter_has_no_state_of_its_own() {
    // `DtekAdapter()` has no attributes: its fetchers' environment is the side's alone.
    assert_eq!(std::mem::size_of::<DtekAdapter>(), 0);
    assert!(DtekAdapter::default().attributes().is_empty());
}

#[test]
fn dtek_refuses_a_page_without_streets() {
    let adapter = DtekAdapter::default();
    let now = jiff::Timestamp::UNIX_EPOCH;
    let parsed = adapter.parse_at(&FetchResult::new(page("[\"вул. А\"]")), now);
    assert_eq!(
        parsed.map(|s| s.streets).ok(),
        Some(vec!["вул. А".to_string()])
    );
    let empty = adapter.parse_at(&FetchResult::new(page("[]")), now);
    assert_eq!(
        empty.err().map(|e| e.message).as_deref(),
        Some(api::EMPTY_CATALOG)
    );
}
