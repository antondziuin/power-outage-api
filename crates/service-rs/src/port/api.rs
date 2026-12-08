//! The Rust API of `service.py`: [`SourceService`], the object that wires the sources, their
//! pollers, the address service with its sweeps, the notification store, the proxy settings and
//! the proxy pool, the schedule fallback cache and the shared Chromium pool together, with the
//! original's start/stop lifecycle over tokio.
//!
//! The original's seams are [`Options`]: the Kyiv group lookup's HTTP layer, the clocks, logs
//! and environments of the parts, the address clients the tests inject, a hook around the
//! fetchers the adapters build, the regional fallback fetch and the proxy health check.
//! `update_proxy` hands the new settings to every poller, its fetcher
//! ([`apply_settings_to_fetcher`]), every address client with its fetcher and the Kyiv group
//! lookup, as the original assigns their `settings` attributes.

use address_service_rs::port::api::{
    self as addr, AddressClient, AddressService, Parent, Parts, ProviderClients, ServiceSweeps,
};
use config_rs::port::api::{ConfigError, Settings};
use db_rs::port::api::Database;
use fetchers_rs::port::api::{BrowserEnv, BrowserPool, Browsers, FetchEnv, Fetcher};
use group_lookup_rs::port::api::{KyivGroupLookup, LookupHttp, LookupSettings};
use indexmap::IndexMap;
use notifications_rs::port::api::NotificationStore;
use poller_rs::port::api::{Fallback, PollEnv, Poller, PollerOptions};
use proxy_pool_rs::port::api::{PoolOptions, UkrainianProxyPool};
use proxy_rs::port::api::{LogFn, ProxyConfig, ProxyError, ProxyFields, TimeoutArg};
use py_value::{PyError, PyValue};
use schedule_fallback_rs::port::api::{CacheEnv, ScheduleFallbackCache, fallback_source};
use scraper_rs::port::api::Snapshot;
use sources_rs::port::api::{builtin_sources, load_sources};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// `update_proxy` when the proxy is mandatory.
pub const REQUIRED_EDIT: &str = "Обов'язковий проксі налаштовується через середовище служби";
/// `check_proxy` with overrides when the proxy is mandatory.
pub const REQUIRED_CHECK: &str = "Перевірка доступна лише для обов'язкового проксі служби";

/// An exception of the original: its class name and `str(exc)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub class: String,
    pub message: String,
}

impl Error {
    pub fn new(class: &str, message: impl Into<String>) -> Error {
        let (class, message) = (class.to_string(), message.into());
        Error { class, message }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl From<PyError> for Error {
    fn from(e: PyError) -> Error {
        Error::new(e.class, e.message)
    }
}

impl From<ProxyError> for Error {
    fn from(e: ProxyError) -> Error {
        Error::new(&e.class, e.message)
    }
}

impl From<addr::Error> for Error {
    fn from(e: addr::Error) -> Error {
        Error::new(e.class, e.message)
    }
}

impl From<ConfigError> for Error {
    fn from(e: ConfigError) -> Error {
        Error::new("ValueError", e.0)
    }
}

fn proxy_error(e: Error) -> ProxyError {
    ProxyError::new(&e.class, e.message)
}

/// `check_proxy_health(config)`: the result dict.
pub type HealthCheck =
    Arc<dyn Fn(ProxyConfig) -> BoxFuture<'static, Result<PyValue, Error>> + Send + Sync>;
/// `self.schedule_fallback.fetch(source_id, settings, previous)`.
pub type FallbackFetch = Arc<
    dyn Fn(String, Arc<Settings>, Option<PyValue>) -> BoxFuture<'static, Result<Snapshot, Error>>
        + Send
        + Sync,
>;
/// A fetcher an adapter built for a source; the poller gets what the hook returns.
pub type WrapFetcher = Arc<dyn Fn(&str, Arc<dyn Fetcher>) -> Arc<dyn Fetcher> + Send + Sync>;

/// `_apply_settings_to_fetcher(fetcher, settings)`: `fetcher.settings = settings` where the
/// fetcher has the attribute, then the same for its `primary` and `secondary`.
pub fn apply_settings_to_fetcher(fetcher: &dyn Fetcher, settings: &Arc<Settings>) {
    fetcher.set_settings(Arc::clone(settings));
    for child in fetcher.children() {
        apply_settings_to_fetcher(&*child, settings);
    }
}

/// The settings `KyivGroupLookup` reads from `settings`.
pub fn lookup_settings(settings: &Settings) -> LookupSettings {
    LookupSettings {
        enabled: settings.group_lookup_enabled,
        cache_ttl_seconds: settings.group_lookup_cache_ttl_seconds as f64,
        retry_seconds: settings.group_lookup_retry_seconds as f64,
    }
}

/// `wrap(source_id, source_url, client)`: replaces or wraps a constructed address client.
pub type WrapAddressClient = Arc<
    dyn Fn(&str, &str, Arc<dyn addr::AddressClient>) -> Arc<dyn addr::AddressClient> + Send + Sync,
>;

struct WrappedFactory {
    inner: Arc<dyn addr::ClientFactory>,
    wrap: WrapAddressClient,
}

impl addr::ClientFactory for WrappedFactory {
    fn create(
        &self,
        source: &sources_rs::port::api::Source,
        settings: &Settings,
        refs: addr::RefsFn,
    ) -> Result<Arc<dyn addr::AddressClient>, addr::Error> {
        let client = self.inner.create(source, settings, refs)?;
        Ok((self.wrap)(&source.id, &source.url, client))
    }
}

/// The seams of [`SourceService::new`]; [`Options::new`] gives the process's.
pub struct Options<H> {
    /// `PROJECT_ROOT` for the settings checks (`settings_for`, `apply_to_settings`).
    pub project_root: PathBuf,
    /// The HTTP layer of the Kyiv group lookup, and the lookup's clocks and limits.
    pub lookup_http: H,
    pub lookup_env: group_lookup_rs::port::api::Env,
    /// `AddressService(clients=...)`; sources without a client get the production one.
    pub clients: IndexMap<String, Arc<dyn AddressClient>>,
    pub address_env: addr::Env,
    pub integration_env: integration_db_rs::port::api::Env,
    pub street: street_sweep_rs::port::api::Options,
    pub group: kyiv_group_sweep_rs::port::api::Options,
    /// The pollers' environment (`None`: each its own `SystemEnv`).
    pub poll_env: Option<Arc<dyn PollEnv>>,
    pub fetch_env: FetchEnv,
    pub browser_env: BrowserEnv,
    pub wrap_fetcher: Option<WrapFetcher>,
    pub pool: PoolOptions,
    pub cache: CacheEnv,
    /// `None`: the cache's own `fetch`.
    pub fallback: Option<FallbackFetch>,
    pub notifications: notifications_rs::port::api::Env,
    /// `None`: proxy-rs's `check_proxy_health` with its defaults.
    pub health: Option<HealthCheck>,
    /// `utcnow()` of `save_proxy_settings`.
    pub now: db_rs::port::api::Clock,
    /// The `dtek.proxy` logger of `load_proxy_settings`.
    pub log: LogFn,
    /// `asyncio.to_thread` of `update_proxy` (rust/app: its tracked pool, routes plan 3.8).
    pub blocking: blocking_pool::BlockingPool,
    /// The address clients' seams (`address_env`, `regional_env`); the browsers, project root
    /// and fetch environments are the service's own.
    pub provider_clients: ProviderClients,
    /// When false (e.g. ProxyHub is active), the legacy 5-list UA proxy pool background scanner
    /// is not started on `SourceService::start()`.
    pub legacy_proxy_pool_enabled: bool,
    /// Optional wrapper applied to each lazily-created `AddressClient` (e.g. remote-first DTEK worker).
    pub wrap_address_client: Option<WrapAddressClient>,
    /// When true, spread pollers evenly per adapter class (`0/class_n .. (class_n-1)/class_n`)
    /// so heavy Chromium sources never bunch up at the start of the poll interval.
    pub phase_by_adapter: bool,
}

impl<H> Options<H> {
    pub fn new(lookup_http: H, project_root: PathBuf) -> Options<H> {
        Options {
            project_root,
            lookup_http,
            lookup_env: Default::default(),
            clients: IndexMap::new(),
            address_env: Default::default(),
            integration_env: Default::default(),
            street: Default::default(),
            group: Default::default(),
            poll_env: None,
            fetch_env: FetchEnv::default(),
            browser_env: BrowserEnv::default(),
            wrap_fetcher: None,
            pool: PoolOptions::default(),
            cache: CacheEnv::default(),
            fallback: None,
            notifications: notifications_rs::port::api::Env::system(),
            health: None,
            now: db_rs::port::api::system_clock(),
            log: proxy_rs::port::api::default_log(),
            blocking: Default::default(),
            provider_clients: ProviderClients::default(),
            legacy_proxy_pool_enabled: true,
            wrap_address_client: None,
            phase_by_adapter: false,
        }
    }
}

/// One field of a [`ProxyUpdate`]: not in the dict, given as `None`, or given a value
/// (`model_dump(exclude_unset=True)` keeps an explicit `null` of the request body).
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Given<T> {
    #[default]
    Unset,
    Null,
    Value(T),
}

impl<T> Given<T> {
    /// `updates.get(name, default)`, with `None` for an explicit `null`.
    fn or(self, default: T) -> Option<T> {
        match self {
            Given::Unset => Some(default),
            Given::Null => None,
            Given::Value(value) => Some(value),
        }
    }
}

/// The fields of `ProxyUpdateRequest` the admin routes pass as `updates` or `overrides`: the
/// dict `update_proxy` and `check_proxy` receive (an empty one is the default).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProxyUpdate {
    pub enabled: Given<bool>,
    pub host: Given<String>,
    pub port: Given<i64>,
    pub proxy_type: Given<String>,
    pub username: Given<String>,
    pub password: Given<String>,
    pub connect_timeout: Given<f64>,
    pub read_timeout: Given<f64>,
    pub write_timeout: Given<f64>,
}

/// `replace(current, **updates)`, where an edit of the endpoint drops the old credentials unless
/// the updates give new ones (`None` is an edit too). A `None` field reaches `ProxyConfig`'s
/// checks as the original passes it: `(None or "")` for host and type, not a `bool`, `int`,
/// `str` or number for the others.
fn replaced(current: &ProxyConfig, mut u: ProxyUpdate) -> Result<ProxyConfig, Error> {
    let host = u.host.clone().or(current.host.clone());
    if host.as_ref() != Some(&current.host) || u.port.clone().or(current.port) != Some(current.port)
    {
        for credential in [&mut u.username, &mut u.password] {
            if *credential == Given::Unset {
                *credential = Given::Value(String::new());
            }
        }
    }
    let c = current.clone();
    let timeout = |v: Given<f64>, d: f64| v.or(d).map_or(TimeoutArg::Other, TimeoutArg::Number);
    let fields = ProxyFields {
        enabled: u.enabled.or(c.enabled),
        host: Ok(host.unwrap_or_default()),
        port: u.port.or(c.port),
        proxy_type: Ok(u.proxy_type.or(c.proxy_type).unwrap_or_default()),
        connect_timeout: timeout(u.connect_timeout, c.connect_timeout),
        read_timeout: timeout(u.read_timeout, c.read_timeout),
        write_timeout: timeout(u.write_timeout, c.write_timeout),
        healthcheck_url: Some(c.healthcheck_url),
        username: u.username.or(c.username),
        password: u.password.or(c.password),
    };
    Ok(ProxyConfig::new(fields)?)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `SourceService(db, settings)`: independent pollers and storage scopes for every source.
pub struct SourceService<H: LookupHttp + Send + 'static> {
    pub db: Arc<Database>,
    /// `sources`, `databases`, `default_source`, `source()`, `database()`.
    pub parent: Arc<Parent>,
    settings: Arc<RwLock<Arc<Settings>>>,
    last_proxy_check: Mutex<Option<PyValue>>,
    pub proxy_pool: UkrainianProxyPool,
    /// One Chromium for every source and address request, each with its own context.
    pub browsers: Arc<BrowserPool>,
    pub schedule_fallback: Arc<ScheduleFallbackCache>,
    pub pollers: IndexMap<String, Arc<Poller>>,
    pub addresses: Arc<AddressService>,
    /// `addresses.group_lookup`.
    pub group_lookup: Arc<KyivGroupLookup<H>>,
    /// `addresses.sweep` and `addresses.group_sweep`.
    pub sweeps: Arc<ServiceSweeps<KyivGroupLookup<H>>>,
    pub notifications: Arc<NotificationStore>,
    project_root: PathBuf,
    health: HealthCheck,
    now: db_rs::port::api::Clock,
    blocking: blocking_pool::BlockingPool,
    legacy_proxy_pool_enabled: bool,
}

impl<H: LookupHttp + Send + 'static> SourceService<H> {
    /// The constructor, in the original's order; the Kyiv group lookup is built right before the
    /// address service, which takes it (the original builds it inside that constructor).
    pub fn new(db: Arc<Database>, settings: Settings, o: Options<H>) -> Result<Arc<Self>, Error> {
        let mut settings = settings;
        if !settings.provider_proxy_required {
            let loaded =
                proxy_rs::port::api::load_proxy_settings(&db, &settings, &o.project_root, &o.log)?;
            settings = loaded.unwrap_or(settings);
        }
        let proxy_pool = UkrainianProxyPool::new(Some(Arc::clone(&db)), o.pool)?;
        // `set_active_proxy_pool(self.proxy_pool)`: the pool is the service's field, and every
        // fetcher and address client built here that names none gets it through its environment
        // (`get_active_proxy_pool()` there); the process global is never set.
        let (mut fetch_env, mut clients) = (o.fetch_env, o.provider_clients);
        fetch_env.pool.get_or_insert_with(|| proxy_pool.clone());
        let (pool, slot) = (proxy_pool.clone(), &mut clients.address_env.pool_configs);
        let best = move || pool.best_configs(10, &Default::default(), Default::default());
        let configs = move || best().map(|b| b.into_iter().map(|(_, config)| config).collect());
        slot.get_or_insert(Arc::new(configs));
        let sources = load_sources(&settings)?;
        for id in &settings.integration_grouped_journal_sources {
            if !sources
                .get(id)
                .is_some_and(|s| s.enabled && s.adapter == "dtek")
            {
                let message = format!("Grouped journal requires an enabled DTEK source: {id}");
                return Err(Error::new("ValueError", message));
            }
        }
        let parent = Arc::new(Parent::new(
            Arc::clone(&db),
            sources.clone(),
            &settings.default_source,
        ));
        let shared = Arc::new(settings.clone());
        let browser_env = o.browser_env;
        let browsers = Arc::new(BrowserPool::with_env(
            Some(Arc::clone(&shared)),
            browser_env.clone(),
            fetch_env.log.clone(),
        ));
        let schedule_fallback = ScheduleFallbackCache::with_env(Arc::clone(&db), o.cache)?;
        let cell = Arc::new(RwLock::new(shared));
        let fetch = o.fallback.unwrap_or_else(|| {
            let cache = Arc::clone(&schedule_fallback);
            Arc::new(move |id: String, settings, previous| {
                let cache = Arc::clone(&cache);
                Box::pin(async move {
                    let found = cache.fetch(&id, settings, previous).await?;
                    Ok(found.snapshot()?)
                })
            })
        });
        let side = Browsers {
            pool: Some(Arc::clone(&browsers)),
            env: fetch_env.clone(),
            browser_env: browser_env.clone(),
        };
        let builtin = builtin_sources();
        let enabled: Vec<_> = sources.values().filter(|s| s.enabled).collect();
        let mut pollers = IndexMap::new();
        let mut class_totals: IndexMap<&str, usize> = IndexMap::new();
        for source in &enabled {
            *class_totals.entry(source.adapter.as_str()).or_insert(0) += 1;
        }
        let mut class_seen: IndexMap<&str, usize> = IndexMap::new();
        for (index, source) in enabled.iter().enumerate() {
            let class_index = {
                let entry = class_seen.entry(source.adapter.as_str()).or_insert(0);
                let idx = *entry;
                *entry += 1;
                idx
            };
            let class_total = class_totals
                .get(source.adapter.as_str())
                .copied()
                .unwrap_or(1)
                .max(1);
            let mut adapter = adapters_rs::port::api::get_adapter(&source.adapter)?;
            let source_settings = Arc::new(source.settings_for(&settings, &o.project_root)?);
            let fallback = (settings.schedule_fallback_enabled
                && source.adapter == "dtek"
                && fallback_source(&source.id).is_some()
                && builtin
                    .iter()
                    .any(|b| b.id == source.id && b.url == source.url))
            .then(|| {
                let (id, cell, parent) =
                    (source.id.clone(), Arc::clone(&cell), Arc::clone(&parent));
                let (root, fetch) = (o.project_root.clone(), Arc::clone(&fetch));
                let fallback: Fallback = Arc::new(move |previous| {
                    let current = Arc::clone(&cell.read().unwrap_or_else(PoisonError::into_inner));
                    let (id, parent, root, fetch) = (
                        id.clone(),
                        Arc::clone(&parent),
                        root.clone(),
                        Arc::clone(&fetch),
                    );
                    Box::pin(async move {
                        let source = parent.source(&id).map_err(|e| proxy_error(e.into()))?;
                        let effective = source.settings_for(&current, &root);
                        let effective = effective.map_err(|e| proxy_error(e.into()))?;
                        let found = fetch(id, Arc::new(effective), previous).await;
                        found.map(Some).map_err(proxy_error)
                    })
                });
                fallback
            });
            let mut fetcher = adapter.build_fetcher(Arc::clone(&source_settings), &side)?;
            if let Some(wrap) = &o.wrap_fetcher {
                fetcher = wrap(&source.id, fetcher);
            }
            let phase = if o.phase_by_adapter {
                class_index as f64 / class_total as f64
            } else {
                index as f64 / enabled.len() as f64
            };
            let options = PollerOptions {
                adapter: Some(adapter),
                phase,
                fallback,
                env: o.poll_env.clone(),
            };
            let db = Arc::clone(&parent.databases[&source.id]);
            let poller = Poller::new(db, source_settings, Some(fetcher), options)?;
            pollers.insert(source.id.clone(), Arc::new(poller));
        }
        let (http, env) = (o.lookup_http, o.lookup_env);
        let lookup = KyivGroupLookup::new(Arc::clone(&db), lookup_settings(&settings), http, env)?;
        let lookup = Arc::new(lookup);
        let factory: Arc<dyn addr::ClientFactory> = {
            let base: Arc<dyn addr::ClientFactory> = Arc::new(ProviderClients {
                browsers: Some(Arc::clone(&browsers)),
                project_root: o.project_root.clone(),
                fetch_env,
                browser_env,
                ..clients
            });
            match o.wrap_address_client {
                Some(wrap) => Arc::new(WrappedFactory { inner: base, wrap }),
                None => base,
            }
        };
        let parts = Parts {
            clients: o.clients,
            factory,
            group_lookup: Arc::clone(&lookup) as Arc<dyn addr::GroupResolver>,
            env: o.address_env,
            integration_env: o.integration_env,
        };
        let addresses = AddressService::new(Arc::clone(&parent), settings, parts)?;
        let sweeps = addresses.attach_sweeps(Arc::clone(&lookup), o.street, o.group)?;
        let notifications = NotificationStore::with_env(Arc::clone(&db), o.notifications)?;
        let health = o.health.unwrap_or_else(|| {
            Arc::new(|config| {
                Box::pin(async move {
                    let options = proxy_rs::port::api::HealthOptions::default();
                    let hooks = proxy_rs::port::api::Hooks::default();
                    let result = proxy_rs::port::api::check_proxy_health(&config, options, &hooks);
                    Ok(result.await?.to_py())
                })
            })
        });
        let service = Arc::new(SourceService {
            db,
            parent,
            settings: cell,
            last_proxy_check: Mutex::new(None),
            proxy_pool,
            browsers,
            schedule_fallback,
            pollers,
            addresses,
            group_lookup: lookup,
            sweeps,
            notifications: Arc::new(notifications),
            project_root: o.project_root,
            health,
            now: o.now,
            blocking: o.blocking,
            legacy_proxy_pool_enabled: o.legacy_proxy_pool_enabled,
        });
        for (id, poller) in &service.pollers {
            let (me, id) = (Arc::downgrade(&service), id.clone());
            poller.set_after_save(Some(Arc::new(move || {
                let Some(service) = me.upgrade() else {
                    return Ok(());
                };
                let synced = service.sync_catalog_notifications(&id);
                synced.map(drop).map_err(proxy_error)
            })));
        }
        Ok(service)
    }

    pub fn settings(&self) -> Arc<Settings> {
        Arc::clone(&self.settings.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// `last_proxy_check`.
    pub fn last_proxy_check(&self) -> Option<PyValue> {
        lock(&self.last_proxy_check).clone()
    }

    /// `default_source`.
    pub fn default_source(&self) -> &str {
        &self.parent.default_source
    }

    pub fn proxy_status(&self) -> Result<PyValue, Error> {
        let settings = self.settings();
        let public = ProxyConfig::from_settings(&settings)?.public_dict();
        let mut out = public.into_dict().unwrap_or_default();
        let required = PyValue::Bool(settings.provider_proxy_required);
        out.insert("provider_proxy_required".into(), required);
        let last = self.last_proxy_check().unwrap_or(PyValue::Null);
        out.insert("last_health_check".into(), last);
        let pool = self.proxy_pool.status_dict(30)?.to_py();
        out.insert("pool".into(), PyValue::Dict(pool));
        Ok(PyValue::Dict(out))
    }

    pub async fn update_proxy(&self, updates: ProxyUpdate) -> Result<PyValue, Error> {
        let settings = self.settings();
        if settings.provider_proxy_required {
            return Err(Error::new("ValueError", REQUIRED_EDIT));
        }
        let config = replaced(&ProxyConfig::from_settings(&settings)?, updates)?;
        let new = Arc::new(config.apply_to_settings(&settings, &self.project_root)?);
        let (db, now) = (Arc::clone(&self.db), Arc::clone(&self.now));
        let save = move || proxy_rs::port::api::save_proxy_settings(&db, &config, now());
        let saved = self.blocking.run(save).await;
        saved.map_err(|e| Error::new("RuntimeError", e.to_string()))??;
        *self
            .settings
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::clone(&new);
        *lock(&self.last_proxy_check) = None;
        self.addresses.set_settings((*new).clone());
        self.group_lookup.set_settings(lookup_settings(&new));
        for (id, poller) in &self.pollers {
            let source = self.parent.source(id)?;
            let effective = Arc::new(source.settings_for(&new, &self.project_root)?);
            poller.set_settings(Arc::clone(&effective));
            apply_settings_to_fetcher(&**poller.fetcher(), &effective);
        }
        for (id, client) in self.addresses.clients() {
            let source = self.parent.source(&id)?;
            let effective = Arc::new(source.settings_for(&new, &self.project_root)?);
            client.set_settings(effective);
        }
        self.proxy_status()
    }

    pub async fn check_proxy(&self, overrides: Option<ProxyUpdate>) -> Result<PyValue, Error> {
        let settings = self.settings();
        let mut config = ProxyConfig::from_settings(&settings)?;
        if let Some(overrides) = overrides.filter(|o| *o != ProxyUpdate::default()) {
            if settings.provider_proxy_required {
                return Err(Error::new("ValueError", REQUIRED_CHECK));
            }
            config = replaced(&config, overrides)?;
        }
        let result = (self.health)(config).await?;
        *lock(&self.last_proxy_check) = Some(result.clone());
        Ok(result)
    }

    /// Reconciles the owners' subscriptions with the source's current catalogue after a
    /// successful read (the store keeps one notice per missing episode).
    pub fn sync_catalog_notifications(&self, source_id: &str) -> Result<i64, Error> {
        if self.parent.source(source_id)?.adapter != "dtek" {
            return Ok(0);
        }
        let (revision, catalog) = self.addresses.catalog_snapshot(source_id)?;
        let Some(catalog) = catalog else {
            return Ok(0);
        };
        let owned = self.notifications.subscription_streets(source_id)?;
        let (present, missing): (Vec<_>, Vec<_>) = owned
            .into_iter()
            .partition(|(city, street)| catalog.get(city).is_some_and(|n| n.contains(street)));
        let notifications = &self.notifications;
        Ok(notifications.sync_catalog(source_id, &missing, &present, revision)?)
    }

    /// `source(source_id)`: `""` is the default source.
    pub fn source(&self, source_id: &str) -> Result<sources_rs::port::api::Source, Error> {
        Ok(self.parent.source(source_id)?)
    }

    pub fn database(&self, source_id: &str) -> Result<Arc<Database>, Error> {
        Ok(self.parent.database(source_id)?)
    }

    pub async fn start(&self) -> Result<(), Error> {
        for poller in self.pollers.values() {
            poller.start();
        }
        self.addresses.start().await?;
        let settings = self.settings();
        if settings.provider_proxy_required || !self.legacy_proxy_pool_enabled {
            return Ok(());
        }
        self.proxy_pool.resume_import_checks()?;
        if settings.proxy_enabled {
            self.proxy_pool.start()?;
        }
        Ok(())
    }

    /// `stop()`: the pool, the address service, then every poller (one failing does not keep
    /// the others open); the fallback cache and the shared browser are closed in any case.
    pub async fn stop(&self) -> Result<(), Error> {
        let stopped = async {
            self.proxy_pool.stop().await;
            self.addresses.stop().await?;
            futures::future::join_all(self.pollers.values().map(|p| p.stop())).await;
            Ok(())
        }
        .await;
        self.schedule_fallback.aclose().await;
        // The fetchers closed their contexts; what is left is the shared browser.
        self.browsers.aclose().await;
        stopped
    }

    pub fn close(&self) {
        self.db.close();
    }
}
