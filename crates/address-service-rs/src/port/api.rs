//! The Rust API of `address_service.py`: the address service that ties the address client,
//! address_db, address_model, address_schedule_fallback, address_state_codec, address_state_view,
//! db, fetchers, group_lookup, grouped_schedules, integration_db, regional_address and scraper
//! together (GLOSSARY: personal subscription, street sweep, states feed).
//!
//! [`AddressService`] holds the original's state (locks, throttles, the provider breaker,
//! caches, queues and background workers) over tokio. The original's seams are parameters: the
//! provider clients ([`AddressClient`], made by a [`ClientFactory`]), the Kyiv group lookup
//! ([`GroupResolver`]), and the clocks, sleeps and log sink of [`Env`]. Storage work runs on the
//! calling task (the original moves it to worker threads with `asyncio.to_thread`).

use address_db_rs::port::api::AddressStore;
use config_rs::port::api::Settings;
use db_rs::port::api::Database;
use indexmap::IndexMap;
use integration_db_rs::port::api::{IntegrationStore, StoreSettings};
use py_value::{PyError, PyInt, PyValue};
use sources_rs::port::api::Source;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, Weak};

mod catalog;
mod clients;
mod pacing;
mod poll;
mod street;
mod sweeps;
mod workers;

pub use catalog::CatalogMembership;
pub use clients::{
    AddressClient, Answer, ClientFactory, DtekClient, Fetched, GroupResolver, LookupOptions,
    ProviderClient, ProviderClients, RefsFn, class_name,
};
pub use poll::{Streets as PlanStreets, SweepRequest, SweepResult};
pub use street::{Health, Lookup, Rec, compose_context, normalization_response};
pub use sweeps::{Group, GroupLink, ServiceSweeps, Street, StreetLink};

pub type Dict = IndexMap<String, PyValue>;
/// A stored or composed record (`dict`) as address_db.py returns it.
pub type Record = Dict;
/// `(source_id, settlement, street)`.
pub type StreetKey = (String, String, String);
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// `self._sleep` and the module's `asyncio.sleep`.
pub type Sleep = Arc<dyn Fn(f64) -> BoxFuture<'static, ()> + Send + Sync>;
pub type Seconds = Arc<dyn Fn() -> f64 + Send + Sync>;
pub type Wall = Arc<dyn Fn() -> jiff::Timestamp + Send + Sync>;
pub type LogSink = Arc<dyn Fn(log::Level, &str) + Send + Sync>;

pub const DISCOVERY_TTL_SECONDS: f64 = 600.0;
pub const DISCOVERY_CACHE_STREETS: usize = 512;
pub const PROVIDER_BACKOFF_START: f64 = 60.0;
pub const MANUAL_POLL_QUEUE_LIMIT: usize = 128;
pub const REPROJECTION_SLICE: f64 = 0.02;
pub const FEED_REPAIR_PAUSE: f64 = 0.05;
pub const FEED_MAINTENANCE_INTERVAL: f64 = 60.0;
pub const FEED_REFERENCE_INTERVAL: f64 = 3600.0;
pub const CATALOG_STARTUP_DELAY: f64 = 30.0;
pub const CATALOG_RETRY: f64 = 600.0;
pub const FULL_STREET_REFRESH: f64 = 86400.0;

pub const CATALOG_NOT_LOADED: &str = "Довідник адрес ще не завантажено фоновим збирачем";
pub const UNSUPPORTED: &str = "Адресні підписки цього постачальника ще не підтримуються";
pub const POLLING_OFF: &str = "Опитування джерела вимкнено в конфігурації";

/// An exception of the original: its class, `str(exc)` and, for
/// `TemporaryAddressUnavailable`, its `kind`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub class: &'static str,
    pub message: String,
    pub kind: Option<&'static str>,
}

impl Error {
    pub fn new(class: &'static str, message: impl Into<String>) -> Error {
        Error {
            class,
            message: message.into(),
            kind: None,
        }
    }

    /// `TemporaryAddressUnavailable(message, kind=kind)`.
    pub fn temporary(message: impl Into<String>, kind: &'static str) -> Error {
        Error {
            kind: Some(kind),
            ..Error::new("TemporaryAddressUnavailable", message)
        }
    }

    pub fn cancelled() -> Error {
        Error::new("CancelledError", "")
    }

    /// `isinstance(exc, base)` over the classes the service meets.
    pub fn is(&self, base: &str) -> bool {
        is_a(self.class, base)
    }

    /// `except Exception` catches it (`CancelledError` is a `BaseException`).
    pub fn is_exception(&self) -> bool {
        self.class != "CancelledError"
    }
}

impl From<PyError> for Error {
    fn from(e: PyError) -> Error {
        Error::new(e.class, e.message)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// The base class of each class the service tells apart, as `class:base` pairs.
#[rustfmt::skip]
const BASES: &str = "TemporaryAddressUnavailable:AddressUnavailable AddressUnavailable:ValueError \
    CatalogMismatch:ValueError UnknownBuilding:ValueError AddressPollingDisabled:ValueError \
    AddressPollQueueFull:ValueError JSONDecodeError:ValueError \
    UnicodeDecodeError:ValueError CursorExpired:ValueError InvalidCursor:ValueError \
    WatchLimitReached:ValueError ParseError:ValueError BrowserTimeout:FetchError \
    FetchError:RuntimeError RegionalVersionChanged:RuntimeError FeedPending:RuntimeError \
    NotImplementedError:RuntimeError RecursionError:RuntimeError KeyError:LookupError \
    IndexError:LookupError OperationalError:DatabaseError IntegrityError:DatabaseError \
    ProgrammingError:DatabaseError DataError:DatabaseError NotSupportedError:DatabaseError \
    InternalError:DatabaseError DatabaseError:sqlite3.Error InterfaceError:sqlite3.Error \
    PermissionError:OSError FileNotFoundError:OSError FileExistsError:OSError";

fn base_of(class: &str) -> Option<&'static str> {
    let mut pairs = BASES
        .split_whitespace()
        .filter_map(|pair| pair.split_once(':'));
    pairs.find(|(name, _)| *name == class).map(|(_, base)| base)
}

pub fn is_a(class: &str, base: &str) -> bool {
    let mut current = class;
    loop {
        if current == base {
            return true;
        }
        match base_of(current) {
            Some(parent) => current = parent,
            None => return base == "Exception" && class != "CancelledError",
        }
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_string())
}

pub(crate) fn int(i: i64) -> PyValue {
    PyValue::Int(PyInt::Small(i))
}

pub(crate) fn opt_s(text: Option<&str>) -> PyValue {
    text.map_or(PyValue::Null, s)
}

pub(crate) fn dict<const N: usize>(items: [(&str, PyValue); N]) -> Dict {
    items.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// `record[key]` of a record.
pub(crate) fn field<'a>(record: &'a Dict, key: &str) -> Result<&'a PyValue, Error> {
    record
        .get(key)
        .ok_or_else(|| Error::new("KeyError", py_text::repr(key)))
}

pub(crate) fn text_field<'a>(record: &'a Dict, key: &str) -> Result<&'a str, Error> {
    match field(record, key)? {
        PyValue::Str(text) => Ok(text),
        other => Err(Error::new(
            "TypeError",
            format!("expected str, got {}", other.type_name()),
        )),
    }
}

pub(crate) fn int_field(record: &Dict, key: &str) -> Result<i64, Error> {
    match field(record, key)? {
        PyValue::Int(PyInt::Small(i)) => Ok(*i),
        PyValue::Bool(b) => Ok(i64::from(*b)),
        other => Err(Error::new(
            "TypeError",
            format!("expected int, got {}", other.type_name()),
        )),
    }
}

/// `bool(record[key])`.
pub(crate) fn flag(record: &Dict, key: &str) -> Result<bool, Error> {
    Ok(field(record, key)?.truthy())
}

/// The original's clocks, sleeps and log (module globals and constructor seams).
#[derive(Clone)]
pub struct Env {
    /// `clock` (`time.monotonic` by default): throttles, the breaker, discovery.
    pub clock: Seconds,
    /// `sleep` (`asyncio.sleep` by default): the wait between provider requests.
    pub sleep: Sleep,
    /// The module's `asyncio.sleep` (catalogue loop, poll loop, yields).
    pub loop_sleep: Sleep,
    /// `utcnow()` (and `datetime.now`) of this module and of the stores it opens.
    pub now: Wall,
    /// `time.monotonic` of the state feed's hourly refresh.
    pub monotonic: Seconds,
    /// `time.perf_counter` of the re-projection's time slices.
    pub perf_counter: Seconds,
    /// The records of logger `power.addresses`.
    pub log: LogSink,
    /// Offload `run_store_work` / `maintain_journal` onto `spawn_blocking`
    /// (matching Python's `asyncio.to_thread`; `true` in production, `false` only in
    /// single-thread deterministic unit harnesses).
    pub offload_store_work: bool,
    pub spawn_blocking: SpawnBlockingFn,
}

/// Callback spawning tracked blocking store work onto the runtime pool.
pub type SpawnBlockingFn =
    Arc<dyn Fn(Box<dyn FnOnce() + Send>) -> tokio::task::JoinHandle<()> + Send + Sync>;

fn process_start() -> std::time::Instant {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    *START.get_or_init(std::time::Instant::now)
}

/// `asyncio.sleep(seconds)`: `sleep(0)` only yields.
pub fn real_sleep(seconds: f64) -> BoxFuture<'static, ()> {
    Box::pin(async move {
        match std::time::Duration::try_from_secs_f64(seconds) {
            Ok(d) if !d.is_zero() => tokio::time::sleep(d).await,
            Ok(_) => tokio::task::yield_now().await,
            Err(_) if seconds > 0.0 => std::future::pending::<()>().await,
            Err(_) => tokio::task::yield_now().await,
        }
    })
}

impl Default for Env {
    fn default() -> Self {
        let monotonic: Seconds = Arc::new(|| process_start().elapsed().as_secs_f64());
        Env {
            clock: Arc::clone(&monotonic),
            sleep: Arc::new(real_sleep),
            loop_sleep: Arc::new(real_sleep),
            now: Arc::new(jiff::Timestamp::now),
            monotonic: Arc::clone(&monotonic),
            perf_counter: monotonic,
            log: Arc::new(|level, text| log::log!(target: "power.addresses", level, "{text}")),
            offload_store_work: true,
            spawn_blocking: Arc::new(|job| tokio::task::spawn_blocking(job)),
        }
    }
}

/// `SourceService` as the address service reads it: sources, databases, the shared database.
pub struct Parent {
    pub db: Arc<Database>,
    pub databases: IndexMap<String, Arc<Database>>,
    sources: RwLock<IndexMap<String, Source>>,
    pub default_source: String,
}

impl Parent {
    /// The databases are `db.for_source(key)` of every source.
    pub fn new(db: Arc<Database>, sources: IndexMap<String, Source>, default: &str) -> Parent {
        let databases = sources
            .keys()
            .map(|key| (key.clone(), Arc::new(db.for_source(key))))
            .collect();
        Parent {
            db,
            databases,
            sources: RwLock::new(sources),
            default_source: default.to_string(),
        }
    }

    pub fn sources(&self) -> IndexMap<String, Source> {
        self.sources
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// `parent.sources[source.id] = source`.
    pub fn set_source(&self, source: Source) {
        let mut sources = self.sources.write().unwrap_or_else(PoisonError::into_inner);
        sources.insert(source.id.clone(), source);
    }

    /// `source(source_id)`: `source_id or default_source`.
    pub fn source(&self, source_id: &str) -> Result<Source, Error> {
        let key = if source_id.is_empty() {
            self.default_source.as_str()
        } else {
            source_id
        };
        let sources = self.sources.read().unwrap_or_else(PoisonError::into_inner);
        sources
            .get(key)
            .cloned()
            .ok_or_else(|| Error::new("KeyError", py_text::repr(key)))
    }

    pub fn database(&self, source_id: &str) -> Result<Arc<Database>, Error> {
        let id = self.source(source_id)?.id;
        self.databases
            .get(&id)
            .cloned()
            .ok_or_else(|| Error::new("KeyError", py_text::repr(&id)))
    }
}

/// A background task of the service; `id` tells it apart for `asyncio.current_task()`.
pub(crate) struct Task {
    pub id: u64,
    pub handle: tokio::task::JoinHandle<()>,
}

impl Task {
    pub fn done(&self) -> bool {
        self.handle.is_finished()
    }
}

/// A task several callers await (`asyncio.shield(task)`): its result once it has one.
#[derive(Clone)]
pub(crate) struct Shared<T: Clone> {
    pub id: u64,
    pub result: tokio::sync::watch::Receiver<Option<Result<T, Error>>>,
    pub abort: Arc<tokio::task::AbortHandle>,
}

impl<T: Clone + Send + Sync + 'static> Shared<T> {
    pub fn done(&self) -> bool {
        self.result.borrow().is_some() || self.abort.is_finished()
    }

    pub async fn wait(&self) -> Result<T, Error> {
        let mut receiver = self.result.clone();
        match receiver.wait_for(Option::is_some).await {
            Ok(value) => value.clone().unwrap_or_else(|| Err(Error::cancelled())),
            Err(_) => Err(Error::cancelled()),
        }
    }
}

/// `asyncio.create_task(work)`: an asyncio task yields only where it really waits, so the task
/// runs outside tokio's cooperative budget (which would make a ready await yield after about 128
/// of them, e.g. in the manual worker's loop over failing streets).
pub(crate) fn spawn_task<F>(work: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    // The task inherits the creator's `provider_request_purpose`, as an asyncio task copies
    // the context it was created in.
    let purpose = logs_rs::port::api::provider_request_purpose();
    let work = logs_rs::port::api::Purpose(purpose, Box::pin(work));
    tokio::spawn(tokio::task::unconstrained(work))
}

/// The pending manual requests of a street (`set` object; identity matters, and its iteration
/// order decides the order of the checks and writes, so it is CPython's).
pub(crate) type Pending = Arc<Mutex<py_set::IntSet>>;
/// The subscriptions and forced ids of a street being polled.
pub(crate) type Active = Arc<Mutex<(Vec<Record>, BTreeSet<i64>)>>;

/// `_catalog_status[source_id]`: the keys set so far, in the order the original sets them.
pub(crate) type CatalogStatus = Dict;

/// One live-discovered street record kept for `/catalog/building-state` and delegated
/// subscription creation (never exposed on the public `/buildings` result).
#[derive(Clone)]
pub(crate) struct DiscoveryRecord {
    pub map: Dict,
    pub discovered_buildings: Vec<String>,
    pub answer: Option<Arc<Answer>>,
}

#[derive(Default)]
pub(crate) struct State {
    pub backfill_pending: bool,
    pub backfill_task: Option<Task>,
    pub feed_task: Option<Task>,
    pub reference_sources: BTreeSet<String>,
    pub last_full_reference_refresh: Option<f64>,
    pub feed_day: Option<jiff::civil::Date>,
    /// `None`: never read; `Some(None)`: no overrides table.
    pub feed_overrides: Option<Option<u64>>,
    pub clients: IndexMap<String, Arc<dyn AddressClient>>,
    pub refs: HashMap<String, (Option<i64>, Arc<catalog::Refs>)>,
    pub catalog_tasks: HashMap<String, Task>,
    pub catalog_runs: HashMap<String, Shared<i64>>,
    pub catalog_checked: HashMap<String, f64>,
    pub catalog_status: HashMap<String, CatalogStatus>,
    pub full_street_checks: HashMap<StreetKey, f64>,
    pub memberships: HashMap<String, Arc<CatalogMembership>>,
    pub next_request: HashMap<String, f64>,
    pub paused: HashMap<String, (f64, f64)>,
    recovery: HashMap<String, u8>,
    pacing: HashMap<String, pacing::Pacing>,
    pub pause_errors: HashMap<String, String>,
    pub regional_seen: HashMap<String, Option<i64>>,
    pub regional_cache: HashMap<String, (catalog::Version, Arc<Dict>)>,
    pub regional_group_ids: HashMap<String, (i64, Arc<HashSet<String>>)>,
    pub reprojections: HashMap<String, Task>,
    pub reprojection_requests: HashMap<String, i64>,
    pub reprojection_skip: HashMap<String, HashSet<(String, String)>>,
    pub task: Option<Task>,
    pub manual_queues: HashMap<String, VecDeque<StreetKey>>,
    pub manual_workers: HashMap<String, Task>,
    pub manual_pending: HashMap<StreetKey, Pending>,
    pub active_streets: HashMap<StreetKey, Active>,
    /// `_discovered`: the houses of a live discovery and the provider answer they came from.
    pub discovered: IndexMap<StreetKey, (f64, Vec<String>, Option<DiscoveryRecord>)>,
    pub discovering: HashMap<StreetKey, Shared<Vec<String>>>,
    /// `_discovery_records`: the answer a running discovery's `buildings()` call hands it.
    pub discovery_records: HashMap<StreetKey, DiscoveryRecord>,
    pub stop_task: Option<Shared<()>>,
    pub stopping: bool,
}

/// The street sweeps the service starts and stops (`self.sweep.launch()`,
/// `self.sweep.shutdown()`): [`ServiceSweeps`] ([`AddressService::attach_sweeps`]); [`NoSweeps`]
/// does nothing.
pub trait Sweeps: Send + Sync {
    fn launch(&self) -> BoxFuture<'_, Result<(), Error>>;
    fn shutdown(&self) -> BoxFuture<'_, ()>;
}

pub struct NoSweeps;

impl Sweeps for NoSweeps {
    fn launch(&self) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async { Ok(()) })
    }
    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// `AddressService(parent, clients=..., clock=..., sleep=...)`.
pub struct AddressService {
    pub parent: Arc<Parent>,
    settings: Arc<RwLock<Arc<Settings>>>,
    pub stores: IndexMap<String, Arc<AddressStore>>,
    pub integration_store: Arc<IntegrationStore>,
    pub group_lookup: Arc<dyn GroupResolver>,
    factory: Arc<dyn ClientFactory>,
    sweeps: RwLock<Arc<dyn Sweeps>>,
    pub env: Env,
    pub(crate) state: Mutex<State>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub(crate) feed_wakeup: tokio::sync::watch::Sender<bool>,
    tasks: std::sync::atomic::AtomicU64,
    me: Weak<AddressService>,
}

/// What [`AddressService::new`] takes besides the parent and the settings.
pub struct Parts {
    pub clients: IndexMap<String, Arc<dyn AddressClient>>,
    pub factory: Arc<dyn ClientFactory>,
    pub group_lookup: Arc<dyn GroupResolver>,
    pub env: Env,
    /// The integration store's own clock, tokens, epochs and log.
    pub integration_env: integration_db_rs::port::api::Env,
}

impl AddressService {
    /// Opens the address stores of every source and the integration store (their schemas), as
    /// the original's constructor does. The Kyiv group lookup is built by the caller.
    pub fn new(
        parent: Arc<Parent>,
        settings: Settings,
        parts: Parts,
    ) -> Result<Arc<AddressService>, Error> {
        let settings = Arc::new(RwLock::new(Arc::new(settings)));
        let wall = Arc::clone(&parts.env.now);
        let mut stores = IndexMap::new();
        for (key, db) in &parent.databases {
            let clock: db_rs::port::api::Clock = Arc::clone(&wall);
            let store = AddressStore::with_clock(Arc::clone(db), clock)?;
            stores.insert(key.clone(), Arc::new(store));
        }
        let shared = Arc::clone(&settings);
        let source: integration_db_rs::port::api::SettingsSource = Arc::new(move || {
            let current = shared
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            store_settings(&current)
        });
        let codec = settings
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .integration_journal_codec
            .clone();
        let integration = IntegrationStore::with_env(
            Arc::clone(&parent.db),
            &codec,
            source,
            parts.integration_env,
        )?;
        let (feed_wakeup, _) = tokio::sync::watch::channel(false);
        Ok(Arc::new_cyclic(|me| AddressService {
            parent,
            settings,
            stores,
            integration_store: Arc::new(integration),
            group_lookup: parts.group_lookup,
            factory: parts.factory,
            sweeps: RwLock::new(Arc::new(NoSweeps)),
            env: parts.env,
            state: Mutex::new(State {
                backfill_pending: true,
                clients: parts.clients,
                ..State::default()
            }),
            locks: Mutex::new(HashMap::new()),
            feed_wakeup,
            tasks: std::sync::atomic::AtomicU64::new(1),
            me: me.clone(),
        }))
    }

    pub(crate) fn me(&self) -> Option<Arc<AddressService>> {
        self.me.upgrade()
    }

    pub(crate) fn next_task_id(&self) -> u64 {
        self.tasks.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    }

    /// `self.sweep` (with `self.group_sweep` behind it).
    pub fn set_sweeps(&self, sweeps: Arc<dyn Sweeps>) {
        *self.sweeps.write().unwrap_or_else(PoisonError::into_inner) = sweeps;
    }

    pub(crate) fn sweeps(&self) -> Arc<dyn Sweeps> {
        Arc::clone(&self.sweeps.read().unwrap_or_else(PoisonError::into_inner))
    }

    pub fn settings(&self) -> Arc<Settings> {
        Arc::clone(&self.settings.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// `manager.settings = settings`.
    pub fn set_settings(&self, settings: Settings) {
        *self
            .settings
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(settings);
    }

    pub(crate) fn st(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    pub fn stopping(&self) -> bool {
        self.st().stopping
    }

    /// `manager._stopping = value` (the tests set it).
    pub fn set_stopping(&self, value: bool) {
        self.st().stopping = value;
    }

    pub fn backfill_pending(&self) -> bool {
        self.st().backfill_pending
    }

    pub fn now(&self) -> jiff::Timestamp {
        (self.env.now)()
    }

    pub fn clock(&self) -> f64 {
        (self.env.clock)()
    }

    pub(crate) fn log(&self, level: log::Level, text: &str) {
        (self.env.log)(level, text);
    }

    /// `self.clients.get(source_id)`.
    pub fn client_of(&self, source_id: &str) -> Option<Arc<dyn AddressClient>> {
        self.st().clients.get(source_id).cloned()
    }

    /// `self.clients.items()`, in insertion order.
    pub fn clients(&self) -> Vec<(String, Arc<dyn AddressClient>)> {
        let st = self.st();
        st.clients
            .iter()
            .map(|(k, c)| (k.clone(), c.clone()))
            .collect()
    }

    /// `manager.clients[source_id] = client`.
    pub fn set_client(&self, source_id: &str, client: Arc<dyn AddressClient>) {
        self.st().clients.insert(source_id.to_string(), client);
    }

    /// `regional_address.client_class(source)`.
    pub(crate) fn client_class(
        source: &Source,
    ) -> Option<regional_address_rs::port::api::Provider> {
        regional_address_rs::port::api::client_class(&source.adapter, &source.region)
    }

    pub fn supported(&self, source_id: &str) -> Result<bool, Error> {
        let source = self.parent.source(source_id)?;
        Ok(source.adapter == "dtek" || Self::client_class(&source).is_some())
    }

    pub fn regional(&self, source_id: &str) -> Result<bool, Error> {
        Ok(Self::client_class(&self.parent.source(source_id)?).is_some())
    }

    pub fn unsupported_reason(&self, source_id: &str) -> Result<Option<String>, Error> {
        if self.supported(source_id)? {
            return Ok(None);
        }
        let source = self.parent.source(source_id)?;
        Ok(Some(
            regional_address_rs::port::api::unsupported_reason(&source.region).to_string(),
        ))
    }

    pub fn store(&self, source_id: &str) -> Result<Arc<AddressStore>, Error> {
        let id = self.parent.source(source_id)?.id;
        self.stores
            .get(&id)
            .cloned()
            .ok_or_else(|| Error::new("KeyError", py_text::repr(&id)))
    }

    pub(crate) fn require_enabled(&self, source_id: &str) -> Result<(), Error> {
        if !self.supported(source_id)? {
            return Err(Error::new("ValueError", UNSUPPORTED));
        }
        if !self.parent.source(source_id)?.enabled {
            return Err(Error::new("AddressPollingDisabled", POLLING_OFF));
        }
        Ok(())
    }

    /// `_client(source_id)`: the cached client, or a new one of the source's class.
    pub fn client(&self, source_id: &str) -> Result<Arc<dyn AddressClient>, Error> {
        self.require_enabled(source_id)?;
        if let Some(client) = self.client_of(source_id) {
            return Ok(client);
        }
        let source = self.parent.source(source_id)?;
        let me = self.me.clone();
        let id = source.id.clone();
        let refs: RefsFn = Arc::new(move |settlement: &str, street: &str| match me.upgrade() {
            Some(service) => service.address_refs(&id, settlement, street),
            None => Ok(None),
        });
        let client = self.factory.create(&source, &self.settings(), refs)?;
        let mut st = self.st();
        Ok(Arc::clone(
            st.clients.entry(source_id.to_string()).or_insert(client),
        ))
    }

    /// `_source_lock(source_id)`.
    pub fn source_lock(&self, source_id: &str) -> Result<Arc<tokio::sync::Mutex<()>>, Error> {
        let id = self.parent.source(source_id)?.id;
        Ok(Arc::clone(lock(&self.locks).entry(id).or_default()))
    }

    /// `_run_store_work(operation)` (inline variant for non-`'static` closures).
    pub(crate) fn store_work<T>(
        &self,
        work: impl FnOnce() -> Result<T, Error>,
    ) -> Result<T, Error> {
        if self.stopping() {
            return Err(Error::cancelled());
        }
        work()
    }

    pub(crate) async fn run_blocking_store<T, F>(&self, work: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(Arc<AddressService>) -> Result<T, Error> + Send + 'static,
    {
        let me = self.me().ok_or_else(Error::cancelled)?;
        if !self.env.offload_store_work {
            return work(me);
        }
        let (send, mut receive) = tokio::sync::oneshot::channel();
        (self.env.spawn_blocking)(Box::new(move || {
            let _ = send.send(work(me));
        }))
        .await
        .map_err(|_| Error::cancelled())?;
        receive.try_recv().map_err(|_| Error::cancelled())?
    }

    /// `_run_store_work(operation)`: `CancelledError` while the service stops, else runs the
    /// synchronous SQLite/compression work on `env.spawn_blocking` (when
    /// `env.offload_store_work` is enabled, the production default) so Tokio async workers are
    /// never parked on SQLite mutexes or zlib dictionary builds.
    pub(crate) async fn run_store_work<T, F>(&self, work: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(Arc<AddressService>) -> Result<T, Error> + Send + 'static,
    {
        if self.stopping() {
            return Err(Error::cancelled());
        }
        self.run_blocking_store(work).await
    }

    /// Deferred rows from older releases must remain distinguishable from failed attempts.
    pub fn annotate_deferred(subscription: &mut Dict, paused: bool) {
        if matches!(subscription.get("last_error"), Some(PyValue::Str(text)) if text == poll::DEFERRED)
        {
            let status = if paused {
                "provider_backoff"
            } else {
                "provider_queue"
            };
            subscription.insert("update_status".into(), s(status));
        }
    }

    /// `_paused_for(source_id)`.
    pub fn paused_for(&self, source_id: &str) -> f64 {
        let paused = self.st().paused.get(source_id).copied();
        paused.map_or(0.0, |(until, _)| (until - self.clock()).max(0.0))
    }

    pub(crate) fn pause(&self, source_id: &str, error: &Error) {
        let maximum = self.settings().retry_backoff_max;
        let delay = {
            let mut st = self.st();
            st.recovery.remove(source_id);
            let previous = st.paused.get(source_id).copied();
            let delay = maximum.min(previous.map_or(PROVIDER_BACKOFF_START, |p| p.1 * 2.0));
            st.paused
                .insert(source_id.to_string(), (self.clock() + delay, delay));
            let text: String = error.message.chars().take(300).collect();
            st.pause_errors.insert(source_id.to_string(), text);
            delay
        };
        self.log(
            log::Level::Warn,
            &format!(
                "[{source_id}] Постачальник не відповідає ({error}): адресні запити відкладено на {} с",
                fetchers_rs::port::api::format_0f(delay)
            ),
        );
    }

    pub(crate) fn resume(&self, source_id: &str) {
        let resumed = {
            let mut st = self.st();
            st.pause_errors.remove(source_id);
            let probe = st.paused.remove(source_id).is_some();
            if probe {
                st.recovery.insert(source_id.to_string(), 0);
            }
            if let Some(step) = st.recovery.get_mut(source_id) {
                let delay = match *step {
                    0..=2 => 10.0,
                    3..=7 => 5.0,
                    _ => 2.0,
                };
                *step += 1;
                if *step == 18 {
                    st.recovery.remove(source_id);
                }
                // Pace already reserved the regular minimum interval on lookup completion.
                let next = st.next_request.entry(source_id.to_string()).or_default();
                *next = next.max(self.clock() + delay);
            }
            probe
        };
        if resumed {
            self.log(
                log::Level::Info,
                &format!("[{source_id}] Адресні запити до постачальника відновлено"),
            );
        }
    }

    /// `provider_pause(source_id)`: the shared breaker of the source, for the admin.
    pub fn provider_pause(&self, source_id: &str) -> Result<Dict, Error> {
        let remaining = self.paused_for(source_id);
        let resume_at = match remaining > 0.0 {
            true => s(&self.iso_after(remaining)?),
            false => PyValue::Null,
        };
        let error = self.st().pause_errors.get(source_id).cloned();
        Ok(dict([
            ("paused", PyValue::Bool(remaining > 0.0)),
            ("paused_for_seconds", PyValue::Float(round1(remaining))),
            ("resume_at", resume_at),
            ("last_error", opt_s(error.as_deref())),
        ]))
    }

    /// `iso(utcnow() + timedelta(seconds=seconds))`.
    pub(crate) fn iso_after(&self, seconds: f64) -> Result<String, Error> {
        let us = integration_db_rs::port::api::timedelta_us(seconds)?;
        let now = self.now().as_microsecond();
        let at = now
            .checked_add(us)
            .and_then(|us| jiff::Timestamp::from_microsecond(us).ok())
            .ok_or_else(|| Error::new("OverflowError", "date value out of range"))?;
        Ok(db_rs::port::api::iso(at))
    }
}

/// `round(x, 1)`.
pub fn round1(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.1}").parse().unwrap_or(x)
}

/// What the integration store reads from `reference_settings=lambda: self.settings`.
pub fn store_settings(settings: &Settings) -> StoreSettings {
    StoreSettings {
        reference: reference_settings(settings),
        grouped_journal_sources: settings.integration_grouped_journal_sources.clone(),
    }
}

/// `settings=self.settings` of the reference schedule helpers.
pub fn reference_settings(
    settings: &Settings,
) -> address_schedule_fallback_rs::port::api::ReferenceSettings {
    address_schedule_fallback_rs::port::api::ReferenceSettings {
        group_lookup_enabled: settings.group_lookup_enabled,
        max_age_seconds: settings.schedule_fallback_max_age_seconds,
    }
}

/// `utcnow() - datetime.fromisoformat(text)` in microseconds, with the original's errors (a
/// naive time is a `TypeError`).
pub(crate) fn age_us(now: jiff::Timestamp, text: &str) -> Result<i128, Error> {
    let (local, offset) =
        py_datetime::fromisoformat_checked(text).map_err(|e| Error::new("ValueError", e))?;
    let Some(offset) = offset else {
        return Err(Error::new(
            "TypeError",
            "can't subtract offset-naive and offset-aware datetimes",
        ));
    };
    let at = py_datetime::Naive(local.0 - offset).unix_us();
    Ok(i128::from(now.as_microsecond()) - i128::from(at))
}

/// `timedelta.total_seconds()`.
pub(crate) fn total_seconds(us: i128) -> f64 {
    let (sign, a) = (if us < 0 { "-" } else { "" }, us.unsigned_abs());
    let text = format!("{sign}{}.{:06}", a / 1_000_000, a % 1_000_000);
    text.parse().unwrap_or(f64::NAN)
}

/// `_revision(value)`: the provider's schedule version as a UTC instant (microseconds).
pub fn revision(value: Option<&PyValue>) -> Result<Option<i64>, Error> {
    let Some(PyValue::Str(text)) = value else {
        return Ok(None);
    };
    let kyiv = py_datetime::Zone(scraper_rs::port::api::source_tz());
    let overflow = || Error::new("OverflowError", py_datetime::OUT_OF_RANGE);
    for format in [
        "%d.%m.%Y %H:%M",
        "%H:%M %d.%m.%Y",
        "%d.%m.%Y %H:%M:%S",
        "%H:%M:%S %d.%m.%Y",
    ] {
        if let Some(local) = py_datetime::strptime(text, format) {
            let utc = kyiv.localize(local).utc().ok_or_else(overflow)?;
            return Ok(Some(utc.unix_us()));
        }
    }
    let Some((local, offset)) = py_datetime::fromisoformat(&text.replace('Z', "+00:00")) else {
        return Ok(None);
    };
    if !(text.contains('T') || text.contains(' ')) {
        return Ok(None);
    }
    let aware = match offset {
        None => kyiv.localize(local),
        Some(offset) => py_datetime::Aware { local, offset },
    };
    Ok(Some(aware.utc().ok_or_else(overflow)?.unix_us()))
}

/// `(value or {}).get(key)`.
pub(crate) fn or_get<'a>(
    value: Option<&'a PyValue>,
    key: &str,
) -> Result<Option<&'a PyValue>, Error> {
    Ok(py_ops::or_dict(value, "get")?.get(key))
}

/// `_context_version(context)`.
pub fn context_version(context: &Dict) -> Result<Option<i64>, Error> {
    let fact = or_get(context.get("fact"), "update")?;
    let value = match fact.is_some_and(PyValue::truthy) {
        true => fact,
        false => or_get(context.get("preset"), "updateFact")?,
    };
    revision(value)
}

/// `_failure_kind(answer)`: why an answer has no valid house.
pub fn failure_kind(answer: &Answer) -> &'static str {
    let raw = &answer.raw;
    if answer.invalid_json || !matches!(raw, PyValue::Dict(_) | PyValue::List(_)) {
        return match address_client_rs::port::api::protection_body(raw) {
            true => "protection",
            false => "non_json",
        };
    }
    let PyValue::Dict(map) = raw else {
        return "malformed";
    };
    if !matches!(map.get("result"), Some(PyValue::Bool(true))) {
        return "result_false";
    }
    match map.get("data") {
        Some(PyValue::Dict(d)) if d.is_empty() => "empty",
        Some(PyValue::List(l)) if l.is_empty() => "empty",
        Some(PyValue::Dict(_)) => "invalid_buildings",
        _ => "malformed",
    }
}

/// `_requested_buildings(record)`: the houses of a targeted check, `None` for a whole street.
pub fn requested_buildings(record: Option<&Dict>) -> Option<BTreeSet<String>> {
    let Some(PyValue::Dict(raw)) = record.and_then(|r| r.get("raw")) else {
        return None;
    };
    let Some(PyValue::List(items)) = raw.get("requested_buildings") else {
        return None;
    };
    items
        .iter()
        .map(|item| match item {
            PyValue::Str(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// `_entry_groups(entry)`: the confirmed groups of a house from `sub_type_reason`.
pub fn entry_groups(entry: Option<&PyValue>) -> Vec<String> {
    let Some(PyValue::Dict(map)) = entry else {
        return Vec::new();
    };
    let Some(PyValue::List(values)) = map.get("sub_type_reason") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for value in values {
        let PyValue::Str(text) = value else {
            return Vec::new();
        };
        let stripped = py_text::strip(text);
        if !stripped.is_empty() {
            out.push(stripped.to_string());
        }
    }
    out
}
