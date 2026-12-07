//! The Rust API of `street_sweep.py`: the operator-started crawl of a provider's catalogue
//! streets (GLOSSARY: street sweep). Two jobs per source, `all` (every street of the current
//! catalogue, periodically) and `missing` (streets without saved houses), one runner per source
//! with active jobs, a persistent cursor and per-pass counters, the provider's health (slowdown,
//! back-off, auto pause), the shared breaker of the address service, the proxy session rule and
//! the Kyiv coordination claims.
//!
//! [`StreetSweep`] runs over a [`SweepManager`] (the address service: sources, settings, the
//! breaker, catalogue membership, `sweep_street`), db-rs's [`Database`], a monotonic clock, a
//! sleep and a wall clock. State changes run under one lock (`_state_lock`); provider waits never
//! hold it. Errors are `py_value::PyError` with the original's classes and texts.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use db_rs::port::api::{Clock, Database, system_clock};
use indexmap::IndexMap;
use py_value::{PyError, PyValue};
use rusqlite::types::Value;
use street_sweep_coordination_rs::port::api::{
    Assignment, Claim, LEASE_SECONDS, StreetSweepCoordination, TokenSource, uuid4_hex,
};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::sql;
pub use super::store::{
    Changes, Defaults, Health, Job, MODES, PASS_COUNTERS, StreetPrev, StreetRow, StreetSweepStore,
};
use super::store::{cleared_pass, int, opt_text, rows, text};
pub use super::time::{Moment, number, pymax, pymin, round};
use super::time::{parse, parse_value, seconds_until};

/// `MAX_DELAY`.
pub const MAX_DELAY: f64 = 600.0;
/// `MAX_PERIOD`.
pub const MAX_PERIOD: i64 = 30 * 86400;
const FRESH_WINDOW_MAX: f64 = 6.0 * 3600.0;
const MAX_SLOWDOWN: f64 = 16.0;
const PROVIDER_BACKOFF_MAX: f64 = 3600.0;
/// `AUTO_PAUSE_AFTER`.
pub const AUTO_PAUSE_AFTER: i64 = 8;
const SUCCESSES_TO_SPEED_UP: i64 = 10;
const STREET_PROVIDER_ATTEMPTS: i64 = 3;
const STREET_RETRY_START: f64 = 6.0 * 3600.0;
const STREET_RETRY_MAX: f64 = 7.0 * 86400.0;
const RECOUNT_INTERVAL: f64 = 60.0;
const COUNTERS_TTL: f64 = 60.0;
const RECHECK_INTERVAL: f64 = 60.0;
/// `PROXY_PROBE_AFTER`.
pub const PROXY_PROBE_AFTER: f64 = 1800.0;
/// `ERROR_WAIT`.
pub const ERROR_WAIT: f64 = 60.0;
const MAX_WAIT: f64 = 3600.0;
const RECENT_ERRORS: usize = 20;
const SCAN_CHUNK: usize = 256;
const SCAN_LIMIT: usize = 4096;
const COUNT_CHUNK: usize = 2000;
const EMA_WEIGHT: f64 = 0.2;
const SUCCESS: [&str; 2] = ["ok", "partial"];
const PROVIDER_FAILURES: [&str; 3] = ["protection", "non_json", "transport"];
const STREET_FAILURES: [&str; 5] = [
    "result_false",
    "empty",
    "malformed",
    "invalid_buildings",
    "not_in_catalog",
];
#[rustfmt::skip]
const KIND_MESSAGES: [(&str, &str); 6] = [
    ("protection", "Постачальник повернув захисну сторінку (Incapsula/CAPTCHA) замість даних"),
    ("non_json", "Постачальник повернув відповідь не у форматі JSON"),
    ("result_false", "Постачальник не повернув будинків цієї вулиці (result: false)"),
    ("empty", "Постачальник повернув порожній перелік будинків"),
    ("malformed", "Постачальник повернув некоректну структуру переліку будинків"),
    ("not_in_catalog", "Вулиці немає в поточному довіднику постачальника"),
];
/// `UNSUPPORTED`.
pub const UNSUPPORTED: &str =
    "Обхід вулиць недоступний: пошук за адресою для цього постачальника не підтримується";
/// `SOURCE_DISABLED`.
pub const SOURCE_DISABLED: &str = "Опитування джерела вимкнено в конфігурації";
/// `SWEEP_DISABLED`.
pub const SWEEP_DISABLED: &str =
    "Обхід вулиць вимкнено в конфігурації сервісу (POWER_STREET_SWEEP_ENABLED=0)";
/// `STOPPING`.
pub const STOPPING: &str = "Сервіс завершує роботу; повторіть пізніше";
/// The logger of the original (`power.street_sweep`).
pub const LOGGER: &str = "power.street_sweep";
/// The `provider_request_purpose` of every `sweep_street` call (logs-rs `context_purpose`).
pub const PURPOSE: &str = "sweep";
const KYIV: &str = "dtek-kyiv";
const KYIV_SETTLEMENTS: [&str; 4] = ["", "Київ", "м. Київ", "м.Київ"];

fn mode_priority(mode: &str) -> i64 {
    i64::from(mode != "missing")
}

fn default_period(mode: &str) -> i64 {
    if mode == "all" { 86400 } else { 21600 }
}

fn min_period(mode: &str) -> i64 {
    if mode == "all" { 3600 } else { 0 }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn items<const N: usize>(items: [(&str, PyValue); N]) -> IndexMap<String, PyValue> {
    items.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn dict<const N: usize>(entries: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items(entries))
}

fn float(x: f64) -> PyValue {
    PyValue::Float(x)
}

/// A level of the original's log records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warning,
    /// `log.exception`: ERROR with the traceback, which the port does not have.
    Error,
}

impl Level {
    /// `levelname`.
    pub fn name(self) -> &'static str {
        match self {
            Level::Info => "INFO",
            Level::Warning => "WARNING",
            Level::Error => "ERROR",
        }
    }
}

/// Where the records of [`LOGGER`] go: the level and the formatted message.
pub type Log = Arc<dyn Fn(Level, &str) + Send + Sync>;
/// The monotonic clock (`manager._clock`), in seconds.
pub type Mono = Arc<dyn Fn() -> f64 + Send + Sync>;
/// A boxed future of a sleep.
pub type SleepFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
/// `manager._sleep`.
pub type Sleep = Arc<dyn Fn(f64) -> SleepFuture + Send + Sync>;
/// `eligible` of `sweep_street`: called under the source lock, right before the request.
pub type Eligible<'a> = &'a (dyn Fn() -> Result<bool, PyError> + Send + Sync);

/// A source as the sweep reads it (`manager.parent.sources[id]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SweepSource {
    pub id: String,
    pub name: String,
    pub region: String,
    pub enabled: bool,
    pub adapter: String,
}

/// The settings the sweep reads with `getattr` defaults; `None` is an absent attribute.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SweepSettings {
    pub address_min_delay: Option<f64>,
    pub street_sweep_min_delay: Option<f64>,
    pub street_sweep_default_delay: Option<f64>,
    pub street_sweep_enabled: Option<bool>,
    pub street_sweep_startup_delay: Option<f64>,
    pub poll_timeout: Option<f64>,
}

/// `manager.provider_pause(source_id)`: the shared breaker of the address service.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderPause {
    pub paused: bool,
    pub paused_for_seconds: f64,
    pub resume_at: Option<String>,
    pub last_error: Option<String>,
}

/// `d[key]` as a finite float (an int converted), else `None`.
fn number_of(d: &IndexMap<String, PyValue>, key: &str) -> Option<f64> {
    match d.get(key) {
        Some(PyValue::Float(x)) if x.is_finite() => Some(*x),
        Some(PyValue::Int(i)) => Some(i.saturating_i64() as f64),
        _ => None,
    }
}

/// `d[key]` when it is a `str`.
pub fn text_of(d: &IndexMap<String, PyValue>, key: &str) -> Option<String> {
    match d.get(key) {
        Some(PyValue::Str(t)) => Some(t.clone()),
        _ => None,
    }
}

impl ProviderPause {
    /// The dict `manager.provider_pause(source_id)` returns, as the sweep reads it.
    pub fn from_dict(d: &IndexMap<String, PyValue>) -> ProviderPause {
        ProviderPause {
            paused: d.get("paused").is_some_and(PyValue::truthy),
            paused_for_seconds: number_of(d, "paused_for_seconds").unwrap_or(0.0),
            resume_at: text_of(d, "resume_at"),
            last_error: text_of(d, "last_error"),
        }
    }

    fn none() -> ProviderPause {
        ProviderPause {
            paused: false,
            paused_for_seconds: 0.0,
            resume_at: None,
            last_error: None,
        }
    }

    fn items(&self) -> IndexMap<String, PyValue> {
        items([
            ("paused", PyValue::Bool(self.paused)),
            ("paused_for_seconds", float(self.paused_for_seconds)),
            ("resume_at", opt_text(self.resume_at.as_deref())),
            ("last_error", opt_text(self.last_error.as_deref())),
        ])
    }
}

/// `CatalogMembership`: the exact keys of one catalogue revision (`None`: unusable).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Membership {
    pub revision: Option<i64>,
    pub keys: Option<Vec<(String, String)>>,
}

/// The arguments of `manager.sweep_street(...)`.
pub struct StreetRequest<'a> {
    pub source_id: &'a str,
    pub settlement: &'a str,
    pub street: &'a str,
    pub allow_proxy: bool,
    pub eligible: Eligible<'a>,
    pub reset_proxy_session: bool,
    /// [`PURPOSE`]: the purpose the provider requests of this call are logged with.
    pub purpose: &'static str,
}

/// The result dict of `sweep_street`, as far as the sweep reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct StreetResult {
    pub outcome: String,
    pub requested: bool,
    pub error: Option<String>,
    pub houses: i64,
    pub new_houses: i64,
    pub grouped_houses: i64,
    pub new_street: bool,
    /// `None` also stands for a value that is not a finite number.
    pub duration: Option<f64>,
}

impl StreetResult {
    /// The result dict of `manager.sweep_street(...)`, as the sweep reads it.
    pub fn from_dict(d: &IndexMap<String, PyValue>) -> StreetResult {
        let count = |key| number_of(d, key).map_or(0, |x| x as i64);
        let flag = |key| d.get(key).is_some_and(PyValue::truthy);
        StreetResult {
            outcome: text_of(d, "outcome").unwrap_or_default(),
            requested: flag("requested"),
            error: text_of(d, "error"),
            houses: count("houses"),
            new_houses: count("new_houses"),
            grouped_houses: count("grouped_houses"),
            new_street: flag("new_street"),
            duration: number_of(d, "duration"),
        }
    }

    fn unexpected(class: &str) -> StreetResult {
        StreetResult {
            outcome: "error".into(),
            requested: true,
            error: Some(format!("Непередбачена помилка обходу ({class})")),
            houses: 0,
            new_houses: 0,
            grouped_houses: 0,
            new_street: false,
            duration: Some(0.0),
        }
    }
}

/// What the sweep needs from the address service (the original's `manager`).
pub trait SweepManager: Send + Sync + 'static {
    /// `manager.parent.sources`, in catalogue order.
    fn sources(&self) -> Vec<SweepSource>;
    /// `manager.settings`.
    fn settings(&self) -> SweepSettings;
    fn supported(&self, source_id: &str) -> bool;
    /// `manager.unsupported_reason(source_id)` (`None` also when the service has none).
    fn unsupported_reason(&self, source_id: &str) -> Option<String>;
    fn regional(&self, source_id: &str) -> bool;
    fn request_catalog(&self, source_id: &str) -> Result<(), PyError>;
    /// `manager.catalog_collection(source_id)` (`None` also when the service has none).
    fn catalog_collection(&self, source_id: &str) -> Option<PyValue>;
    /// `manager._stopping`.
    fn stopping(&self) -> bool;
    /// `manager.clients.get(source_id).using_proxy`.
    fn using_proxy(&self, source_id: &str) -> bool;
    fn provider_pause(&self, source_id: &str) -> ProviderPause;
    /// `manager._paused_for(source_id)`.
    fn paused_for(&self, source_id: &str) -> f64;
    fn catalog_membership(&self, source_id: &str) -> Result<Option<Membership>, PyError>;
    /// `(source_id, settlement, street) in manager._active_streets`.
    fn active_street(&self, source_id: &str, settlement: &str, street: &str) -> bool;
    /// `manager.backfill_pending`.
    fn backfill_pending(&self) -> bool;
    /// `manager._clock()`.
    fn monotonic(&self) -> f64;
    /// `manager._sleep(seconds)`.
    fn sleep(&self, seconds: f64) -> SleepFuture;
    /// `manager.sweep_street(...)`.
    fn sweep_street<'a>(
        &'a self,
        request: StreetRequest<'a>,
    ) -> impl Future<Output = Result<StreetResult, PyError>> + Send + 'a;
    /// `manager.group_sweep._capture_controls()`.
    fn group_capture_controls(&self);
    /// `manager.group_sweep.controls_mode(mode)`.
    fn group_controls_mode(&self, mode: &str) -> bool;
    /// `manager.group_sweep.status()`.
    fn group_status(&self) -> PyValue;
    /// `manager.group_sweep.wake_async()`.
    fn group_wake(&self) -> impl Future<Output = ()> + Send;
    /// `manager.group_sweep.launch()`.
    fn group_launch(&self) -> impl Future<Output = ()> + Send;
    /// `manager.group_sweep.shutdown()`.
    fn group_shutdown(&self) -> impl Future<Output = ()> + Send;
}

/// The keyword arguments `delay_seconds`, `period_seconds`, `use_proxy` (`Null`: not given).
#[derive(Clone, Debug, PartialEq)]
pub struct Patch {
    pub delay_seconds: PyValue,
    pub period_seconds: PyValue,
    pub use_proxy: PyValue,
}

impl Default for Patch {
    fn default() -> Self {
        Patch {
            delay_seconds: PyValue::Null,
            period_seconds: PyValue::Null,
            use_proxy: PyValue::Null,
        }
    }
}

/// The phases of a source's jobs (mode -> phase).
pub type Phases = IndexMap<String, String>;

/// A scheduling decision of `step` (the original's dicts; `None` ends the runner).
#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Wait {
        seconds: f64,
        phases: Phases,
    },
    PassStarted {
        mode: String,
    },
    Recount {
        mode: String,
    },
    PassFinished {
        mode: String,
    },
    Scan {
        mode: String,
    },
    Cancelled {
        mode: String,
        settlement: String,
        street: String,
    },
    Paused {
        mode: String,
        outcome: String,
    },
    Request {
        mode: String,
        outcome: String,
        settlement: String,
        street: String,
        seconds: Option<f64>,
    },
}

impl Decision {
    /// `decision.get("seconds", 0.0)`.
    pub fn seconds(&self) -> f64 {
        match self {
            Decision::Wait { seconds, .. } => *seconds,
            Decision::Request { seconds, .. } => seconds.unwrap_or(0.0),
            _ => 0.0,
        }
    }

    /// The original's dict.
    pub fn to_py(&self) -> PyValue {
        let s = |v: &str| text(v);
        let action = |name: &str, mode: &str| [("action", s(name)), ("mode", s(mode))];
        match self {
            Decision::Wait { seconds, phases } => dict([
                ("action", s("wait")),
                ("seconds", float(*seconds)),
                ("phases", phases_py(phases)),
            ]),
            Decision::PassStarted { mode } => dict(action("pass_started", mode)),
            Decision::Recount { mode } => dict(action("recount", mode)),
            Decision::PassFinished { mode } => dict(action("pass_finished", mode)),
            Decision::Scan { mode } => dict(action("scan", mode)),
            Decision::Cancelled {
                mode,
                settlement,
                street,
            } => dict([
                ("action", s("cancelled")),
                ("mode", s(mode)),
                ("settlement", s(settlement)),
                ("street", s(street)),
            ]),
            Decision::Paused { mode, outcome } => dict([
                ("action", s("paused")),
                ("mode", s(mode)),
                ("outcome", s(outcome)),
            ]),
            Decision::Request {
                mode,
                outcome,
                settlement,
                street,
                seconds,
            } => {
                let mut value = dict([
                    ("action", s("request")),
                    ("mode", s(mode)),
                    ("outcome", s(outcome)),
                    ("settlement", s(settlement)),
                    ("street", s(street)),
                ]);
                if let (Some(x), PyValue::Dict(items)) = (seconds, &mut value) {
                    items.insert("seconds".into(), float(*x));
                }
                value
            }
        }
    }
}

fn phases_py(phases: &Phases) -> PyValue {
    PyValue::Dict(phases.iter().map(|(k, v)| (k.clone(), text(v))).collect())
}

/// A street assigned to the Kyiv proxy worker (`proxy_task()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyTask {
    pub mode: String,
    pub generation: i64,
    pub pass_started_at: String,
    pub settlement: String,
    pub street: String,
    pub token: String,
}

impl ProxyTask {
    pub fn to_py(&self) -> PyValue {
        dict([
            ("mode", text(&self.mode)),
            ("generation", int(self.generation)),
            ("pass_started_at", text(&self.pass_started_at)),
            ("settlement", text(&self.settlement)),
            ("street", text(&self.street)),
            ("token", text(&self.token)),
        ])
    }
}

/// `_progress(job, ...)`.
#[derive(Clone, Debug, PartialEq)]
pub struct Progress {
    pub started_at: String,
    pub finished_at: Option<String>,
    pub total: i64,
    pub done: i64,
    pub ok: i64,
    pub errors: i64,
    pub skipped: i64,
    pub provider_failures: i64,
    pub houses_found: i64,
    pub houses_with_groups: i64,
    pub new_houses: i64,
    pub new_streets_with_data: i64,
}

impl Progress {
    pub fn to_py(&self) -> PyValue {
        dict([
            ("started_at", text(&self.started_at)),
            ("finished_at", opt_text(self.finished_at.as_deref())),
            ("total", int(self.total)),
            ("done", int(self.done)),
            ("ok", int(self.ok)),
            ("errors", int(self.errors)),
            ("skipped", int(self.skipped)),
            ("provider_failures", int(self.provider_failures)),
            ("houses_found", int(self.houses_found)),
            ("houses_with_groups", int(self.houses_with_groups)),
            ("new_houses", int(self.new_houses)),
            ("new_streets_with_data", int(self.new_streets_with_data)),
        ])
    }
}

/// `_progress(job, finished_at=..., reconcile=...)`.
pub fn progress(job: &Job, finished_at: Option<String>, reconcile: bool) -> Option<Progress> {
    let started_at = job.pass_started_at.clone()?;
    let c = |name| job.counter(name);
    let (ok, errors, mut skipped) = (c("pass_ok"), c("pass_errors"), c("pass_skipped"));
    let total = c("pass_total");
    if reconcile && total > ok + errors + skipped {
        // Streets that stopped being eligible before the end of the pass are skipped.
        skipped += total - (ok + errors + skipped);
    }
    let done = ok + errors + skipped;
    Some(Progress {
        started_at,
        finished_at,
        total: total.max(done),
        done,
        ok,
        errors,
        skipped,
        provider_failures: c("pass_provider_failures"),
        houses_found: c("pass_houses"),
        houses_with_groups: c("pass_grouped_houses"),
        new_houses: c("pass_new_houses"),
        new_streets_with_data: c("pass_new_streets"),
    })
}

/// `_health_changes(health, outcome, requested, duration, now)`: the new health, or `None`
/// for no change.
pub fn health_changes(
    health: &Health,
    outcome: &str,
    requested: bool,
    duration: Option<f64>,
    now: Moment,
) -> Result<Option<Health>, PyError> {
    if !requested {
        return Ok(None);
    }
    let mut changed = false;
    let mut new = health.clone();
    if let Some(d) = duration.filter(|d| d.is_finite() && *d >= 0.0) {
        new.avg_request_seconds = Some(match health.avg_request_seconds {
            None => d,
            Some(average) => (1.0 - EMA_WEIGHT) * average + EMA_WEIGHT * d,
        });
        changed = true;
    }
    if PROVIDER_FAILURES.contains(&outcome) {
        let failures = health.consecutive_failures + 1;
        // The shared breaker of the subscriptions stays closed: only the sweep waits.
        let start = if outcome == "transport" { 60.0 } else { 300.0 };
        let pause = pymin(PROVIDER_BACKOFF_MAX, start * 2f64.powi(exponent(failures)));
        new.consecutive_failures = failures;
        new.success_streak = 0;
        new.last_failure_kind = Some(outcome.to_string());
        new.slowdown = pymin(MAX_SLOWDOWN, health.slowdown * 2.0);
        new.backoff_until = Some(now.plus(pause)?.iso()?);
        changed = true;
    } else if SUCCESS.contains(&outcome) || STREET_FAILURES.contains(&outcome) {
        // The provider answers properly, even when the street itself is not found.
        let streak = health.success_streak + 1;
        new.consecutive_failures = 0;
        new.success_streak = streak;
        if streak >= SUCCESSES_TO_SPEED_UP {
            new.success_streak = 0;
            new.slowdown = pymax(1.0, health.slowdown / 2.0);
        }
        changed = true;
    }
    Ok(changed.then_some(new))
}

/// `min(n - 1, 16)` as the exponent of `2 ** ...`.
fn exponent(n: i64) -> i32 {
    i32::try_from(n.saturating_sub(1).min(16)).unwrap_or(i32::MIN)
}

/// `asyncio.Event` (`wait` ends once the flag is set).
struct Event(watch::Sender<bool>);

impl Event {
    fn new() -> Arc<Event> {
        Arc::new(Event(watch::channel(false).0))
    }
    fn set(&self) {
        self.0.send_replace(true);
    }
    fn clear(&self) {
        self.0.send_replace(false);
    }
    fn is_set(&self) -> bool {
        *self.0.borrow()
    }
    async fn wait(&self) {
        let mut rx = self.0.subscribe();
        if rx.wait_for(|set| *set).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// The street a source's runner is requesting.
#[derive(Clone, Debug)]
struct Current {
    mode: String,
    settlement: String,
    street: String,
    started_at: String,
}

/// A catalogue cached per revision: its keys sorted.
#[derive(Debug)]
struct Catalog {
    revision: Option<i64>,
    keys: Option<Arc<Vec<(String, String)>>>,
}

/// What the original keeps in memory only.
#[derive(Default)]
struct Memory {
    runners: HashMap<String, (u64, JoinHandle<()>)>,
    wake: HashMap<String, Arc<Event>>,
    woken: HashSet<String>,
    started: bool,
    closing: bool,
    started_at: f64,
    startup_bypass: HashSet<String>,
    current: HashMap<String, Current>,
    phases: HashMap<String, Phases>,
    finished: HashMap<(String, String), f64>,
    source_finished: HashMap<String, f64>,
    counted: HashMap<(String, String), f64>,
    catalogs: HashMap<String, Arc<Catalog>>,
    counters: HashMap<String, (Option<i64>, f64, PyValue)>,
    proxy_waits: HashMap<String, f64>,
    direct_probes: HashMap<String, f64>,
}

/// The options of `StreetSweep(manager, clock=, sleep=, now=)` and the module seams.
#[derive(Clone, Default)]
pub struct Options {
    /// `clock` (default `manager._clock`).
    pub clock: Option<Mono>,
    /// `sleep` (default `manager._sleep`).
    pub sleep: Option<Sleep>,
    /// `now` (default `utcnow`).
    pub now: Option<Clock>,
    /// The module's `utcnow` (the store's `created_at`/`updated_at`); default the wall clock.
    pub utcnow: Option<Clock>,
    /// The coordination's `uuid4().hex`.
    pub tokens: Option<TokenSource>,
    /// Where the log records go; default stderr.
    pub log: Option<Log>,
}

/// A request chosen by `_decision` (`_ScheduledRequest`).
struct Scheduled {
    mode: String,
    job: Job,
    key: (String, String),
    phases: Phases,
    probe: bool,
}

enum Next {
    Done(Option<Decision>),
    Request(Box<Scheduled>),
}

/// The flags `check_eligible` sets while the request waits for the source lock.
#[derive(Default)]
struct Flags {
    cancelled: bool,
    coordination_wait: bool,
    street_claim: Option<String>,
}

/// The `finally` of `_request` when the request future is dropped (cancelled): the claim is
/// finished and the current street forgotten.
struct RequestGuard<'a, M: SweepManager> {
    sweep: &'a StreetSweep<M>,
    source_id: &'a str,
    flags: &'a Mutex<Flags>,
    success: bool,
}

impl<M: SweepManager> Drop for RequestGuard<'_, M> {
    fn drop(&mut self) {
        let claim = lock(self.flags).street_claim.take();
        if let Some(token) = claim {
            let _ = self
                .sweep
                .serial(|| self.sweep.coordination.finish(&token, self.success));
        }
        self.sweep.mem().current.remove(self.source_id);
    }
}

/// The `finally` of `_run`.
struct RunGuard<'a, M: SweepManager> {
    sweep: &'a StreetSweep<M>,
    source_id: &'a str,
    token: Option<u64>,
    done: bool,
}

impl<M: SweepManager> Drop for RunGuard<'_, M> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let mut memory = self.sweep.mem();
        let active = match self.token {
            Some(tok) => memory.runners.get(self.source_id).map(|(t, _)| *t) == Some(tok),
            None => true,
        };
        if active {
            if self.token.is_some() {
                memory.runners.remove(self.source_id);
            }
            memory.current.remove(self.source_id);
            memory.phases.remove(self.source_id);
        }
    }
}

/// `StreetSweep`: background sweep jobs, one runner task per source with active jobs. The
/// operator methods only change the saved state and wake the source's runner; they never take
/// the source lock nor wait for the provider.
pub struct StreetSweep<M: SweepManager> {
    pub manager: Arc<M>,
    pub store: StreetSweepStore,
    pub coordination: StreetSweepCoordination,
    db: Arc<Database>,
    clock: Mono,
    sleep: Sleep,
    now: Clock,
    log: Log,
    serial: Mutex<()>,
    memory: Mutex<Memory>,
    next_runner: AtomicU64,
}

impl<M: SweepManager> StreetSweep<M> {
    /// `StreetSweep(manager, clock=, sleep=, now=)` over the shared database `db`
    /// (`manager.parent.db`): creates the sweep tables and the coordination tables.
    pub fn new(manager: Arc<M>, db: Arc<Database>, options: Options) -> Result<Arc<Self>, PyError> {
        let utcnow = options.utcnow.unwrap_or_else(system_clock);
        let store = StreetSweepStore::new(Arc::clone(&db), Arc::clone(&utcnow))?;
        let clock = options.clock.unwrap_or_else(|| {
            let m = Arc::clone(&manager);
            Arc::new(move || m.monotonic())
        });
        let sleep = options.sleep.unwrap_or_else(|| {
            let m = Arc::clone(&manager);
            Arc::new(move |seconds| m.sleep(seconds))
        });
        let now = options.now.unwrap_or(utcnow);
        let tokens = options.tokens.unwrap_or_else(|| Arc::new(uuid4_hex));
        let coordination =
            StreetSweepCoordination::with_tokens(Arc::clone(&db), Some(Arc::clone(&now)), tokens)?;
        let log = options.log.unwrap_or_else(|| {
            Arc::new(|level: Level, message: &str| {
                eprintln!("{} {LOGGER}: {message}", level.name());
            })
        });
        let started_at = clock();
        let memory = Memory {
            started_at,
            ..Memory::default()
        };
        Ok(Arc::new(StreetSweep {
            manager,
            store,
            coordination,
            db,
            clock,
            sleep,
            now,
            log,
            serial: Mutex::new(()),
            memory: Mutex::new(memory),
            next_runner: AtomicU64::new(1),
        }))
    }

    fn mem(&self) -> MutexGuard<'_, Memory> {
        lock(&self.memory)
    }

    /// `_serialized(operation)`: the decision/mutation order of the original's state lock.
    fn serial<R>(&self, f: impl FnOnce() -> R) -> R {
        let _held = lock(&self.serial);
        f()
    }

    fn now(&self) -> Moment {
        Moment::utc((self.now)())
    }

    fn iso_now(&self) -> String {
        db_rs::port::api::iso((self.now)())
    }

    fn info(&self, level: Level, message: String) {
        (self.log)(level, &message);
    }

    /// Sets or clears the closing flag (`_closing`); the harness ends a runner with it.
    pub(crate) fn set_closing(&self, closing: bool) {
        self.mem().closing = closing;
    }

    /// The sources with a runner (`alive`: only those whose task has not ended), sorted.
    pub(crate) fn runner_sources(&self, alive: bool) -> Vec<String> {
        let memory = self.mem();
        let mut found: Vec<String> = memory
            .runners
            .iter()
            .filter(|(_, (_, task))| !alive || !task.is_finished())
            .map(|(source, _)| source.clone())
            .collect();
        found.sort();
        found
    }

    /// The phases of every source, sorted by source.
    pub(crate) fn phases_by_source(&self) -> Vec<(String, Phases)> {
        let mut found: Vec<(String, Phases)> = self
            .mem()
            .phases
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        found
    }

    // ---------- settings ----------

    /// `min_delay()`.
    pub fn min_delay(&self) -> f64 {
        let s = self.manager.settings();
        pymax(
            s.address_min_delay.unwrap_or(0.5),
            s.street_sweep_min_delay.unwrap_or(2.0),
        )
    }

    /// `default_delay()`.
    pub fn default_delay(&self) -> f64 {
        let default = self.manager.settings().street_sweep_default_delay;
        pymin(MAX_DELAY, pymax(self.min_delay(), default.unwrap_or(10.0)))
    }

    /// `enabled()`.
    pub fn enabled(&self) -> bool {
        self.manager.settings().street_sweep_enabled.unwrap_or(true)
    }

    /// `limits()`.
    pub fn limits(&self) -> PyValue {
        let periods = |all: i64, missing: i64| dict([("all", int(all)), ("missing", int(missing))]);
        dict([
            ("min_delay_seconds", float(self.min_delay())),
            ("max_delay_seconds", float(MAX_DELAY)),
            ("default_delay_seconds", float(self.default_delay())),
            ("min_period_seconds", periods(3600, 0)),
            ("max_period_seconds", int(MAX_PERIOD)),
            ("default_period_seconds", periods(86400, 21600)),
        ])
    }

    fn defaults(&self, mode: &str) -> Defaults {
        Defaults {
            delay_seconds: self.default_delay(),
            period_seconds: default_period(mode),
            use_proxy: false,
        }
    }

    /// `_validated(mode, delay_seconds=, period_seconds=, use_proxy=)`.
    pub fn validated(&self, mode: &str, patch: &Patch) -> Result<Changes, PyError> {
        let mut changes = Changes::new();
        if patch.delay_seconds != PyValue::Null {
            let floor = self.min_delay();
            let bad = || {
                let message = format!(
                    "Пауза між запитами має бути від {} до {} с",
                    number(floor),
                    number(MAX_DELAY)
                );
                PyError::new("ValueError", message)
            };
            let delay = match &patch.delay_seconds {
                PyValue::Float(x) if x.is_finite() => *x,
                PyValue::Int(py_value::PyInt::Small(i)) => {
                    if i.unsigned_abs() > 1 << 53 {
                        return Err(bad());
                    }
                    *i as f64
                }
                PyValue::Int(py_value::PyInt::Big(digits)) => {
                    if digits.parse::<f64>().map_or(true, f64::is_infinite) {
                        let message = "int too large to convert to float";
                        return Err(PyError::new("OverflowError", message));
                    }
                    return Err(bad());
                }
                _ => return Err(bad()),
            };
            if !(floor <= delay && delay <= MAX_DELAY) {
                return Err(bad());
            }
            changes.insert("delay_seconds", float(delay));
        }
        if patch.period_seconds != PyValue::Null {
            let period = match &patch.period_seconds {
                PyValue::Int(py_value::PyInt::Small(p))
                    if (min_period(mode)..=MAX_PERIOD).contains(p) =>
                {
                    *p
                }
                _ => {
                    let message = if mode == "all" {
                        "Період повторної перевірки всіх вулиць — від 1 год до 30 діб"
                    } else {
                        "Період повторного пошуку вулиць без даних — від 0 до 30 діб (0 — один прохід)"
                    };
                    return Err(PyError::new("ValueError", message));
                }
            };
            changes.insert("period_seconds", int(period));
        }
        if patch.use_proxy != PyValue::Null {
            let PyValue::Bool(use_proxy) = patch.use_proxy else {
                let message = "Дозвіл запитів через проксі має бути true або false";
                return Err(PyError::new("ValueError", message));
            };
            changes.insert("use_proxy", PyValue::Bool(use_proxy));
        }
        Ok(changes)
    }

    // ---------- sources ----------

    fn source_of(&self, source_id: &str) -> Option<SweepSource> {
        self.manager
            .sources()
            .into_iter()
            .find(|s| s.id == source_id)
    }

    /// `_source(source_id)`: an unknown source is a `KeyError` (404).
    pub fn source(&self, source_id: &str) -> Result<SweepSource, PyError> {
        self.source_of(source_id)
            .ok_or_else(|| PyError::new("KeyError", text(source_id).repr()))
    }

    fn mode(mode: &str) -> Result<&'static str, PyError> {
        MODES.into_iter().find(|m| *m == mode).ok_or_else(|| {
            PyError::new(
                "ValueError",
                "Невідомий режим обходу: оберіть all або missing",
            )
        })
    }

    fn supported(&self, source: Option<&SweepSource>) -> bool {
        source.is_some_and(|s| self.manager.supported(&s.id))
    }

    fn unsupported(&self, source: Option<&SweepSource>) -> String {
        let reason = source.and_then(|s| self.manager.unsupported_reason(&s.id));
        match reason.filter(|r| !r.is_empty()) {
            Some(reason) => format!("Обхід вулиць недоступний: {reason}"),
            None => UNSUPPORTED.to_string(),
        }
    }

    fn unavailable(&self, source_id: &str, sweep_switch: bool) -> Option<String> {
        let source = self.source_of(source_id);
        if !self.supported(source.as_ref()) {
            return Some(self.unsupported(source.as_ref()));
        }
        if !source.is_some_and(|s| s.enabled) {
            return Some(SOURCE_DISABLED.to_string());
        }
        if sweep_switch && !self.enabled() {
            return Some(SWEEP_DISABLED.to_string());
        }
        None
    }

    /// `_stopping()`: the sweep is closing, or its manager is stopping.
    pub fn stopping(&self) -> bool {
        self.mem().closing || self.manager.stopping()
    }

    // ---------- job state ----------

    /// `_jobs(source_id)`: both jobs, the unsaved ones with their defaults.
    pub fn jobs(&self, source_id: &str) -> Result<IndexMap<&'static str, Job>, PyError> {
        let mut saved = self.store.jobs(source_id)?;
        Ok(MODES
            .into_iter()
            .map(|mode| {
                let job = saved
                    .shift_remove(mode)
                    .unwrap_or_else(|| Job::unsaved(source_id, mode, self.defaults(mode)));
                (mode, job)
            })
            .collect())
    }

    fn update(
        &self,
        source_id: &str,
        mode: &str,
        changes: &Changes,
        generation: Option<i64>,
    ) -> Result<bool, PyError> {
        let defaults = self.defaults(mode);
        self.store
            .update_job(source_id, mode, defaults, changes, generation)
    }

    fn new_pass(&self, job: &Job, now: Moment, bump: bool) -> Result<Changes, PyError> {
        let started = now.iso()?;
        let mut changes = cleared_pass();
        changes.insert("state", text("running"));
        changes.insert("paused_reason", PyValue::Null);
        changes.insert("pass_started_at", text(&started));
        changes.insert("next_pass_at", PyValue::Null);
        if job.pass_started_at.is_some() {
            // An unfinished pass is kept as the previous one.
            let last = progress(job, Some(started), false).map_or(PyValue::Null, |p| p.to_py());
            changes.insert("last_pass_json", last);
        }
        if bump {
            changes.insert("generation", int(job.generation + 1));
        } else if let Some(last) = &job.last_pass {
            let finished = last.get("finished_at").cloned().unwrap_or(PyValue::Null);
            changes.insert("previous_pass_finished_at", finished);
        }
        Ok(changes)
    }

    fn next_pass_at(
        job: &Job,
        mode: &str,
        period: i64,
        now: Moment,
    ) -> Result<Option<String>, PyError> {
        let last = job.last_pass.as_ref();
        let field = |name: &str| last.and_then(|l| l.get(name));
        let finished = parse_value(field("finished_at"))?.unwrap_or(now);
        if mode == "all" {
            let started = parse_value(field("started_at"))?.unwrap_or(finished);
            return Ok(Some(finished.max(started.plus_int(period)?)?.iso()?));
        }
        if period != 0 {
            return Ok(Some(finished.plus_int(period)?.iso()?));
        }
        Ok(None)
    }

    fn settings_changes(
        job: &Job,
        mode: &str,
        changes: &Changes,
        now: Moment,
    ) -> Result<Changes, PyError> {
        let mut result = changes.clone();
        if let (Some(period), "waiting") = (changes.get("period_seconds"), job.state.as_str()) {
            let period = period_of(period);
            match Self::next_pass_at(job, mode, period, now)? {
                None => {
                    // Period 0: a single pass, there is no next one.
                    result.insert("state", text("idle"));
                    result.insert("next_pass_at", PyValue::Null);
                }
                Some(at) => {
                    result.insert("next_pass_at", text(&at));
                }
            }
        }
        Ok(result)
    }

    fn resume_changes(
        job: &Job,
        mode: &str,
        changes: &Changes,
        now: Moment,
    ) -> Result<Changes, PyError> {
        let mut result = changes.clone();
        result.insert("paused_reason", PyValue::Null);
        if job.pass_started_at.is_some() {
            result.insert("state", text("running"));
            return Ok(result);
        }
        let period = changes
            .get("period_seconds")
            .map_or(job.period_seconds, period_of);
        let next_at = if job.last_pass.is_some() || changes.contains_key("period_seconds") {
            // Between passes the next one follows the period in force, also after a PATCH while
            // paused: the schedule of a paused job was not recomputed then.
            Self::next_pass_at(job, mode, period, now)?
        } else {
            job.next_pass_at.clone()
        };
        if next_at.is_none() && mode == "missing" && period == 0 {
            result.insert("state", text("idle"));
            result.insert("next_pass_at", PyValue::Null);
        } else {
            result.insert("state", text("waiting"));
            let at = match next_at.filter(|a| !a.is_empty()) {
                Some(at) => at,
                None => now.iso()?,
            };
            result.insert("next_pass_at", text(&at));
        }
        Ok(result)
    }

    // ---------- admin API ----------

    fn prepare(
        &self,
        source_id: &str,
        mode: &str,
        running: bool,
    ) -> Result<(String, &'static str), PyError> {
        let source = self.source(source_id)?;
        let mode = Self::mode(mode)?;
        if self.stopping() {
            return Err(PyError::new("SweepStopping", STOPPING));
        }
        let reason = if running {
            self.unavailable(&source.id, true)
        } else if self.supported(Some(&source)) {
            None
        } else {
            Some(self.unsupported(Some(&source)))
        };
        if let Some(reason) = reason {
            return Err(PyError::new("SweepUnavailable", reason));
        }
        Ok((source.id, mode))
    }

    /// `start(source_id, mode, ..., restart=)`: idle - a new pass; paused - resume; running or
    /// waiting - settings only; restart - a pass from the beginning.
    pub async fn start(
        self: &Arc<Self>,
        source_id: &str,
        mode: &str,
        patch: &Patch,
        restart: &PyValue,
    ) -> Result<PyValue, PyError> {
        let (source_id, mode) = self.prepare(source_id, mode, true)?;
        let PyValue::Bool(restart) = *restart else {
            return Err(PyError::new(
                "ValueError",
                "restart має бути true або false",
            ));
        };
        let changes = self.validated(mode, patch)?;
        self.serial(|| self.start_job(&source_id, mode, &changes, restart))?;
        self.mem().startup_bypass.insert(source_id.clone());
        self.wake_runner(&source_id).await?;
        self.serial(|| self.source_status(&source_id))
    }

    /// `_start_job` (`restart`: a new pass whatever the state) and `_resume_job` (`false`).
    fn start_job(
        &self,
        source_id: &str,
        mode: &str,
        changes: &Changes,
        restart: bool,
    ) -> Result<(), PyError> {
        self.prepare(source_id, mode, true)?;
        let job = self
            .jobs(source_id)?
            .shift_remove(mode)
            .unwrap_or_else(|| Job::unsaved(source_id, mode, self.defaults(mode)));
        let now = self.now();
        if restart || job.state == "idle" {
            self.acknowledge_failures(source_id)?;
            let mut all = changes.clone();
            all.extend(self.new_pass(&job, now, true)?);
            self.update(source_id, mode, &all, None)?;
        } else if job.state == "paused" {
            self.acknowledge_failures(source_id)?;
            self.update(
                source_id,
                mode,
                &Self::resume_changes(&job, mode, changes, now)?,
                None,
            )?;
        } else {
            self.update(
                source_id,
                mode,
                &Self::settings_changes(&job, mode, changes, now)?,
                None,
            )?;
        }
        // Keep the one-shot authorization in this serialized unit, before a yield could let
        // the primary finish its pass and become idle.
        if source_id == KYIV {
            self.manager.group_capture_controls();
        }
        Ok(())
    }

    /// `resume(source_id, mode, ...)`: paused - continue from the cursor; running or waiting -
    /// settings only; idle - a new pass.
    pub async fn resume(
        self: &Arc<Self>,
        source_id: &str,
        mode: &str,
        patch: &Patch,
    ) -> Result<PyValue, PyError> {
        let (source_id, mode) = self.prepare(source_id, mode, true)?;
        let changes = self.validated(mode, patch)?;
        self.serial(|| self.start_job(&source_id, mode, &changes, false))?;
        self.mem().startup_bypass.insert(source_id.clone());
        self.wake_runner(&source_id).await?;
        self.serial(|| self.source_status(&source_id))
    }

    /// `refresh_catalog(source_id)`: the background collection of a regional catalogue.
    pub async fn refresh_catalog(self: &Arc<Self>, source_id: &str) -> Result<PyValue, PyError> {
        let source = self.source(source_id)?;
        if self.stopping() {
            return Err(PyError::new("SweepStopping", STOPPING));
        }
        if !self.supported(Some(&source)) {
            return Err(PyError::new(
                "SweepUnavailable",
                self.unsupported(Some(&source)),
            ));
        }
        if !source.enabled {
            return Err(PyError::new("SweepUnavailable", SOURCE_DISABLED));
        }
        if !self.manager.regional(&source.id) {
            let message = "Довідник джерел ДТЕК оновлює регіональний збирач графіків";
            return Err(PyError::new("SweepUnavailable", message));
        }
        self.manager.request_catalog(&source.id)?;
        self.serial(|| self.source_status(&source.id))
    }

    fn acknowledge_failures(&self, source_id: &str) -> Result<(), PyError> {
        if self.store.health(source_id)?.consecutive_failures >= AUTO_PAUSE_AFTER {
            // The operator started the sweep after the automatic pause: the count of failures
            // in a row starts again; the slowdown and the back-off after a protection page stay.
            self.store
                .update_health(source_id, |h| h.consecutive_failures = 0)?;
        }
        Ok(())
    }

    /// `pause(source_id, mode)`: the current street finishes; the cursor and counters stay.
    pub async fn pause(self: &Arc<Self>, source_id: &str, mode: &str) -> Result<PyValue, PyError> {
        let (source_id, mode) = self.prepare(source_id, mode, false)?;
        if self.serial(|| self.pause_job(&source_id, mode))? {
            self.wake_runner(&source_id).await?;
        }
        self.serial(|| self.source_status(&source_id))
    }

    fn pause_job(&self, source_id: &str, mode: &str) -> Result<bool, PyError> {
        self.prepare(source_id, mode, false)?;
        let jobs = self.jobs(source_id)?;
        let job = &jobs[mode];
        let companion = source_id == KYIV && self.manager.group_controls_mode(mode);
        let state = job.state.as_str();
        if matches!(state, "running" | "waiting")
            || (state == "paused" && job.paused_reason.as_deref() != Some("operator"))
            || (state == "idle" && companion)
        {
            let changes = Changes::from([
                ("state", text("paused")),
                ("paused_reason", text("operator")),
            ]);
            self.update(source_id, mode, &changes, None)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// `stop(source_id, mode)`: to idle; the cursor is reset, an unfinished pass becomes the
    /// previous one.
    pub async fn stop(self: &Arc<Self>, source_id: &str, mode: &str) -> Result<PyValue, PyError> {
        let (source_id, mode) = self.prepare(source_id, mode, false)?;
        if self.serial(|| self.stop_job(&source_id, mode))? {
            self.wake_runner(&source_id).await?;
        }
        self.serial(|| self.source_status(&source_id))
    }

    fn stop_job(&self, source_id: &str, mode: &str) -> Result<bool, PyError> {
        self.prepare(source_id, mode, false)?;
        let jobs = self.jobs(source_id)?;
        let job = &jobs[mode];
        let companion = source_id == KYIV && self.manager.group_controls_mode(mode);
        if job.state != "idle" || companion {
            let mut changes = cleared_pass();
            changes.insert("state", text("idle"));
            changes.insert("paused_reason", PyValue::Null);
            changes.insert("next_pass_at", PyValue::Null);
            changes.insert("generation", int(job.generation + 1));
            if job.pass_started_at.is_some() {
                let last = progress(job, Some(self.iso_now()), false);
                changes.insert("last_pass_json", last.map_or(PyValue::Null, |p| p.to_py()));
            }
            self.update(source_id, mode, &changes, None)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// `update(source_id, mode, ...)`: settings change live; the current wait is recomputed.
    pub async fn update_settings(
        self: &Arc<Self>,
        source_id: &str,
        mode: &str,
        patch: &Patch,
    ) -> Result<PyValue, PyError> {
        let (source_id, mode) = self.prepare(source_id, mode, true)?;
        let changes = self.validated(mode, patch)?;
        if changes.is_empty() {
            let message = "Вкажіть паузу, період або дозвіл запитів через проксі";
            return Err(PyError::new("ValueError", message));
        }
        self.serial(|| -> Result<(), PyError> {
            self.prepare(&source_id, mode, true)?;
            let jobs = self.jobs(&source_id)?;
            let changes = Self::settings_changes(&jobs[mode], mode, &changes, self.now())?;
            self.update(&source_id, mode, &changes, None).map(drop)
        })?;
        self.wake_runner(&source_id).await?;
        self.serial(|| self.source_status(&source_id))
    }

    // ---------- status for the admin page ----------

    /// `overview()`.
    pub fn overview(&self) -> Result<PyValue, PyError> {
        let mut sources = self.manager.sources();
        // DTEK first, then other providers with address lookup, those without it last.
        sources.sort_by_key(|s| (s.adapter != "dtek", !self.supported(Some(s))));
        let mut statuses = Vec::new();
        for source in &sources {
            statuses.push(self.source_status(&source.id)?);
        }
        Ok(dict([
            ("server_time", text(&self.iso_now())),
            ("enabled", PyValue::Bool(self.enabled())),
            ("limits", self.limits()),
            ("sources", PyValue::List(statuses)),
        ]))
    }

    /// `source_status(source_id)`.
    pub fn source_status(&self, source_id: &str) -> Result<PyValue, PyError> {
        let source = self.source(source_id)?;
        let source_id = source.id.as_str();
        let supported = self.supported(Some(&source));
        let reason = self.unavailable(source_id, true);
        let now = self.now();
        let health = self.store.health(source_id)?;
        let jobs = self.jobs(source_id)?;
        let pause = if supported {
            self.manager.provider_pause(source_id)
        } else {
            ProviderPause::none()
        };
        let backoff = seconds_until(health.backoff_until.as_deref(), now)?;
        let provider_wait = pymax(pause.paused_for_seconds, backoff);
        let mut statuses = IndexMap::new();
        let mut rate = 0.0;
        for mode in MODES {
            let (status, running, effective) =
                self.job_status(source_id, &jobs[mode], &health, provider_wait, now)?;
            if running {
                // The rate uses the rounded effective delay the status shows.
                rate += 3600.0 / (round(effective, 3) + health.avg_request_seconds.unwrap_or(0.0));
            }
            statuses.insert(mode.to_string(), status);
        }
        let catalog = if supported {
            self.coverage(source_id)?.unwrap_or(PyValue::Null)
        } else {
            PyValue::Null
        };
        let collection = if supported {
            self.manager
                .catalog_collection(source_id)
                .unwrap_or(PyValue::Null)
        } else {
            PyValue::Null
        };
        let mut provider = pause.items();
        let state: [(&str, PyValue); 4] = [
            ("slowdown", float(health.slowdown)),
            ("consecutive_failures", int(health.consecutive_failures)),
            (
                "backoff_until",
                opt_text(health.backoff_until.as_deref().filter(|_| backoff > 0.0)),
            ),
            (
                "using_proxy",
                PyValue::Bool(self.manager.using_proxy(source_id)),
            ),
        ];
        provider.extend(state.into_iter().map(|(k, v)| (k.to_string(), v)));
        let group = if source_id == KYIV {
            self.manager.group_status()
        } else {
            PyValue::Null
        };
        Ok(dict([
            ("source_id", text(source_id)),
            ("name", text(&source.name)),
            ("region", text(&source.region)),
            ("enabled", PyValue::Bool(source.enabled)),
            ("supported", PyValue::Bool(supported)),
            ("available", PyValue::Bool(reason.is_none())),
            ("unavailable_reason", opt_text(reason.as_deref())),
            ("catalog", catalog),
            ("catalog_collection", collection),
            ("provider_state", PyValue::Dict(provider)),
            ("requests_per_hour", float(round(rate, 1))),
            ("jobs", PyValue::Dict(statuses)),
            ("group_sweep", group),
        ]))
    }

    fn effective_delay(&self, job: &Job, health: &Health) -> f64 {
        pymax(self.min_delay(), job.delay_seconds * health.slowdown)
    }

    /// `_due(...)`: the monotonic time from which the job may send its next request.
    fn due(&self, source_id: &str, mode: &str, job: &Job, health: &Health) -> f64 {
        let (last, source_last) = {
            let memory = self.mem();
            let key = (source_id.to_string(), mode.to_string());
            (
                memory.finished.get(&key).copied(),
                memory.source_finished.get(source_id).copied(),
            )
        };
        let mut due = last.map_or(f64::NEG_INFINITY, |l| l + self.effective_delay(job, health));
        if let Some(source_last) = source_last {
            // Two jobs of a source never send their requests right after each other.
            due = pymax(due, source_last + self.min_delay());
        }
        due
    }

    /// `_job_status(...)`, with whether it runs and its effective delay.
    fn job_status(
        &self,
        source_id: &str,
        job: &Job,
        health: &Health,
        provider_wait: f64,
        now: Moment,
    ) -> Result<(PyValue, bool, f64), PyError> {
        let (mode, state) = (job.mode.as_str(), job.state.as_str());
        let effective = self.effective_delay(job, health);
        let progress = progress(job, None, false);
        let (current, phase) = {
            let memory = self.mem();
            let current = memory
                .current
                .get(source_id)
                .filter(|c| c.mode == mode)
                .cloned();
            let phase = memory
                .phases
                .get(source_id)
                .and_then(|p| p.get(mode))
                .cloned();
            (current, phase)
        };
        let (mut eta, mut finish, mut next_request) = (PyValue::Null, PyValue::Null, PyValue::Null);
        if state == "running" {
            if let (Some(p), Some(_)) = (&progress, job.catalog_revision) {
                let remaining = (p.total - p.done).max(0) as f64;
                let seconds = round(
                    remaining * (effective + health.avg_request_seconds.unwrap_or(0.0))
                        + provider_wait,
                    1,
                );
                eta = float(seconds);
                finish = text(&now.plus(seconds)?.iso()?);
            }
            if current.is_none() {
                let due = self.due(source_id, mode, job, health) - (self.clock)();
                let wait = pymax(pymax(0.0, due), provider_wait);
                next_request = text(&now.plus(wait)?.iso()?);
            }
        }
        let errors: Vec<PyValue> = job
            .recent_errors
            .iter()
            .filter(|e| matches!(e, PyValue::Dict(_)))
            .take(RECENT_ERRORS)
            .cloned()
            .collect();
        let current = current.map_or(PyValue::Null, |c| {
            dict([
                ("settlement", text(&c.settlement)),
                ("street", text(&c.street)),
                ("started_at", text(&c.started_at)),
            ])
        });
        let t = &job.totals;
        let status = dict([
            ("mode", text(mode)),
            ("state", text(state)),
            (
                "paused_reason",
                opt_text(job.paused_reason.as_deref().filter(|_| state == "paused")),
            ),
            (
                "phase",
                opt_text(phase.as_deref().filter(|_| state == "running")),
            ),
            (
                "settings",
                dict([
                    ("delay_seconds", float(job.delay_seconds)),
                    ("period_seconds", int(job.period_seconds)),
                    ("use_proxy", PyValue::Bool(job.use_proxy)),
                ]),
            ),
            ("effective_delay_seconds", float(round(effective, 3))),
            ("progress", progress.map_or(PyValue::Null, |p| p.to_py())),
            ("last_pass", job.last_pass.clone().unwrap_or(PyValue::Null)),
            ("current", current),
            ("eta_seconds", eta),
            ("estimated_finish_at", finish),
            ("next_request_at", next_request),
            (
                "next_pass_at",
                opt_text(job.next_pass_at.as_deref().filter(|_| state == "waiting")),
            ),
            (
                "last_error",
                errors.first().cloned().unwrap_or(PyValue::Null),
            ),
            ("recent_errors", PyValue::List(errors)),
            (
                "totals",
                dict([
                    ("requests", int(t[0])),
                    ("ok", int(t[1])),
                    ("errors", int(t[2])),
                    ("houses", int(t[3])),
                    ("new_houses", int(t[4])),
                ]),
            ),
            (
                "updated_at",
                opt_text(job.updated_at.as_deref().filter(|u| !u.is_empty())),
            ),
        ]);
        Ok((status, state == "running", effective))
    }

    // ---------- the catalogue and street eligibility ----------

    /// `_catalog(source_id)`: sorted catalogue keys cached per revision.
    fn catalog(&self, source_id: &str) -> Result<Option<Arc<Catalog>>, PyError> {
        let Some(membership) = self.manager.catalog_membership(source_id)? else {
            self.mem().catalogs.remove(source_id);
            return Ok(None);
        };
        let mut memory = self.mem();
        if let Some(cached) = memory.catalogs.get(source_id)
            && cached.revision == membership.revision
        {
            return Ok(Some(Arc::clone(cached)));
        }
        // The order of Python tuples is SQLite's BINARY order (UTF-8 bytes).
        let keys = membership.keys.map(|mut keys| {
            keys.sort();
            keys.dedup();
            Arc::new(keys)
        });
        let cached = Arc::new(Catalog {
            revision: membership.revision,
            keys,
        });
        memory
            .catalogs
            .insert(source_id.to_string(), Arc::clone(&cached));
        Ok(Some(cached))
    }

    fn watches_known(conn: &rusqlite::Connection) -> Result<bool, PyError> {
        let (_, found) = rows(conn, sql::WATCHES_KNOWN, &PyValue::List(Vec::new()))?;
        Ok(!found.is_empty())
    }

    fn eligible_where(conn: &rusqlite::Connection, mode: &str) -> Result<String, PyError> {
        Ok(sql::eligible_where(Self::watches_known(conn)?, mode))
    }

    /// `_params(source_id, job, now)` (the Kyiv group sweep reads a pass's receipt bound with it).
    pub fn params(
        source_id: &str,
        job: &Job,
        now: Moment,
    ) -> Result<IndexMap<String, PyValue>, PyError> {
        let started = parse(job.pass_started_at.as_deref()).unwrap_or(now);
        let window = pymin(job.period_seconds as f64 / 4.0, FRESH_WINDOW_MAX);
        let mut fresh = started.minus(window)?;
        let previous = parse(job.previous_pass_finished_at.as_deref());
        let mut receipt_after = started;
        if let Some(previous) = previous {
            // A pass longer than its period, and the next one started at once: the streets of
            // the end of the previous pass are not fresh, each is checked again. The time is
            // stored to the second, so the bound is the second after the end of that pass.
            let after = previous.min(started)?.plus_int(1)?;
            fresh = fresh.max(after)?;
            receipt_after = started.max(after)?;
        }
        Ok(items([
            ("source", text(source_id)),
            ("now", text(&now.iso()?)),
            ("fresh", text(&fresh.iso()?)),
            ("sweep_mode", text(&job.mode)),
            ("sweep_generation", int(job.generation)),
            ("sweep_pass", opt_text(job.pass_started_at.as_deref())),
            ("receipt_after", text(&receipt_after.iso()?)),
        ]))
    }

    fn with_keys(params: &IndexMap<String, PyValue>, keys: &[(String, String)]) -> PyValue {
        let pairs: Vec<[&str; 2]> = keys.iter().map(|(a, b)| [a.as_str(), b.as_str()]).collect();
        let mut all = params.clone();
        let json = serde_json::to_string(&pairs).unwrap_or_default();
        all.insert("keys".into(), PyValue::Str(json));
        PyValue::Dict(all)
    }

    /// `proxy_task()`: claims a concrete Kyiv street from the tail of an active primary pass.
    /// The primary continues from its cursor; claims never make a street ineligible, only
    /// successful receipts of the pass do.
    pub fn proxy_task(&self) -> Result<Option<ProxyTask>, PyError> {
        if self.stopping() || !self.enabled() {
            return Ok(None);
        }
        let Some(source) = self.source_of(KYIV) else {
            return Ok(None);
        };
        if !source.enabled || source.adapter != "dtek" {
            return Ok(None);
        }
        let catalog = self.catalog(KYIV)?;
        let Some(keys) = catalog.as_ref().and_then(|c| c.keys.clone()) else {
            return Ok(None);
        };
        let current = self.mem().current.get(KYIV).cloned();
        let current_key = current.map(|c| (c.settlement, c.street));
        let jobs = self.jobs(KYIV)?;
        let mut modes = MODES;
        modes.sort_by_key(|m| mode_priority(m));
        for mode in modes {
            let job = &jobs[mode];
            let active = job.state == "running"
                || (job.state == "paused"
                    && job.paused_reason.as_deref() == Some("provider_failures"));
            let Some(pass_started_at) = job.pass_started_at.as_deref().filter(|_| active) else {
                continue;
            };
            let params = Self::params(KYIV, job, self.now())?;
            let start = start_index(job, &keys);
            let mut end = keys.len();
            while end > start {
                let offset = start.max(end.saturating_sub(SCAN_CHUNK));
                let chunk = &keys[offset..end];
                let found = self.db.read(|conn| {
                    let query = sql::proxy_candidates(&Self::eligible_where(conn, mode)?);
                    rows(conn, &query, &Self::with_keys(&params, chunk))
                })?;
                let candidates = found.1.iter().filter_map(|row| match row.first() {
                    Some(Value::Integer(i)) => usize::try_from(*i).ok().and_then(|i| chunk.get(i)),
                    _ => None,
                });
                for (settlement, street) in candidates {
                    if current_key.as_ref() == Some(&(settlement.clone(), street.clone()))
                        || !KYIV_SETTLEMENTS.contains(&settlement.as_str())
                        || self.manager.active_street(KYIV, settlement, street)
                    {
                        continue;
                    }
                    let receipt_after = params.get("receipt_after").and_then(|v| match v {
                        PyValue::Str(s) => Some(s.as_str()),
                        _ => None,
                    });
                    let assignment = Assignment {
                        provider: "proxy",
                        mode,
                        generation: job.generation,
                        pass_started_at,
                        lease_seconds: LEASE_SECONDS,
                        valid_after: receipt_after,
                    };
                    if let Claim::Claimed(token) =
                        self.coordination
                            .claim(KYIV, settlement, street, &assignment)?
                    {
                        return Ok(Some(ProxyTask {
                            mode: mode.to_string(),
                            generation: job.generation,
                            pass_started_at: pass_started_at.to_string(),
                            settlement: settlement.clone(),
                            street: street.clone(),
                            token,
                        }));
                    }
                }
                end = offset;
            }
        }
        Ok(None)
    }

    /// `_next_key(...)`: the first eligible key after the cursor within a bounded scan, and
    /// the end of the scan.
    fn next_key(
        &self,
        source_id: &str,
        job: &Job,
        keys: &[(String, String)],
        now: Moment,
    ) -> Result<(Option<(String, String)>, usize), PyError> {
        let start = start_index(job, keys);
        let end = keys.len().min(start + SCAN_LIMIT);
        let params = Self::params(source_id, job, now)?;
        self.db.read(|conn| {
            let query = format!(
                "{} SELECT c.idx {} {} ORDER BY c.idx LIMIT 1",
                sql::CATALOG,
                sql::STREET_JOINS,
                Self::eligible_where(conn, &job.mode)?
            );
            let mut offset = start;
            while offset < end {
                let chunk = &keys[offset..(offset + SCAN_CHUNK).min(end)];
                let (_, found) = rows(conn, &query, &Self::with_keys(&params, chunk))?;
                if let Some(Value::Integer(i)) = found.first().and_then(|r| r.first())
                    && let Some(key) = usize::try_from(*i).ok().and_then(|i| chunk.get(i))
                {
                    return Ok((Some(key.clone()), end));
                }
                offset += SCAN_CHUNK;
            }
            Ok((None, end))
        })
    }

    fn still_eligible(
        &self,
        source_id: &str,
        job: &Job,
        key: &(String, String),
    ) -> Result<bool, PyError> {
        let params = Self::params(source_id, job, self.now())?;
        self.db.read(|conn| {
            let query = format!(
                "{} SELECT 1 {} {} LIMIT 1",
                sql::CATALOG,
                sql::STREET_JOINS,
                Self::eligible_where(conn, &job.mode)?
            );
            let (_, found) = rows(
                conn,
                &query,
                &Self::with_keys(&params, std::slice::from_ref(key)),
            )?;
            Ok(!found.is_empty())
        })
    }

    /// `_remaining(...)`: eligible keys after the cursor, counted in bounded chunks.
    fn remaining(
        &self,
        source_id: &str,
        job: &Job,
        keys: &[(String, String)],
        now: Moment,
    ) -> Result<i64, PyError> {
        let params = Self::params(source_id, job, now)?;
        let mut total = 0;
        let mut offset = start_index(job, keys);
        while offset < keys.len() {
            let chunk = &keys[offset..(offset + COUNT_CHUNK).min(keys.len())];
            total += self.db.read(|conn| {
                let query = format!(
                    "{} SELECT COUNT(*) {} {}",
                    sql::CATALOG,
                    sql::STREET_JOINS,
                    Self::eligible_where(conn, &job.mode)?
                );
                let (_, found) = rows(conn, &query, &Self::with_keys(&params, chunk))?;
                Ok(match found.first().and_then(|r| r.first()) {
                    Some(Value::Integer(n)) => *n,
                    _ => 0,
                })
            })?;
            offset += COUNT_CHUNK;
        }
        Ok(total)
    }

    /// `_coverage(source_id)`: catalogue coverage counters, recomputed at most once per
    /// `COUNTERS_TTL` or on a new revision.
    fn coverage(&self, source_id: &str) -> Result<Option<PyValue>, PyError> {
        let catalog = self.catalog(source_id)?;
        let Some((revision, keys)) = catalog.and_then(|c| c.keys.clone().map(|k| (c.revision, k)))
        else {
            return Ok(None);
        };
        if let Some((cached_revision, at, value)) = self.mem().counters.get(source_id)
            && *cached_revision == revision
            && (self.clock)() - at < COUNTERS_TTL
        {
            return Ok(Some(value.clone()));
        }
        let (covered, houses) = self.db.read(|conn| {
            let covered = sql::covered(Self::watches_known(conn)?);
            let query = "SELECT COUNT(*) FROM address_building_heads WHERE source_id=?";
            let (_, found) = rows(conn, query, &PyValue::List(vec![text(source_id)]))?;
            let houses = match found.first().and_then(|r| r.first()) {
                Some(Value::Integer(n)) => *n,
                _ => 0,
            };
            Ok((covered, houses))
        })?;
        let query = sql::coverage(&covered);
        let mut params = IndexMap::new();
        params.insert("source".to_string(), text(source_id));
        params.insert("now".to_string(), text(&self.iso_now()));
        let mut counts = [0i64; 4];
        let mut offset = 0;
        while offset < keys.len() {
            let chunk = &keys[offset..(offset + COUNT_CHUNK).min(keys.len())];
            let (_, found) = self
                .db
                .read(|conn| rows(conn, &query, &Self::with_keys(&params, chunk)))?;
            if let Some(row) = found.first() {
                for (count, cell) in counts.iter_mut().zip(row) {
                    if let Value::Integer(n) = cell {
                        *count += n;
                    }
                }
            }
            offset += COUNT_CHUNK;
        }
        let [total, with_data, never, covered_count] = counts;
        let value = dict([
            ("revision", revision.map_or(PyValue::Null, int)),
            ("streets_total", int(total)),
            ("streets_with_data", int(with_data)),
            ("streets_without_data", int(total - with_data)),
            ("never_attempted", int(never)),
            ("failed_without_data", int(total - with_data - never)),
            ("covered_streets", int(covered_count)),
            ("houses_known", int(houses)),
            ("counted_at", text(&self.iso_now())),
        ]);
        let at = (self.clock)();
        self.mem()
            .counters
            .insert(source_id.to_string(), (revision, at, value.clone()));
        Ok(Some(value))
    }

    // ---------- background work ----------

    async fn wake_runner(self: &Arc<Self>, source_id: &str) -> Result<(), PyError> {
        if source_id == KYIV {
            self.manager.group_wake().await;
        }
        let event = Arc::clone(
            self.mem()
                .wake
                .entry(source_id.to_string())
                .or_insert_with(Event::new),
        );
        event.set();
        let jobs = self.serial(|| self.jobs(source_id))?;
        if jobs
            .values()
            .any(|j| matches!(j.state.as_str(), "running" | "waiting"))
        {
            self.ensure_runner(source_id);
        }
        Ok(())
    }

    fn ensure_runner(self: &Arc<Self>, source_id: &str) {
        let enabled = self.enabled();
        let mut memory = self.mem();
        if !memory.started || memory.closing || !enabled {
            return;
        }
        memory.woken.insert(source_id.to_string());
        if memory
            .runners
            .get(source_id)
            .is_none_or(|(_, task)| task.is_finished())
        {
            memory.woken.remove(source_id);
            let token = self.next_runner.fetch_add(1, Ordering::SeqCst);
            let sweep = Arc::clone(self);
            let id = source_id.to_string();
            let task = tokio::spawn(async move {
                // An error of the start-up reads ends the runner, as an unretrieved task error.
                if let Err(e) = sweep.run(&id, Some(token)).await {
                    sweep.info(
                        Level::Error,
                        format!(
                            "[{id}] Обхід вулиць зупинено через помилку запуску ({}: {})",
                            e.class, e.message
                        ),
                    );
                }
            });
            memory.runners.insert(source_id.to_string(), (token, task));
        }
    }

    /// `launch()`: service start; resumes the saved jobs. Nothing runs until an operator has
    /// started a job.
    pub async fn launch(self: &Arc<Self>) -> Result<(), PyError> {
        {
            let started_at = (self.clock)();
            let mut memory = self.mem();
            memory.closing = false;
            memory.started = true;
            memory.started_at = started_at;
        }
        if !self.enabled() {
            self.manager.group_launch().await;
            return Ok(());
        }
        for source_id in self.serial(|| self.launch_jobs())? {
            self.ensure_runner(&source_id);
        }
        self.manager.group_launch().await;
        Ok(())
    }

    fn launch_jobs(&self) -> Result<Vec<String>, PyError> {
        let known = |id: &str| self.source_of(id).is_some();
        for source_id in self.store.paused_sources("source_disabled")? {
            if known(&source_id) && self.unavailable(&source_id, true).is_none() {
                // The source is enabled in the configuration again: its jobs continue.
                let now = self.now();
                for (mode, job) in self.jobs(&source_id)? {
                    if job.state == "paused"
                        && job.paused_reason.as_deref() == Some("source_disabled")
                    {
                        let changes = Self::resume_changes(&job, mode, &Changes::new(), now)?;
                        self.update(&source_id, mode, &changes, None)?;
                    }
                }
            }
        }
        Ok(self
            .store
            .active_sources()?
            .into_iter()
            .filter(|id| known(id))
            .collect())
    }

    /// `shutdown()`: service stop; cancels the runners and a request in flight. The saved
    /// states resume after a restart.
    pub async fn shutdown(&self) {
        {
            let mut memory = self.mem();
            memory.closing = true;
            memory.started = false;
        }
        self.manager.group_shutdown().await;
        let tasks: Vec<JoinHandle<()>> = {
            let mut memory = self.mem();
            for event in memory.wake.values() {
                event.set();
            }
            memory.runners.drain().map(|(_, (_, task))| task).collect()
        };
        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            let _ = task.await;
        }
        let mut memory = self.mem();
        memory.runners.clear();
        memory.current.clear();
        memory.phases.clear();
        memory.proxy_waits.clear();
        memory.woken.clear();
        // Events belong to an event loop in the original; they are made anew after a launch.
        memory.wake.clear();
    }

    /// `_wait(source_id, seconds)`: sleeps up to `seconds`; an operator change wakes at once.
    async fn wait(&self, source_id: &str, seconds: f64) {
        let wake = Arc::clone(
            self.mem()
                .wake
                .entry(source_id.to_string())
                .or_insert_with(Event::new),
        );
        if wake.is_set() {
            wake.clear();
            return;
        }
        let sleeper = (self.sleep)(pymin(pymax(seconds, 0.0), MAX_WAIT));
        tokio::select! {
            biased;
            () = sleeper => {}
            () = wake.wait() => {}
        }
        wake.clear();
    }

    fn set_phase(&self, source_id: &str, phase: &str) -> Result<(), PyError> {
        let jobs = self.serial(|| self.jobs(source_id))?;
        let phases = MODES
            .into_iter()
            .filter(|m| jobs[*m].state == "running")
            .map(|m| (m.to_string(), phase.to_string()))
            .collect();
        self.mem().phases.insert(source_id.to_string(), phases);
        Ok(())
    }

    async fn startup(&self, source_id: &str) -> Result<(), PyError> {
        // First the integration projection from the cache, then the delay after the start.
        while !self.mem().closing && self.manager.backfill_pending() {
            self.set_phase(source_id, "starting")?;
            self.wait(source_id, 1.0).await;
        }
        let delay = self
            .manager
            .settings()
            .street_sweep_startup_delay
            .unwrap_or(0.0);
        loop {
            let started_at = {
                let memory = self.mem();
                if memory.closing || memory.startup_bypass.contains(source_id) {
                    break;
                }
                memory.started_at
            };
            let remaining = started_at + delay - (self.clock)();
            if remaining <= 0.0 {
                break;
            }
            self.set_phase(source_id, "starting")?;
            self.wait(source_id, remaining).await;
        }
        Ok(())
    }

    /// `_run(source_id)`: the runner loop of a source (`token`: its entry in the runners, or
    /// `None` when not started by [`StreetSweep::launch`] or a wake-up).
    pub async fn run(self: &Arc<Self>, source_id: &str, token: Option<u64>) -> Result<(), PyError> {
        let mut guard = RunGuard {
            sweep: self,
            source_id,
            token,
            done: false,
        };
        self.startup(source_id).await?;
        while !self.mem().closing {
            self.mem().woken.remove(source_id);
            let decision = match self.step(source_id).await {
                Ok(decision) => decision,
                Err(_) => {
                    let message = format!(
                        "[{source_id}] Обхід вулиць: непередбачена помилка; повтор через {ERROR_WAIT:.0} с"
                    );
                    self.info(Level::Error, message);
                    Some(Decision::Wait {
                        seconds: ERROR_WAIT,
                        phases: Phases::new(),
                    })
                }
            };
            let Some(decision) = decision else {
                let mut memory = self.mem();
                if memory.woken.remove(source_id) && !memory.closing {
                    continue;
                }
                let active = match token {
                    Some(tok) => memory.runners.get(source_id).map(|(t, _)| *t) == Some(tok),
                    None => true,
                };
                if active {
                    if token.is_some() {
                        memory.runners.remove(source_id);
                    }
                    memory.current.remove(source_id);
                    memory.phases.remove(source_id);
                }
                guard.done = true;
                break;
            };
            if decision.seconds() > 0.0 {
                self.wait(source_id, decision.seconds()).await;
            } else {
                tokio::task::yield_now().await;
            }
        }
        Ok(())
    }

    fn waiting(&self, source_id: &str, phases: Phases, seconds: f64) -> Decision {
        self.mem()
            .phases
            .insert(source_id.to_string(), phases.clone());
        Decision::Wait {
            seconds: pymax(0.0, seconds),
            phases,
        }
    }

    fn pause_jobs(&self, source_id: &str, modes: &[&str], reason: &str) -> Result<(), PyError> {
        for mode in modes {
            let changes =
                Changes::from([("state", text("paused")), ("paused_reason", text(reason))]);
            self.update(source_id, mode, &changes, None)?;
        }
        self.mem().phases.remove(source_id);
        Ok(())
    }

    /// `step(source_id)`: one saved scheduling action, then its provider request (outside the
    /// state lock).
    pub async fn step(self: &Arc<Self>, source_id: &str) -> Result<Option<Decision>, PyError> {
        match self.serial(|| self.decision(source_id))? {
            Next::Done(decision) => Ok(decision),
            Next::Request(scheduled) => self
                .request(source_id, *scheduled)
                .await
                .map(Some)
                .or_else(|e| match e {
                    RequestError::Py(e) => Err(e),
                    RequestError::Stopping => Ok(None),
                }),
        }
    }

    fn decision(&self, source_id: &str) -> Result<Next, PyError> {
        if self.mem().closing {
            return Ok(Next::Done(None));
        }
        let jobs = self.jobs(source_id)?;
        let active: Vec<&str> = MODES
            .into_iter()
            .filter(|m| matches!(jobs[*m].state.as_str(), "running" | "waiting"))
            .collect();
        if active.is_empty() {
            let mut memory = self.mem();
            memory.phases.remove(source_id);
            memory.proxy_waits.remove(source_id);
            return Ok(Next::Done(None));
        }
        if let Some(reason) = self.unavailable(source_id, false) {
            self.pause_jobs(source_id, &active, "source_disabled")?;
            self.info(
                Level::Warning,
                format!("[{source_id}] Обхід вулиць призупинено: {reason}"),
            );
            return Ok(Next::Done(None));
        }
        let now = self.now();
        for mode in &active {
            let job = &jobs[*mode];
            if job.state == "waiting" && seconds_until(job.next_pass_at.as_deref(), now)? <= 0.0 {
                let changes = self.new_pass(job, now, false)?;
                self.update(source_id, mode, &changes, Some(job.generation))?;
                self.info(
                    Level::Info,
                    format!("[{source_id}] Обхід вулиць ({mode}): новий прохід"),
                );
                return Ok(Next::Done(Some(Decision::PassStarted {
                    mode: mode.to_string(),
                })));
            }
        }
        let running: Vec<&str> = active
            .iter()
            .copied()
            .filter(|m| jobs[*m].state == "running")
            .collect();
        if running.is_empty() {
            self.mem().proxy_waits.remove(source_id);
            let mut wait: Option<f64> = None;
            for mode in &active {
                let s = seconds_until(jobs[*mode].next_pass_at.as_deref(), now)?;
                wait = Some(wait.map_or(s, |w| pymin(w, s)));
            }
            return Ok(Next::Done(Some(self.waiting(
                source_id,
                Phases::new(),
                wait.unwrap_or(0.0),
            ))));
        }
        let health = self.store.health(source_id)?;
        let paused_for = self.manager.paused_for(source_id);
        let backoff = seconds_until(health.backoff_until.as_deref(), now)?;
        if paused_for > 0.0 || backoff > 0.0 {
            let phase = if paused_for >= backoff {
                "provider_paused"
            } else {
                "backoff"
            };
            let phases = running
                .iter()
                .map(|m| (m.to_string(), phase.to_string()))
                .collect();
            let seconds = pymin(pymax(paused_for, backoff), RECHECK_INTERVAL);
            return Ok(Next::Done(Some(self.waiting(source_id, phases, seconds))));
        }
        let catalog = self.catalog(source_id)?;
        let Some((catalog, keys)) = catalog.and_then(|c| c.keys.clone().map(|k| (c, k))) else {
            let phases = running
                .iter()
                .map(|m| (m.to_string(), "waiting_catalog".to_string()))
                .collect();
            return Ok(Next::Done(Some(self.waiting(
                source_id,
                phases,
                RECHECK_INTERVAL,
            ))));
        };
        for mode in &running {
            let job = &jobs[*mode];
            let counted = self
                .mem()
                .counted
                .get(&(source_id.to_string(), mode.to_string()))
                .copied()
                .unwrap_or(f64::NEG_INFINITY);
            if job.catalog_revision != catalog.revision
                || (self.clock)() - counted >= RECOUNT_INTERVAL
            {
                self.recount(source_id, mode, job, &catalog, &keys, now)?;
                return Ok(Next::Done(Some(Decision::Recount {
                    mode: mode.to_string(),
                })));
            }
        }
        let mut phases = Phases::new();
        let mut candidates: Vec<(f64, i64, &str, (String, String))> = Vec::new();
        let using_proxy = self.manager.using_proxy(source_id);
        let blocked: Vec<&str> = running
            .iter()
            .copied()
            .filter(|m| using_proxy && !jobs[*m].use_proxy)
            .collect();
        let probe_in = self.probe_in(source_id, !blocked.is_empty());
        for mode in &running {
            let job = &jobs[*mode];
            if blocked.contains(mode) && probe_in > 0.0 {
                // The source's session runs through the proxy now: without permission the
                // sweep does not use it.
                phases.insert(mode.to_string(), "proxy_session".into());
                continue;
            }
            let (key, scanned) = self.next_key(source_id, job, &keys, now)?;
            let Some(key) = key else {
                if scanned >= keys.len() {
                    self.finish_pass(source_id, mode, job, now)?;
                    return Ok(Next::Done(Some(Decision::PassFinished {
                        mode: mode.to_string(),
                    })));
                }
                // A long run of ineligible streets: the cursor moves past the scanned part.
                let (settlement, street) = &keys[scanned - 1];
                let changes = Changes::from([
                    ("cursor_settlement", text(settlement)),
                    ("cursor_street", text(street)),
                ]);
                self.update(source_id, mode, &changes, Some(job.generation))?;
                return Ok(Next::Done(Some(Decision::Scan {
                    mode: mode.to_string(),
                })));
            };
            candidates.push((
                self.due(source_id, mode, job, &health),
                mode_priority(mode),
                mode,
                key,
            ));
        }
        let mut best: Option<&(f64, i64, &str, (String, String))> = None;
        for candidate in &candidates {
            if best.is_none_or(|b| tuple_lt(candidate, b)) {
                best = Some(candidate);
            }
        }
        let Some((due, _, mode, key)) = best.cloned() else {
            let seconds = pymin(RECHECK_INTERVAL, probe_in);
            return Ok(Next::Done(Some(self.waiting(source_id, phases, seconds))));
        };
        let wait = due - (self.clock)();
        if wait > 0.0 {
            for candidate in &candidates {
                phases.insert(candidate.2.to_string(), "pacing".into());
            }
            return Ok(Next::Done(Some(self.waiting(source_id, phases, wait))));
        }
        // While one job's request runs, the other waits for its turn between requests.
        for candidate in candidates.iter().filter(|c| c.2 != mode) {
            phases.insert(candidate.2.to_string(), "pacing".into());
        }
        Ok(Next::Request(Box::new(Scheduled {
            mode: mode.to_string(),
            job: jobs[mode].clone(),
            key,
            phases,
            probe: blocked.contains(&mode),
        })))
    }

    /// `_probe_in(source_id, blocked)`: seconds until a job without proxy permission may probe
    /// the direct channel; 0 - now.
    fn probe_in(&self, source_id: &str, blocked: bool) -> f64 {
        let now = (self.clock)();
        let mut memory = self.mem();
        if !blocked {
            memory.proxy_waits.remove(source_id);
            return 0.0;
        }
        let since = *memory
            .proxy_waits
            .entry(source_id.to_string())
            .or_insert(now);
        let last = memory
            .direct_probes
            .get(source_id)
            .copied()
            .unwrap_or(f64::NEG_INFINITY);
        pymax(0.0, pymax(since, last) + PROXY_PROBE_AFTER - now)
    }

    fn recount(
        &self,
        source_id: &str,
        mode: &str,
        job: &Job,
        catalog: &Catalog,
        keys: &[(String, String)],
        now: Moment,
    ) -> Result<(), PyError> {
        let remaining = self.remaining(source_id, job, keys, now)?;
        let at = (self.clock)();
        self.mem()
            .counted
            .insert((source_id.to_string(), mode.to_string()), at);
        let jobs = self.jobs(source_id)?;
        let fresh = &jobs[mode];
        if fresh.generation != job.generation
            || fresh.pass_started_at != job.pass_started_at
            || (&fresh.cursor_settlement, &fresh.cursor_street)
                != (&job.cursor_settlement, &job.cursor_street)
        {
            return Ok(());
        }
        let c = |name| fresh.counter(name);
        let done = c("pass_ok") + c("pass_errors") + c("pass_skipped");
        let expected = (c("pass_total") - done).max(0);
        let mut changes = Changes::from([(
            "catalog_revision",
            catalog.revision.map_or(PyValue::Null, int),
        )]);
        if remaining < expected {
            // Streets that became ineligible after the pass began (checked by subscriptions...).
            changes.insert(
                "pass_skipped",
                int(c("pass_skipped") + expected - remaining),
            );
        } else {
            changes.insert(
                "pass_total",
                int(c("pass_total").max(done) + remaining - expected),
            );
        }
        self.update(source_id, mode, &changes, Some(fresh.generation))
            .map(drop)
    }

    fn finish_pass(
        &self,
        source_id: &str,
        mode: &str,
        job: &Job,
        now: Moment,
    ) -> Result<(), PyError> {
        let progress = progress(job, Some(now.iso()?), true);
        let period = job.period_seconds;
        let (state, next_at) = if mode == "all" {
            let started = parse(job.pass_started_at.as_deref()).unwrap_or(now);
            ("waiting", Some(now.max(started.plus_int(period)?)?.iso()?))
        } else if period != 0 {
            ("waiting", Some(now.plus_int(period)?.iso()?))
        } else {
            ("idle", None)
        };
        let mut changes = cleared_pass();
        changes.insert("state", text(state));
        changes.insert("next_pass_at", opt_text(next_at.as_deref()));
        changes.insert(
            "last_pass_json",
            progress.as_ref().map_or(PyValue::Null, Progress::to_py),
        );
        self.update(source_id, mode, &changes, Some(job.generation))?;
        if let Some(phases) = self.mem().phases.get_mut(source_id) {
            phases.shift_remove(mode);
        }
        let Some(p) = progress else {
            return Err(PyError::new(
                "TypeError",
                "'NoneType' object is not subscriptable",
            ));
        };
        let message = format!(
            "[{source_id}] Обхід вулиць ({mode}): прохід завершено — вулиць {}, успішно {}, помилок {}, пропущено {}",
            p.total, p.ok, p.errors, p.skipped
        );
        self.info(Level::Info, message);
        Ok(())
    }

    async fn request(
        self: &Arc<Self>,
        source_id: &str,
        s: Scheduled,
    ) -> Result<Decision, RequestError> {
        let (settlement, street) = (s.key.0.as_str(), s.key.1.as_str());
        let generation = s.job.generation;
        let mode = s.mode.as_str();
        {
            let started_at = self.iso_now();
            let mut memory = self.mem();
            memory.current.insert(
                source_id.to_string(),
                Current {
                    mode: mode.to_string(),
                    settlement: settlement.to_string(),
                    street: street.to_string(),
                    started_at,
                },
            );
            let mut phases = s.phases.clone();
            phases.insert(mode.to_string(), "requesting".into());
            memory.phases.insert(source_id.to_string(), phases);
        }
        if s.probe {
            let message = format!(
                "[{source_id}] Обхід вулиць ({mode}): сесія джерела понад {:.0} хв іде через проксі — перевірка прямого каналу",
                PROXY_PROBE_AFTER / 60.0
            );
            self.info(Level::Info, message);
        }
        let flags = Mutex::new(Flags::default());
        let check_eligible = || -> Result<bool, PyError> {
            // Under the source lock: the operator may have stopped or paused the job while the
            // request waited for the lock; then nothing is sent nor counted.
            let current = self.store.jobs(source_id)?.shift_remove(mode);
            if current.is_none_or(|c| c.state != "running" || c.generation != generation) {
                lock(&flags).cancelled = true;
                return Ok(false);
            }
            if !self.still_eligible(source_id, &s.job, &s.key)? {
                return Ok(false);
            }
            if source_id == KYIV && lock(&flags).street_claim.is_none() {
                let settings = self.manager.settings();
                let lease = pymax(
                    120.0,
                    settings.poll_timeout.unwrap_or(600.0)
                        + settings.address_min_delay.unwrap_or(0.5)
                        + 90.0,
                );
                let params = Self::params(source_id, &s.job, self.now())?;
                let valid_after = match params.get("receipt_after") {
                    Some(PyValue::Str(v)) => Some(v.as_str()),
                    _ => None,
                };
                let assignment = Assignment {
                    provider: "dtek",
                    mode,
                    generation,
                    pass_started_at: s.job.pass_started_at.as_deref().unwrap_or(""),
                    lease_seconds: lease,
                    valid_after,
                };
                match self
                    .coordination
                    .claim(source_id, settlement, street, &assignment)?
                {
                    Claim::Busy => {
                        lock(&flags).coordination_wait = true;
                        return Ok(false);
                    }
                    Claim::Done => return Ok(false),
                    Claim::Claimed(token) => lock(&flags).street_claim = Some(token),
                }
            }
            Ok(true)
        };
        let eligible = || self.serial(check_eligible);
        let mut guard = RequestGuard {
            sweep: self,
            source_id,
            flags: &flags,
            success: false,
        };
        let request = StreetRequest {
            source_id,
            settlement,
            street,
            allow_proxy: s.job.use_proxy,
            eligible: &eligible,
            reset_proxy_session: s.probe,
            purpose: PURPOSE,
        };
        let mut recorded = false;
        let answer = self.manager.sweep_street(request).await;
        let result = match answer {
            Ok(result) => {
                let claim = lock(&flags).street_claim.clone();
                let saved = match claim {
                    Some(claim)
                        if !matches!(
                            result.outcome.as_str(),
                            "stopping" | "source_disabled" | "proxy_session" | "provider_paused"
                        ) =>
                    {
                        // The receipt is published only after the primary cursor and counters
                        // are saved: a peer process may advance as soon as it is visible.
                        self.serial(|| {
                            self.record_and_finish(
                                source_id, mode, generation, &s.key, &result, &claim,
                            )
                        })
                        .map(|()| {
                            lock(&flags).street_claim = None;
                            recorded = true;
                        })
                    }
                    _ => Ok(()),
                };
                match saved {
                    Ok(()) => {
                        guard.success = SUCCESS.contains(&result.outcome.as_str());
                        result
                    }
                    Err(e) => self.unexpected(source_id, mode, &e),
                }
            }
            Err(e) => self.unexpected(source_id, mode, &e),
        };
        // The `finally`: the claim is finished; a failure here propagates.
        let claim = lock(&flags).street_claim.take();
        let finished = match claim {
            Some(token) => self
                .serial(|| self.coordination.finish(&token, guard.success))
                .map(drop),
            None => Ok(()),
        };
        drop(guard);
        finished.map_err(RequestError::Py)?;
        let (cancelled, coordination_wait) = {
            let f = lock(&flags);
            (f.cancelled, f.coordination_wait)
        };
        let outcome = self.serial(|| {
            self.request_result(
                source_id,
                &s,
                &result,
                coordination_wait,
                cancelled,
                recorded,
            )
        });
        match outcome {
            Ok(Some(decision)) => Ok(decision),
            Ok(None) => Err(RequestError::Stopping),
            Err(e) => Err(RequestError::Py(e)),
        }
    }

    fn unexpected(&self, source_id: &str, mode: &str, e: &PyError) -> StreetResult {
        let message =
            format!("[{source_id}] Обхід вулиць ({mode}): непередбачена помилка запиту вулиці");
        self.info(Level::Error, message);
        StreetResult::unexpected(e.class)
    }

    fn record_and_finish(
        &self,
        source_id: &str,
        mode: &str,
        generation: i64,
        key: &(String, String),
        result: &StreetResult,
        claim: &str,
    ) -> Result<(), PyError> {
        self.record(source_id, mode, generation, key, result)?;
        self.coordination
            .finish(claim, SUCCESS.contains(&result.outcome.as_str()))
            .map(drop)
    }

    fn request_result(
        &self,
        source_id: &str,
        s: &Scheduled,
        result: &StreetResult,
        coordination_wait: bool,
        cancelled: bool,
        recorded: bool,
    ) -> Result<Option<Decision>, PyError> {
        let (settlement, street) = (&s.key.0, &s.key.1);
        let mode = s.mode.as_str();
        let outcome = result.outcome.as_str();
        if result.requested {
            let finished = (self.clock)();
            let mut memory = self.mem();
            memory
                .finished
                .insert((source_id.to_string(), mode.to_string()), finished);
            memory
                .source_finished
                .insert(source_id.to_string(), finished);
            if s.probe {
                // The next probe of the direct channel comes 30 minutes later at the earliest.
                memory.direct_probes.insert(source_id.to_string(), finished);
                memory.proxy_waits.remove(source_id);
            }
        }
        let with = |phase: &str| {
            let mut phases = s.phases.clone();
            phases.insert(mode.to_string(), phase.to_string());
            phases
        };
        if outcome == "stopping" {
            return Ok(None);
        }
        if coordination_wait && !result.requested {
            return Ok(Some(self.waiting(source_id, with("pacing"), 1.0)));
        }
        if cancelled && !result.requested {
            self.mem()
                .phases
                .insert(source_id.to_string(), s.phases.clone());
            return Ok(Some(Decision::Cancelled {
                mode: mode.to_string(),
                settlement: settlement.clone(),
                street: street.clone(),
            }));
        }
        if outcome == "source_disabled" {
            let jobs = self.jobs(source_id)?;
            let active: Vec<&str> = MODES
                .into_iter()
                .filter(|m| matches!(jobs[*m].state.as_str(), "running" | "waiting"))
                .collect();
            self.pause_jobs(source_id, &active, "source_disabled")?;
            let reason = result
                .error
                .as_deref()
                .filter(|e| !e.is_empty())
                .unwrap_or(SOURCE_DISABLED);
            self.info(
                Level::Warning,
                format!("[{source_id}] Обхід вулиць призупинено: {reason}"),
            );
            return Ok(Some(Decision::Paused {
                mode: mode.to_string(),
                outcome: outcome.to_string(),
            }));
        }
        if outcome == "proxy_session" {
            return Ok(Some(self.waiting(
                source_id,
                with("proxy_session"),
                RECHECK_INTERVAL,
            )));
        }
        if outcome == "provider_paused" {
            // The breaker opened while the request waited for the source lock: no request.
            let seconds = pymin(self.manager.paused_for(source_id), RECHECK_INTERVAL);
            return Ok(Some(self.waiting(
                source_id,
                with("provider_paused"),
                seconds,
            )));
        }
        if !recorded {
            self.record(source_id, mode, s.job.generation, &s.key, result)?;
        }
        self.mem()
            .phases
            .insert(source_id.to_string(), with("pacing"));
        Ok(Some(Decision::Request {
            mode: mode.to_string(),
            outcome: outcome.to_string(),
            settlement: settlement.clone(),
            street: street.clone(),
            seconds: (outcome == "error").then_some(ERROR_WAIT),
        }))
    }

    /// `_record(...)`: accounts one street outcome: its retry window, the provider's health and
    /// the job's pass.
    fn record(
        &self,
        source_id: &str,
        mode: &str,
        generation: i64,
        key: &(String, String),
        result: &StreetResult,
    ) -> Result<(), PyError> {
        let outcome = result.outcome.as_str();
        let now = self.now();
        let at = now.iso()?;
        let (settlement, street) = (key.0.as_str(), key.1.as_str());
        let previous = self
            .store
            .street(source_id, settlement, street)?
            .unwrap_or_default();
        let health = self.store.health(source_id)?;
        let requested = result.requested;
        let mut advance = true;
        let mut error = None;
        let skipped = outcome == "skipped";
        let success = SUCCESS.contains(&outcome);
        let mut street_row = (!skipped).then(|| StreetRow {
            mode: mode.to_string(),
            outcome: outcome.to_string(),
            last_swept_at: at.clone(),
            houses: result.houses,
            new_houses: result.new_houses,
            grouped_houses: result.grouped_houses,
            failures: 0,
            provider_failures: 0,
            next_retry_at: None,
            error: None,
        });
        if let Some(row) = street_row.as_mut().filter(|_| !success) {
            if PROVIDER_FAILURES.contains(&outcome) {
                let attempts = previous.provider_failures + 1;
                // A provider failure is not the street's fault: it is retried, but not forever.
                advance = attempts >= STREET_PROVIDER_ATTEMPTS;
                row.failures = previous.failures;
                row.provider_failures = if advance { 0 } else { attempts };
                row.next_retry_at = previous.next_retry_at.clone();
            } else {
                let failures = previous.failures + 1;
                let retry = pymin(
                    STREET_RETRY_MAX,
                    STREET_RETRY_START * 2f64.powi(exponent(failures)),
                );
                row.failures = failures;
                row.next_retry_at = Some(now.plus(retry)?.iso()?);
            }
            let given = result.error.as_deref().filter(|e| !e.is_empty());
            let known = KIND_MESSAGES
                .iter()
                .find(|(k, _)| *k == outcome)
                .map(|(_, m)| *m);
            let message = known.or(given).unwrap_or("Невідома помилка");
            row.error = Some(given.unwrap_or(message).chars().take(300).collect());
            error = Some(dict([
                ("settlement", text(settlement)),
                ("street", text(street)),
                ("at", text(&at)),
                ("kind", text(outcome)),
                ("message", PyValue::Str(message.chars().take(300).collect())),
            ]));
        }
        let new_health = health_changes(&health, outcome, requested, result.duration, now)?;
        let jobs = self.jobs(source_id)?;
        let job = &jobs[mode];
        let mut job_changes = None;
        if job.generation == generation && job.pass_started_at.is_some() {
            let mut changes = Changes::new();
            let c = |name| job.counter(name);
            if advance {
                changes.insert("cursor_settlement", text(settlement));
                changes.insert("cursor_street", text(street));
            }
            let t = &job.totals;
            if success {
                let counts = [
                    ("pass_ok", c("pass_ok") + 1),
                    ("pass_houses", c("pass_houses") + result.houses),
                    (
                        "pass_grouped_houses",
                        c("pass_grouped_houses") + result.grouped_houses,
                    ),
                    ("pass_new_houses", c("pass_new_houses") + result.new_houses),
                    (
                        "pass_new_streets",
                        c("pass_new_streets") + i64::from(result.new_street),
                    ),
                    ("total_ok", t[1] + 1),
                    ("total_houses", t[3] + result.houses),
                    ("total_new_houses", t[4] + result.new_houses),
                ];
                changes.extend(counts.map(|(k, v)| (k, int(v))));
            } else if skipped {
                changes.insert("pass_skipped", int(c("pass_skipped") + 1));
            } else {
                if PROVIDER_FAILURES.contains(&outcome) {
                    changes.insert(
                        "pass_provider_failures",
                        int(c("pass_provider_failures") + 1),
                    );
                }
                if advance {
                    changes.insert("pass_errors", int(c("pass_errors") + 1));
                }
                if requested {
                    changes.insert("total_errors", int(t[2] + 1));
                }
            }
            if requested {
                changes.insert("total_requests", int(t[0] + 1));
            }
            if let Some(error) = &error {
                let mut errors = vec![error.clone()];
                errors.extend(job.recent_errors.iter().cloned());
                errors.truncate(RECENT_ERRORS);
                changes.insert("recent_errors_json", PyValue::List(errors));
            }
            job_changes = Some(changes);
        }
        self.store.save_result(
            source_id,
            mode,
            settlement,
            street,
            street_row.as_ref(),
            new_health.as_ref(),
            job_changes.as_ref(),
            generation,
            self.defaults(mode),
        )?;
        // Only a provider failure or a proper answer changes the count of failures in a row.
        let counted = PROVIDER_FAILURES.contains(&outcome);
        let failures = new_health
            .as_ref()
            .filter(|_| counted)
            .map_or(0, |h| h.consecutive_failures);
        if failures >= AUTO_PAUSE_AFTER {
            let jobs = self.jobs(source_id)?;
            let active: Vec<&str> = MODES
                .into_iter()
                .filter(|m| matches!(jobs[*m].state.as_str(), "running" | "waiting"))
                .collect();
            if !active.is_empty() {
                self.pause_jobs(source_id, &active, "provider_failures")?;
                let message = format!(
                    "[{source_id}] Обхід вулиць призупинено: {failures} збоїв постачальника поспіль"
                );
                self.info(Level::Warning, message);
            }
        }
        Ok(())
    }
}

/// Why `request` gives no decision: the original's `None` (stopping) or an error.
enum RequestError {
    Py(PyError),
    Stopping,
}

/// `int(value)` of a validated period.
fn period_of(value: &PyValue) -> i64 {
    match value {
        PyValue::Int(py_value::PyInt::Small(p)) => *p,
        _ => 0,
    }
}

/// `_start_index(job, keys)`: after the cursor (`bisect_right`).
fn start_index(job: &Job, keys: &[(String, String)]) -> usize {
    match (&job.cursor_settlement, &job.cursor_street) {
        (Some(settlement), Some(street)) => keys.partition_point(|(a, b)| {
            (a.as_str(), b.as_str()) <= (settlement.as_str(), street.as_str())
        }),
        _ => 0,
    }
}

/// `a < b` of `(due, priority, mode, key)` tuples.
fn tuple_lt(
    a: &(f64, i64, &str, (String, String)),
    b: &(f64, i64, &str, (String, String)),
) -> bool {
    if a.0 != b.0 {
        return a.0 < b.0;
    }
    (a.1, a.2, &a.3) < (b.1, b.2, &b.3)
}
