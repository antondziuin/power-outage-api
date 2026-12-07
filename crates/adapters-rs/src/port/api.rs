//! The Rust API of `adapters.py`: the provider adapters that turn each provider's data into the
//! common [`Snapshot`], and the registry the service picks a source's adapter from by name
//! (`Source.adapter`, GLOSSARY: source). Parsing takes the clock as a parameter (`now`, what
//! the parsers' `datetime.now(timezone.utc)` reads).

use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use indexmap::IndexMap;

pub use fetchers_rs::port::api::{BrowserSide, Browsers, FetchEnv, FetchResult, Fetcher, Settings};
pub use mykolaiv_rs::port::api::MykolaivAdapter;
pub use oe_outage_rs::port::api::OeOutageAdapter;
pub use py_value::{PyError, PyValue};
pub use scraper_rs::port::api::Snapshot;

/// `DtekAdapter.parse`'s error for a page without streets: a broken page must not replace the
/// region's whole catalog.
pub const EMPTY_CATALOG: &str = "порожній довідник вулиць — знімок не зберігається";

/// What `build_fetcher` returns.
pub type Built = Result<Arc<dyn Fetcher>, PyError>;

/// The `ProviderAdapter` protocol, with what the poller reads with `getattr`.
pub trait ProviderAdapter: Send + Sync {
    /// `type(adapter).__name__`.
    fn class(&self) -> &'static str;
    /// `vars(adapter)`: the instance attributes.
    fn attributes(&self) -> IndexMap<String, PyValue> {
        IndexMap::new()
    }
    /// `adapter.build_fetcher(settings, browsers)`; `browsers` is the service's shared Chromium,
    /// or a side that gives each fetcher its own (`browsers=None`).
    fn build_fetcher(&mut self, settings: Arc<Settings>, browsers: &dyn BrowserSide) -> Built;
    /// `adapter.parse(fetched)` with the clock at `now`.
    fn parse_at(&self, fetched: &FetchResult, now: jiff::Timestamp) -> Result<Snapshot, PyError>;
    /// `getattr(adapter, "provides_catalog", True)`: whether its snapshots carry the streets.
    fn provides_catalog(&self) -> bool {
        true
    }
    /// `hasattr(adapter, "validate_snapshot")`: whether the poller reads the stored snapshot
    /// for [`ProviderAdapter::validate_snapshot`].
    fn validates_snapshots(&self) -> bool {
        false
    }
    /// `adapter.validate_snapshot(snapshot, previous)`.
    fn validate_snapshot(&self, _: &Snapshot, _: Option<&PyValue>) -> Result<(), PyError> {
        Ok(())
    }
}

/// `DtekAdapter`: DTEK pages through `build_fetcher` of fetchers.py and `scraper.parse`. Like the
/// original's, it holds nothing: its fetchers take the side's environment (`BrowserSide::env`,
/// the source service's clocks, hooks and pools), or the default one beside a side without one.
/// The Mykolaiv and OE adapters do the same.
#[derive(Clone, Copy, Default)]
pub struct DtekAdapter {}

impl ProviderAdapter for DtekAdapter {
    fn class(&self) -> &'static str {
        "DtekAdapter"
    }

    fn build_fetcher(&mut self, settings: Arc<Settings>, browsers: &dyn BrowserSide) -> Built {
        let mut env = browsers.env().unwrap_or_default();
        env.pool = env.pool.or_else(|| browsers.pool());
        Ok(fetchers_rs::port::api::build_fetcher(
            settings, browsers, env,
        ))
    }

    fn parse_at(&self, fetched: &FetchResult, now: jiff::Timestamp) -> Result<Snapshot, PyError> {
        let messages = Some(&fetched.messages);
        let snapshot = scraper_rs::port::api::parse(&fetched.html, Some(now), messages)?;
        if snapshot.streets.is_empty() {
            return Err(PyError::new("ValueError", EMPTY_CATALOG));
        }
        Ok(snapshot)
    }
}

impl ProviderAdapter for MykolaivAdapter {
    fn class(&self) -> &'static str {
        "MykolaivAdapter"
    }

    fn build_fetcher(&mut self, settings: Arc<Settings>, browsers: &dyn BrowserSide) -> Built {
        let fetcher = MykolaivAdapter::side_fetcher(self, settings, browsers);
        Ok(Arc::new(fetcher))
    }

    fn parse_at(&self, fetched: &FetchResult, now: jiff::Timestamp) -> Result<Snapshot, PyError> {
        MykolaivAdapter::parse(self, fetched, now)
    }

    fn provides_catalog(&self) -> bool {
        MykolaivAdapter::PROVIDES_CATALOG
    }
}

impl ProviderAdapter for OeOutageAdapter {
    fn class(&self) -> &'static str {
        "OeOutageAdapter"
    }

    fn attributes(&self) -> IndexMap<String, PyValue> {
        let region = self.expected_region.clone();
        let region = region.map_or(PyValue::Null, PyValue::Str);
        IndexMap::from([("expected_region".into(), region)])
    }

    fn build_fetcher(&mut self, settings: Arc<Settings>, browsers: &dyn BrowserSide) -> Built {
        Ok(Arc::new(self.build_fetcher_in(settings, browsers.env())?))
    }

    fn parse_at(&self, fetched: &FetchResult, now: jiff::Timestamp) -> Result<Snapshot, PyError> {
        OeOutageAdapter::parse_at(self, fetched, now)
    }

    fn provides_catalog(&self) -> bool {
        OeOutageAdapter::PROVIDES_CATALOG
    }

    fn validates_snapshots(&self) -> bool {
        true
    }

    fn validate_snapshot(&self, snap: &Snapshot, prev: Option<&PyValue>) -> Result<(), PyError> {
        OeOutageAdapter::validate_snapshot(self, snap, prev)
    }
}

/// A factory of the registry: a new adapter on every call.
pub type Factory = Arc<dyn Fn() -> Box<dyn ProviderAdapter> + Send + Sync>;

/// `ValueError` of `register_adapter` for a name (its `repr()`) that is empty or taken.
pub fn name_taken(repr: &str) -> PyError {
    let message = format!("Назва адаптера порожня або вже зареєстрована: {repr}");
    PyError::new("ValueError", message)
}

/// `ValueError` of `get_adapter` for a name (its `repr()`) that is not registered.
pub fn not_registered(repr: &str) -> PyError {
    PyError::new("ValueError", format!("Адаптер {repr} не зареєстровано"))
}

/// The registry (`_ADAPTERS`): factories by name, in registration order.
pub struct Registry(pub IndexMap<String, Factory>);

impl Default for Registry {
    /// The built-in adapters `dtek`, `mykolaiv` and `oe_outage`.
    fn default() -> Self {
        let builtins: [(&str, Factory); 3] = [
            ("dtek", Arc::new(|| Box::new(DtekAdapter::default()))),
            ("mykolaiv", Arc::new(|| Box::new(MykolaivAdapter))),
            ("oe_outage", Arc::new(|| Box::new(OeOutageAdapter::new()))),
        ];
        Registry(IndexMap::from_iter(builtins.map(|(n, f)| (n.into(), f))))
    }
}

impl Registry {
    /// `register_adapter(name, factory)`: called when a provider module is loaded, before the
    /// service is built.
    pub fn register_adapter(&mut self, name: &str, factory: Factory) -> Result<(), PyError> {
        if name.is_empty() || self.0.contains_key(name) {
            return Err(name_taken(&py_text::repr(name)));
        }
        self.0.insert(name.to_string(), factory);
        Ok(())
    }

    /// The factory `get_adapter(name)` calls.
    pub fn factory(&self, name: &str) -> Result<&Factory, PyError> {
        let factory = self.0.get(name);
        factory.ok_or_else(|| not_registered(&py_text::repr(name)))
    }

    /// `get_adapter(name)`: a new adapter from the name's factory.
    pub fn get_adapter(&self, name: &str) -> Result<Box<dyn ProviderAdapter>, PyError> {
        Ok(self.factory(name)?())
    }
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Mutex::default);

/// The process-wide registry (a poisoned lock is taken over: the registry has no invariant a
/// panic could break).
pub fn registry() -> MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// `register_adapter(name, factory)` on the process-wide registry.
pub fn register_adapter(name: &str, factory: Factory) -> Result<(), PyError> {
    registry().register_adapter(name, factory)
}

/// `get_adapter(name)` on the process-wide registry; the factory runs after the lock is released.
pub fn get_adapter(name: &str) -> Result<Box<dyn ProviderAdapter>, PyError> {
    let factory = registry().factory(name)?.clone();
    Ok(factory())
}
