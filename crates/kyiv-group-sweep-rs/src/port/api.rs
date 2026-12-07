//! The Kyiv group sweep (`app/kyiv_group_sweep.py`, GLOSSARY: Kyiv group sweep): an independent
//! companion of an operator's DTEK street sweep that resolves Kyiv buildings' groups through the
//! YASNO proxy lookup. Its cursor, lease and request budget are separate from DTEK polling;
//! existing DTEK jobs are read only.
//!
//! [`KyivGroupSweep`] runs over db-rs's [`Database`] and the [`GroupSweepManager`] trait (the
//! original's `manager`, the address service), whose [`GroupLookup`] is the Kyiv group lookup
//! (implemented here for group-lookup-rs's [`KyivGroupLookup`]). The saved state is the
//! original's dict (`IndexMap` of `PyValue`), stored as `json.dumps(state, ensure_ascii=False)`.

use db_rs::port::api::Database;
use group_lookup_rs::port::api::{
    DiscoverOptions, GroupHint, House, IDS_ERROR, KyivGroupLookup, LookupError, LookupHttp,
    RequestPacer, ResolveOptions, cached_group_at, iso_of,
};
use indexmap::IndexMap;
use py_datetime::Naive;
use py_ops::{get, item, py_eq};
use py_sqlite_rows::Cell;
use py_value::{PyError, PyInt, PyValue};
use rusqlite::{Connection, Params, params};
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use street_sweep_coordination_rs::port::api::{Assignment, Claim, StreetSweepCoordination};

/// `state.update(key=value, ...)`: the values are computed before the macro runs.
macro_rules! update {
    ($state:expr, $($key:literal => $value:expr),+ $(,)?) => {{
        let state: &mut Dict = $state;
        $(state.insert($key.to_string(), $value);)+
    }};
}

pub const SOURCE: &str = "dtek-kyiv";
pub const REFRESH_SECONDS: i64 = 3600;
pub const LEASE_SECONDS: i64 = 120;
pub const RECHECK_SECONDS: i64 = 30;
/// The `provider_request_purpose` of every request a step makes.
pub const PURPOSE: &str = "sweep";
pub const LOGGER: &str = "dtek.kyiv_group_sweep";
/// The keys `status()` shows, in order (`PUBLIC_FIELDS`).
pub const PUBLIC_FIELDS: &str = "state phase cursor_street cursor_building pass_started_at \
    pass_finished_at next_pass_at streets_done houses_checked groups_found errors last_error \
    updated_at";
const EMPTY: &str = "state phase cursor_street cursor_building cursor_settlement pass_started_at \
    pass_finished_at next_pass_at streets_done houses_checked groups_found errors last_error \
    updated_at pending owners backoff_until";
const FAILED: &str = "Не вдалося оновити довідкові черги Києва";
const BACKOFF_ERROR: &str = "Довідник YASNO тимчасово недоступний; повтор через хвилину";
const NO_SETTINGS: &str = "Вкажіть перемикач обходу YASNO або затримку між запитами";
const BAD_SWITCH: &str = "Перемикач обходу YASNO має бути true або false";
const BAD_DELAY: &str = "Затримка між запитами YASNO має бути від 1 до 600 с";
const ABORTED: &str = "_LookupAborted";
const PAUSED: &str = "group sweep disabled or paused";
const CANCELLED: &str = "CancelledError";
const NONE: PyValue = PyValue::Null;
const SCHEMA: [&str; 3] = [
    "CREATE TABLE IF NOT EXISTS kyiv_group_sweep (
                id INTEGER PRIMARY KEY CHECK(id=1), payload_json TEXT NOT NULL,
                lease_token TEXT, lease_until TEXT)",
    "CREATE TABLE IF NOT EXISTS kyiv_group_sweep_controls (
                mode TEXT PRIMARY KEY, generation INTEGER NOT NULL)",
    "CREATE TABLE IF NOT EXISTS kyiv_group_sweep_settings (
                id INTEGER PRIMARY KEY CHECK(id=1), enabled INTEGER NOT NULL,
                delay_seconds REAL NOT NULL, last_http_finished_at TEXT)",
];

pub type Dict = IndexMap<String, PyValue>;
/// An address key `(source_id, settlement, street, building)`.
pub type Key = [String; 4];
/// A boxed future of a sleep.
pub type SleepFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
/// `asyncio.sleep`-like waits: `manager._sleep` and the runner's `wait_for` timeout.
pub type Sleep = Arc<dyn Fn(f64) -> SleepFuture + Send + Sync>;
/// `eligible()` as the lookup calls it, and the error it raised (kept until the lookup returns).
type Eligible = (
    Arc<dyn Fn() -> bool + Send + Sync>,
    Arc<Mutex<Option<PyError>>>,
);
/// A lookup's hint.
pub type Found = Result<Option<GroupHint>, LookupError>;
/// A boxed future the trait methods return.
pub type Boxed<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// The record sink of `dtek.kyiv_group_sweep`: `log.exception` records (the message only).
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// The `provider_request_purpose` of the current task (logs-rs's, which the provider request
/// log reads): [`PURPOSE`] inside a step.
pub fn purpose() -> Option<&'static str> {
    logs_rs::port::api::provider_request_purpose()
}

// ---------- what the manager provides ----------

/// `manager.parent.sources.get(SOURCE)` as the sweep reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KyivSource {
    pub enabled: bool,
    pub adapter: String,
}

/// The settings the sweep reads with `getattr` defaults: `bool(group_lookup_enabled)` (default
/// true) and `float(street_sweep_startup_delay)` (default 0).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GroupSweepSettings {
    pub group_lookup_enabled: bool,
    pub street_sweep_startup_delay: f64,
}

/// A DTEK sweep job (`manager.sweep.store.jobs(SOURCE)[mode]`), as far as the sweep reads it.
/// `last_pass` is `None` before the first finished pass, else its `started_at`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SweepJob {
    pub mode: String,
    pub state: String,
    pub paused_reason: Option<String>,
    pub generation: i64,
    pub pass_started_at: Option<String>,
    pub last_pass: Option<Option<String>>,
    pub next_pass_at: Option<String>,
}

impl SweepJob {
    /// `(job["last_pass"] or {}).get("started_at")` when it is a non-empty str.
    fn last_started(&self) -> Option<&str> {
        self.last_pass
            .as_ref()?
            .as_deref()
            .filter(|s| !s.is_empty())
    }
}

/// `manager.sweep._params(SOURCE, job, now)`, the fields the coverage reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SweepContext {
    pub mode: String,
    pub generation: i64,
    pub pass: Option<String>,
    pub receipt_after: String,
}

/// A street the DTEK sweep assigns to the proxy worker (`manager.sweep.proxy_task()`); `token`
/// is its claim (`None` when it still has to be claimed).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyTask {
    pub mode: String,
    pub generation: i64,
    pub pass_started_at: String,
    pub settlement: String,
    pub street: String,
    pub token: Option<String>,
}

impl ProxyTask {
    pub fn to_py(&self) -> PyValue {
        let token = self.token.as_deref().map_or(NONE, text);
        let (mode, pass) = (text(&self.mode), text(&self.pass_started_at));
        let mut task = pairs([("mode", mode), ("generation", int(self.generation))]);
        update!(&mut task, "pass_started_at" => pass, "settlement" => text(&self.settlement),
            "street" => text(&self.street), "token" => token);
        PyValue::Dict(task)
    }
}

/// `manager.catalog_membership(SOURCE)`: the exact catalogue keys (`None`: unusable).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Membership {
    pub keys: Option<HashSet<(String, String)>>,
}

/// The work the sweep hands to `manager._run_store_work` (the original's function).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreWork {
    KnownHouses,
    Completion,
    Materialize,
    CaptureControls,
}

/// `manager.group_lookup`: the Kyiv group lookup for [`SOURCE`], with group-lookup-rs's options.
pub trait GroupLookup: Send + Sync {
    /// `discover_houses(SOURCE, settlement, street, ...)`: the street's id and its houses.
    fn discover_houses<'a>(
        &'a self,
        settlement: &'a str,
        street: &'a str,
        options: DiscoverOptions<'a>,
    ) -> Boxed<'a, Result<(PyInt, Vec<House>), LookupError>>;
    /// `resolve(*key, ...)`: the hint of an exact house, or `None`.
    fn resolve<'a>(&'a self, key: &'a Key, options: ResolveOptions<'a>) -> Boxed<'a, Found>;
}

impl<H: LookupHttp + Send> GroupLookup for KyivGroupLookup<H> {
    fn discover_houses<'a>(
        &'a self,
        settlement: &'a str,
        street: &'a str,
        options: DiscoverOptions<'a>,
    ) -> Boxed<'a, Result<(PyInt, Vec<House>), LookupError>> {
        Box::pin(KyivGroupLookup::discover_houses(
            self, SOURCE, settlement, street, options,
        ))
    }

    fn resolve<'a>(&'a self, key: &'a Key, options: ResolveOptions<'a>) -> Boxed<'a, Found> {
        Box::pin(KyivGroupLookup::resolve(self, key, options))
    }
}

/// What the sweep needs from the address service (the original's `manager`).
pub trait GroupSweepManager: Send + Sync + 'static {
    type Lookup: GroupLookup;
    /// `manager.parent.sources.get(SOURCE)`.
    fn source(&self) -> Option<KyivSource>;
    /// `manager.settings`.
    fn settings(&self) -> GroupSweepSettings;
    /// `manager._stopping`.
    fn stopping(&self) -> bool;
    /// `manager.backfill_pending`.
    fn backfill_pending(&self) -> bool;
    /// `manager.sweep.enabled()`.
    fn sweep_enabled(&self) -> bool;
    /// `manager.sweep.store.jobs(SOURCE)`, by mode in the store's order.
    fn jobs(&self) -> Result<IndexMap<String, SweepJob>, PyError>;
    /// `manager.sweep._params(SOURCE, job, now)`.
    fn params(&self, job: &SweepJob, now: Naive) -> Result<SweepContext, PyError>;
    /// `manager.sweep.proxy_task()`.
    fn proxy_task(&self) -> Result<Option<ProxyTask>, PyError>;
    /// `manager.sweep.coordination`.
    fn coordination(&self) -> &StreetSweepCoordination;
    /// `manager.catalog_membership(SOURCE)`.
    fn catalog_membership(&self) -> Result<Option<Membership>, PyError>;
    /// `manager.street_covered(SOURCE, settlement, street)`.
    fn street_covered(&self, settlement: &str, street: &str) -> Result<bool, PyError>;
    /// `manager.store(SOURCE).cached_building_keys(settlement, street)`.
    fn cached_building_keys(&self, settlement: &str, street: &str) -> Result<Vec<String>, PyError>;
    /// `manager.store(SOURCE).building_responses(settlement, street)`: building -> record.
    fn building_responses(&self, settlement: &str, street: &str) -> Result<Dict, PyError>;
    /// `manager.store(SOURCE).street_checked_at(settlement, street)`.
    fn street_checked_at(&self, settlement: &str, street: &str) -> Result<Option<String>, PyError>;
    /// `manager.integration_store.materialize_reference(key)`.
    fn materialize_reference(&self, key: &Key) -> Result<(), PyError>;
    /// `manager.group_lookup`.
    fn group_lookup(&self) -> &Self::Lookup;
    /// `manager._clock()` (monotonic seconds).
    fn monotonic(&self) -> f64;
    /// `manager._sleep(seconds)`.
    fn sleep(&self, seconds: f64) -> SleepFuture;
    /// `manager._run_store_work(work)`: `CancelledError` while the service stops, else the
    /// work's result. The address service runs it on a worker thread; this default runs it on
    /// the calling task.
    fn run_store_work<'a, R: Send + 'static>(
        &'a self,
        work: StoreWork,
        f: Box<dyn FnOnce() -> R + Send + 'static>,
    ) -> Boxed<'a, Result<R, PyError>> {
        let _ = work;
        let stopping = self.stopping();
        Box::pin(async move {
            (!stopping)
                .then(f)
                .ok_or_else(|| PyError::new(CANCELLED, ""))
        })
    }
}

// ---------- values ----------

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn text(s: &str) -> PyValue {
    PyValue::Str(s.to_string())
}

fn int(i: i64) -> PyValue {
    PyValue::Int(PyInt::Small(i))
}

fn pairs<const N: usize>(items: [(&str, PyValue); N]) -> Dict {
    items.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn is_none(value: &PyValue) -> bool {
    matches!(value, PyValue::Null)
}

fn sql(e: rusqlite::Error) -> PyError {
    db_rs::port::api::sqlite_error(e)
}

fn aborted(message: &'static str) -> LookupError {
    LookupError::Lookup(ABORTED, message)
}

fn type_error(message: impl Into<String>) -> PyError {
    PyError::new("TypeError", message)
}

/// `conn.execute(query, p).fetchall()`, `N` columns a row.
fn rows<const N: usize>(
    c: &Connection,
    q: &str,
    p: impl Params,
) -> Result<Vec<[Cell; N]>, PyError> {
    py_sqlite_rows::fetchall(c, q, p, sql)
}

/// `conn.execute(query, p).fetchone()` in a short read.
fn one<const N: usize>(
    db: &Database,
    query: &str,
    p: impl Params,
) -> Result<Option<[Cell; N]>, PyError> {
    db.read(|conn| Ok(rows(conn, query, p)?.into_iter().next()))
}

/// `_empty()`.
pub fn empty() -> Dict {
    let value = |key| match key {
        "state" => text("idle"),
        "streets_done" | "houses_checked" | "groups_found" | "errors" => int(0),
        "owners" => PyValue::Dict(Dict::new()),
        _ => NONE,
    };
    EMPTY
        .split_whitespace()
        .map(|k| (k.to_string(), value(k)))
        .collect()
}

/// `state[key]` of the saved state (every key of `_empty()` is there).
fn at<'a>(state: &'a Dict, key: &str) -> &'a PyValue {
    static ABSENT: PyValue = PyValue::Null;
    state.get(key).unwrap_or(&ABSENT)
}

/// `state[key] + 1`.
fn bump(state: &Dict, key: &str) -> Result<PyValue, PyError> {
    match at(state, key) {
        PyValue::Bool(b) => Ok(int(i64::from(*b) + 1)),
        PyValue::Int(PyInt::Small(i)) => Ok(i.checked_add(1).map_or_else(
            || PyValue::Int(PyInt::Big((i128::from(*i) + 1).to_string())),
            int,
        )),
        PyValue::Float(x) => Ok(PyValue::Float(x + 1.0)),
        PyValue::Str(_) => Err(type_error("can only concatenate str (not \"int\") to str")),
        other => Err(type_error(format!(
            "unsupported operand type(s) for +: '{}' and 'int'",
            other.type_name()
        ))),
    }
}

/// A saved `str` the sweep passes on (an address part, a mode).
fn string(value: &PyValue) -> Result<String, PyError> {
    match value {
        PyValue::Str(s) => Ok(s.clone()),
        other => Err(type_error(format!(
            "expected str, got {}",
            other.type_name()
        ))),
    }
}

/// `cell == value`.
fn cell_eq(cell: &Cell, value: &PyValue) -> bool {
    cell.to_value().is_some_and(|v| py_eq(&v, value))
}

fn is_text(cell: &Cell, s: &str) -> bool {
    matches!(cell, Cell::Text(t) if t == s)
}

/// A stored time the sweep parses (a cell, or `None` for bytes): `None` when falsy.
fn stamp_of(value: Option<PyValue>) -> Result<Option<String>, PyError> {
    match value {
        Some(PyValue::Str(ref s)) if !s.is_empty() => Ok(Some(s.clone())),
        Some(v) if !v.truthy() => Ok(None),
        _ => Err(type_error("fromisoformat: argument must be str")),
    }
}

/// `datetime.fromisoformat(text)` (aware or naive).
fn parse_time(text: &str) -> Result<(Naive, Option<i64>), PyError> {
    py_datetime::fromisoformat_checked(text).map_err(|e| PyError::new("ValueError", e))
}

/// A parsed time minus `now`, in seconds (a naive time cannot meet the aware clock).
fn minus((local, offset): (Naive, Option<i64>), now: Naive) -> Result<f64, PyError> {
    let naive = || type_error("can't subtract offset-naive and offset-aware datetimes");
    let offset = offset.ok_or_else(naive)?;
    Ok((i128::from(local.0) - i128::from(offset) - i128::from(now.0)) as f64 / 1e6)
}

/// `_seconds(value)`: seconds until a stored time, at least 0.
fn seconds_until(value: Option<PyValue>, now: Naive) -> Result<f64, PyError> {
    let Some(stamp) = stamp_of(value)? else {
        return Ok(0.0);
    };
    let seconds = minus(parse_time(&stamp)?, now)?;
    Ok(if seconds > 0.0 { seconds } else { 0.0 })
}

/// `iso(now + timedelta(seconds=seconds))`.
fn iso_after(now: Naive, seconds: i64) -> Result<String, PyError> {
    let later = now.checked_add(seconds * 1_000_000);
    later
        .map(iso_of)
        .ok_or_else(|| PyError::new("OverflowError", py_datetime::OUT_OF_RANGE))
}

/// `min(RECHECK_SECONDS, x)` of a float: the int unless `x` is smaller.
fn recheck_min(x: f64) -> PyValue {
    if x < RECHECK_SECONDS as f64 {
        PyValue::Float(x)
    } else {
        int(RECHECK_SECONDS)
    }
}

/// `re.fullmatch(r"GPV[1-9][0-9]*\.[1-9][0-9]*", code)`.
fn group_code(cell: &Cell) -> Result<bool, PyError> {
    let code = cell.re_text()?;
    let number = |s: &str| {
        s.starts_with(|c: char| ('1'..='9').contains(&c)) && s.bytes().all(|b| b.is_ascii_digit())
    };
    let parts = code
        .strip_prefix("GPV")
        .and_then(|rest| rest.split_once('.'));
    Ok(parts.is_some_and(|(major, minor)| number(major) && number(minor)))
}

/// A step's decision: `{"action": ..., "seconds": ...}` (seconds only for `wait`; an int or a
/// float, as the original computes it).
#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    pub action: &'static str,
    pub seconds: Option<PyValue>,
}

impl Decision {
    fn wait(seconds: PyValue) -> Option<Self> {
        Some(Decision {
            action: "wait",
            seconds: Some(seconds),
        })
    }

    fn act(action: &'static str) -> Option<Self> {
        Some(Decision {
            action,
            seconds: None,
        })
    }
}

/// `settings()`: the persistent switch and the delay between requests.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Config {
    pub enabled: bool,
    pub delay_seconds: f64,
}

impl Config {
    pub fn to_py(&self) -> PyValue {
        let delay = PyValue::Float(self.delay_seconds);
        PyValue::Dict(pairs([
            ("enabled", PyValue::Bool(self.enabled)),
            ("delay_seconds", delay),
        ]))
    }
}

/// `asyncio.Event`.
struct Event(tokio::sync::watch::Sender<bool>);

impl Event {
    fn new() -> Arc<Event> {
        Arc::new(Event(tokio::sync::watch::channel(false).0))
    }

    fn set(&self, on: bool) {
        self.0.send_replace(on);
    }

    async fn wait(&self) {
        // The sender lives as long as `self`: `wait_for` ends only when the event is set.
        let _ = self.0.subscribe().wait_for(|set| *set).await;
    }
}

/// The original's module seams.
#[derive(Clone)]
pub struct Options {
    /// `utcnow()` in UTC microseconds.
    pub now: Arc<dyn Fn() -> Naive + Send + Sync>,
    /// `uuid4().hex` of the worker lease.
    pub token: Arc<dyn Fn() -> String + Send + Sync>,
    /// The runner's `asyncio.wait_for(..., timeout)` clock: a sleep of the timeout.
    pub timer: Sleep,
    pub log: Log,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            now: Arc::new(|| group_lookup_rs::port::api::naive(jiff::Timestamp::now())),
            token: Arc::new(group_lookup_rs::port::api::uuid4_hex),
            timer: Arc::new(|seconds| {
                let wait = std::time::Duration::try_from_secs_f64(seconds).unwrap_or_default();
                Box::pin(tokio::time::sleep(wait))
            }),
            log: Arc::new(|message| eprintln!("ERROR {LOGGER}: {message}")),
        }
    }
}

/// The state of a running step, shared with the pacer and `status()` (`_live_state`).
type Shared = Arc<Mutex<Dict>>;

#[derive(Default)]
struct Memory {
    task: Option<(u64, tokio::task::JoinHandle<()>)>,
    tasks: u64,
    woken: bool,
    started: bool,
    closing: bool,
    started_at: f64,
    current: Option<(String, Option<String>)>,
    live: Option<Shared>,
    last_http_finished: Option<f64>,
    lease_token: Option<String>,
    coverage: Option<(f64, Dict, Vec<SweepContext>)>,
}

/// `KyivGroupSweep(manager)`.
pub struct KyivGroupSweep<M: GroupSweepManager> {
    pub manager: Arc<M>,
    pub db: Arc<Database>,
    options: Options,
    me: Weak<Self>,
    wake: Mutex<Arc<Event>>,
    mem: Mutex<Memory>,
}

/// The pacer handed to the lookup (`request_pacer=self._request_pacer`).
struct Pacer<'a, M: GroupSweepManager>(&'a KyivGroupSweep<M>);

impl<M: GroupSweepManager> RequestPacer for Pacer<'_, M> {
    fn enter(&self) -> Pin<Box<dyn Future<Output = Result<(), LookupError>> + Send + '_>> {
        Box::pin(self.0.pace())
    }

    fn exit(&self) {
        let _ = self.0.paced();
    }

    fn exit_checked(&self) -> Result<(), LookupError> {
        self.0.paced().map_err(LookupError::Py)
    }
}

/// Cleans up a step that was dropped mid-await (the original's `asyncio.CancelledError`).
struct StepGuard<'a, M: GroupSweepManager> {
    sweep: &'a KyivGroupSweep<M>,
    state: Shared,
    token: Option<String>,
}

impl<M: GroupSweepManager> Drop for StepGuard<'_, M> {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            let _ = self.sweep.release_assignment(&self.state, None);
            self.sweep.mem().current = None;
            let _ = self.sweep.release(&token, None);
            self.sweep.forget_step();
        }
    }
}

/// Clears `_task` when the runner ends, also when it is cancelled.
struct RunnerGuard<M: GroupSweepManager>(Weak<KyivGroupSweep<M>>, u64);

impl<M: GroupSweepManager> Drop for RunnerGuard<M> {
    fn drop(&mut self) {
        if let Some(sweep) = self.0.upgrade() {
            let mut mem = sweep.mem();
            if mem.task.as_ref().is_some_and(|(id, _)| *id == self.1) {
                mem.task = None;
            }
        }
    }
}

/// The token of the saved queue's task (`(pending or {}).get("task")`, then `.get("token")`)
/// when each is truthy.
fn task_token(state: &Dict) -> Result<Option<PyValue>, PyError> {
    let Some(pending) = state.get("pending").filter(|p| p.truthy()) else {
        return Ok(None);
    };
    let Some(task) = get(pending, "task")?.filter(|t| t.truthy()) else {
        return Ok(None);
    };
    Ok(get(task, "token")?.filter(|t| t.truthy()).cloned())
}

/// `pending["task"]["token"] = token`.
fn set_token(state: &mut Dict, token: PyValue) {
    if let Some(PyValue::Dict(pending)) = state.get_mut("pending")
        && let Some(PyValue::Dict(task)) = pending.get_mut("task")
    {
        task.insert("token".into(), token);
    }
}

/// `{**_empty(), **json.loads(payload)}`.
fn merged(payload: &Cell) -> Result<Dict, PyError> {
    let loaded = match payload {
        Cell::Text(t) => db_rs::port::api::loads(t)?,
        Cell::Blob(b) => py_codecs::json::loads_bytes(b)?,
        other => {
            let kind = other.type_name();
            let message = format!("the JSON object must be str, bytes or bytearray, not {kind}");
            return Err(type_error(message));
        }
    };
    let mut state = empty();
    state.extend(py_ops::mapping_items(&loaded)?.clone());
    Ok(state)
}

fn owners(state: &Dict, method: &str) -> Result<Dict, PyError> {
    py_ops::dict(at(state, "owners"), method).cloned()
}

/// `any(state["owners"].get(mode) == generation for mode, generation in owners.items())`.
fn owners_match(state: &Dict, owners_now: &Dict) -> Result<bool, PyError> {
    let saved = owners(state, "get")?;
    Ok(owners_now
        .iter()
        .any(|(m, g)| saved.get(m).is_some_and(|s| py_eq(s, g))))
}

fn place_of(pending: &PyValue) -> Result<(String, String), PyError> {
    Ok((
        string(item(pending, "settlement")?)?,
        string(item(pending, "street")?)?,
    ))
}

/// `set(value)` of saved names.
fn hashable(value: &PyValue) -> Result<Vec<PyValue>, PyError> {
    let mut out = Vec::new();
    for v in py_ops::iterate(value)? {
        if let PyValue::List(_) | PyValue::Dict(_) = v.as_ref() {
            return Err(type_error(format!("unhashable type: '{}'", v.type_name())));
        }
        out.push(v.into_owned());
    }
    Ok(out)
}

type Houses = HashSet<[Cell; 3]>;
type Streets = IndexMap<[Cell; 2], bool>;

const HEADS: &str = "SELECT settlement,street,building
                FROM address_building_heads WHERE source_id=?";
const HINTS: &str = "SELECT settlement,street,building,group_code
                FROM address_group_lookup_cache WHERE source_id=? AND checked_at<=? AND expires_at>?
                AND group_code IS NOT NULL";
const RECEIPTS: &str =
    "SELECT settlement,street,provider,mode,generation,pass_started_at,finished_at
                FROM address_sweep_completed_tasks
                WHERE source_id=? AND succeeded=1 AND finished_at>=? ORDER BY finished_at";

/// The rows `coverage()` counts, on one snapshot: DTEK heads, valid proxy hints, and the
/// finished streets of the pass window by provider (`true`: proxy).
fn coverage_rows(
    conn: &Connection,
    now: &str,
    floor: Option<&str>,
    contexts: &[SweepContext],
) -> Result<(Houses, Houses, Streets), PyError> {
    let dtek: Houses = rows::<3>(conn, HEADS, [SOURCE])?.into_iter().collect();
    let mut yasno = Houses::new();
    for [settlement, street, building, code] in rows::<4>(conn, HINTS, params![SOURCE, now, now])? {
        if group_code(&code)? {
            yasno.insert([settlement, street, building]);
        }
    }
    let mut tasks = Streets::new();
    for row in rows::<7>(conn, RECEIPTS, params![SOURCE, floor])? {
        let [
            settlement,
            street,
            provider,
            mode,
            generation,
            pass,
            finished,
        ] = row;
        let proxy = is_text(&provider, "proxy");
        let mut counted = false;
        for ctx in contexts {
            let pass_now = ctx.pass.as_deref().map_or(NONE, text);
            if is_text(&mode, &ctx.mode)
                && cell_eq(&generation, &int(ctx.generation))
                && cell_eq(&pass, &pass_now)
            {
                counted = true;
                break;
            }
            if proxy && !is_text(&mode, &ctx.mode) {
                counted = match &finished {
                    Cell::Text(t) => t.as_str() >= ctx.receipt_after.as_str(),
                    Cell::Blob(_) => {
                        let message = "'>=' not supported between instances of 'bytes' and 'str'";
                        return Err(type_error(message));
                    }
                    _ => false,
                };
                if counted {
                    break;
                }
            }
        }
        if counted {
            tasks.insert([settlement, street], proxy);
        }
    }
    Ok((dtek, yasno, tasks))
}

/// One percent figure: `round(100 * part / whole, 1) if whole else 0.0`.
fn percent(part: usize, whole: usize) -> PyValue {
    let share = match whole {
        0 => 0.0,
        _ => logs_rs::port::api::round1(100.0 * part as f64 / whole as f64),
    };
    PyValue::Float(share)
}

impl<M: GroupSweepManager> KyivGroupSweep<M> {
    /// `KyivGroupSweep(manager)`: creates the three tables, the newer settings column and the
    /// default settings row in one transaction.
    pub fn new(manager: Arc<M>, db: Arc<Database>, options: Options) -> Result<Arc<Self>, PyError> {
        db.transaction(|conn| {
            for statement in SCHEMA {
                conn.execute(statement, []).map_err(sql)?;
            }
            let columns = rows::<6>(conn, "PRAGMA table_info(kyiv_group_sweep_settings)", [])?;
            if !columns.iter().any(|c| is_text(&c[1], "last_http_finished_at")) {
                let add = "ALTER TABLE kyiv_group_sweep_settings ADD COLUMN last_http_finished_at TEXT";
                conn.execute(add, []).map_err(sql)?;
            }
            let row = "INSERT OR IGNORE INTO kyiv_group_sweep_settings(id,enabled,delay_seconds) VALUES(1,1,1.0)";
            conn.execute(row, []).map_err(sql).map(drop)
        })?;
        let (wake, mem) = (Mutex::new(Event::new()), Mutex::new(Memory::default()));
        Ok(Arc::new_cyclic(|me| KyivGroupSweep {
            manager,
            db,
            options,
            me: me.clone(),
            wake,
            mem,
        }))
    }

    fn mem(&self) -> MutexGuard<'_, Memory> {
        lock(&self.mem)
    }

    fn now(&self) -> Naive {
        (self.options.now)()
    }

    fn event(&self) -> Arc<Event> {
        Arc::clone(&lock(&self.wake))
    }

    fn live(&self) -> Option<Dict> {
        let live = self.mem().live.clone();
        live.map(|s| lock(&s).clone())
    }

    /// `settings()`.
    pub fn settings(&self) -> Result<Config, PyError> {
        let query = "SELECT enabled,delay_seconds FROM kyiv_group_sweep_settings WHERE id=1";
        let row = one::<2>(&self.db, query, [])?;
        let [enabled, delay] =
            row.ok_or_else(|| type_error("'NoneType' object is not subscriptable"))?;
        Ok(Config {
            enabled: enabled.truthy(),
            delay_seconds: delay.float()?,
        })
    }

    /// `configure(enabled=..., delay_seconds=...)`; `Null` is an omitted (or `None`) argument.
    pub fn configure(&self, enabled: &PyValue, delay_seconds: &PyValue) -> Result<(), PyError> {
        if is_none(enabled) && is_none(delay_seconds) {
            return Err(PyError::new("ValueError", NO_SETTINGS));
        }
        if !is_none(enabled) && !matches!(enabled, PyValue::Bool(_)) {
            return Err(PyError::new("ValueError", BAD_SWITCH));
        }
        let seconds = match delay_seconds {
            PyValue::Null => None,
            PyValue::Int(PyInt::Small(i)) => Some(*i as f64),
            PyValue::Int(PyInt::Big(t)) if t.parse::<f64>().is_ok_and(f64::is_infinite) => {
                return Err(PyError::new(
                    "OverflowError",
                    "int too large to convert to float",
                ));
            }
            PyValue::Float(x) => Some(*x),
            _ => return Err(PyError::new("ValueError", BAD_DELAY)),
        };
        if seconds.is_some_and(|x| !x.is_finite() || !(1.0..=600.0).contains(&x)) {
            return Err(PyError::new("ValueError", BAD_DELAY));
        }
        self.db.transaction(|conn| {
            if let PyValue::Bool(on) = enabled {
                let update = "UPDATE kyiv_group_sweep_settings SET enabled=? WHERE id=1";
                conn.execute(update, [i64::from(*on)]).map_err(sql)?;
            }
            if let Some(seconds) = seconds {
                let update = "UPDATE kyiv_group_sweep_settings SET delay_seconds=? WHERE id=1";
                conn.execute(update, [seconds]).map_err(sql)?;
            }
            Ok(())
        })?;
        self.wake()
    }

    fn enabled(&self) -> Result<bool, PyError> {
        let Some(source) = self.manager.source() else {
            return Ok(false);
        };
        Ok(source.enabled
            && source.adapter == "dtek"
            && self.manager.sweep_enabled()
            && self.settings()?.enabled
            && self.manager.settings().group_lookup_enabled)
    }

    /// `_read()`: the saved state over `_empty()`.
    pub fn read_state(&self) -> Result<Dict, PyError> {
        let row = one::<1>(
            &self.db,
            "SELECT payload_json FROM kyiv_group_sweep WHERE id=1",
            [],
        )?;
        row.map_or_else(|| Ok(empty()), |[payload]| merged(&payload))
    }

    /// `_active(job)`: DTEK protection must not stop the independent provider; an operator
    /// pause, a disabled source or a stop still stops its next HTTP.
    pub fn active(job: &SweepJob) -> bool {
        matches!(job.state.as_str(), "running" | "waiting")
            || (job.state == "paused" && job.paused_reason.as_deref() == Some("provider_failures"))
    }

    fn authorized(&self, state: &Dict) -> Result<bool, PyError> {
        if !self.enabled()? || self.mem().closing || self.manager.stopping() {
            return Ok(false);
        }
        let unfinished = is_none(at(state, "pass_finished_at"));
        for (mode, generation) in owners(state, "items")? {
            let jobs = self.manager.jobs()?;
            let Some(job) = jobs
                .get(&mode)
                .filter(|j| py_eq(&int(j.generation), &generation))
            else {
                continue;
            };
            // A one-shot missing pass can finish on DTEK before this worker; normal completion
            // keeps its generation, an explicit stop changes it.
            if Self::active(job) || (unfinished && job.state == "idle" && job.last_pass.is_some()) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn eligible(&self, state: &Shared, place: (&str, &str), claim: bool) -> Result<bool, PyError> {
        let snapshot = lock(state).clone();
        if !self.owns_lease()? || !self.authorized(&snapshot)? {
            return Ok(false);
        }
        let pending = snapshot.get("pending").filter(|p| p.truthy());
        let task = match pending {
            Some(p) => get(p, "task")?.filter(|t| t.truthy()).cloned(),
            None => None,
        };
        if let Some(task) = task {
            let jobs = self.manager.jobs()?;
            let job = match item(&task, "mode")? {
                PyValue::Str(mode) => jobs.get(mode),
                _ => None,
            };
            let fits = match job {
                Some(job) => {
                    let pass = job.pass_started_at.as_deref().map_or(NONE, text);
                    py_eq(&int(job.generation), item(&task, "generation")?)
                        && py_eq(&pass, item(&task, "pass_started_at")?)
                        && Self::active(job)
                }
                None => false,
            };
            if !fits {
                return Ok(false);
            }
            if claim {
                let place = [
                    text(SOURCE),
                    item(&task, "settlement")?.clone(),
                    item(&task, "street")?.clone(),
                ];
                let query = "SELECT token FROM address_sweep_task_claims
                        WHERE source_id=? AND settlement=? AND street=?";
                let claim = self.db.read(|conn| {
                    py_sqlite::prepare(conn, query)?
                        .execute(&PyValue::List(place.into()))?
                        .next_row()
                })?;
                let claim = claim.and_then(|row| row.first().and_then(|c| Cell::of(c.into())));
                let token = get(&task, "token")?.cloned().unwrap_or(NONE);
                if !claim.is_some_and(|c| cell_eq(&c, &token)) {
                    return Ok(false);
                }
            }
        }
        if self.manager.street_covered(place.0, place.1)? {
            return Ok(false);
        }
        let keys = self.manager.catalog_membership()?.and_then(|m| m.keys);
        Ok(keys.is_some_and(|keys| keys.contains(&(place.0.to_string(), place.1.to_string()))))
    }

    /// `lambda: self._eligible(state, settlement, street)` as a `bool` callback: an error it
    /// raises is kept and raised once the lookup returns.
    fn eligible_for(&self, shared: &Shared, settlement: &str, street: &str) -> Eligible {
        let raised: Arc<Mutex<Option<PyError>>> = Arc::default();
        let (me, state) = (self.me.clone(), Arc::clone(shared));
        let (place, keep) = (
            (settlement.to_string(), street.to_string()),
            Arc::clone(&raised),
        );
        let check = move || match me
            .upgrade()
            .map(|s| s.eligible(&state, (&place.0, &place.1), true))
        {
            Some(Ok(ok)) => ok,
            Some(Err(e)) => {
                lock(&keep).get_or_insert(e);
                false
            }
            None => false,
        };
        (Arc::new(check), raised)
    }

    /// `status()`.
    pub fn status(&self) -> Result<PyValue, PyError> {
        let mut state = match self.live() {
            Some(state) => state,
            None => self.read_state()?,
        };
        let adoptable = self.adoptable_owners()?;
        if !adoptable.is_empty() {
            if !owners_match(&state, &adoptable)? {
                state = empty();
                state.insert("owners".into(), PyValue::Dict(adoptable));
            } else {
                let mut merged = owners(&state, "get")?;
                merged.extend(adoptable);
                state.insert("owners".into(), PyValue::Dict(merged));
            }
        }
        if !self.enabled()? {
            update!(&mut state, "state" => text("disabled"), "phase" => NONE);
        } else if !self.authorized(&state)? {
            let name = if self.jobs_paused()? {
                "paused"
            } else {
                "idle"
            };
            update!(&mut state, "state" => text(name), "phase" => NONE);
        } else if matches!(at(&state, "state"), PyValue::Str(s) if s == "idle" || s == "paused") {
            update!(&mut state, "state" => text("running"), "phase" => NONE);
        }
        if !is_none(at(&state, "pending")) {
            let street = item(at(&state, "pending"), "street")?.clone();
            state.insert("cursor_street".into(), street);
        }
        let mut out = pairs([("enabled", PyValue::Bool(self.enabled()?))]);
        for key in PUBLIC_FIELDS.split_whitespace() {
            out.insert(key.into(), at(&state, key).clone());
        }
        let current = self.mem().current.clone();
        let current = current.map_or(NONE, |(street, building)| {
            let building = building.as_deref().map_or(NONE, text);
            PyValue::Dict(pairs([("street", text(&street)), ("building", building)]))
        });
        out.insert("current".into(), current);
        out.insert("settings".into(), self.settings()?.to_py());
        out.insert("coverage".into(), PyValue::Dict(self.coverage()?));
        let mut modes = Vec::new();
        for mode in self.manager.jobs()?.keys() {
            if self.controls_mode(mode)? {
                modes.push(text(mode));
            }
        }
        out.insert("modes".into(), PyValue::List(modes));
        Ok(PyValue::Dict(out))
    }

    /// `coverage()`: the houses with a DTEK head and with a valid proxy hint, and the streets
    /// each provider finished in the current pass window; cached for 60 s per pass signature.
    pub fn coverage(&self) -> Result<Dict, PyError> {
        let stamp = self.manager.monotonic();
        let now = iso_of(self.now());
        let jobs: Vec<SweepJob> = self.manager.jobs()?.into_values().collect();
        let started = |j: &&SweepJob| j.pass_started_at.as_deref().is_some_and(|s| !s.is_empty());
        let mut current: Vec<SweepJob> = jobs.iter().filter(started).cloned().collect();
        if current.is_empty() {
            let latest = jobs
                .iter()
                .filter_map(SweepJob::last_started)
                .max()
                .map(str::to_string);
            for job in jobs.iter().filter(|j| {
                j.last_started()
                    .is_some_and(|s| Some(s) == latest.as_deref())
            }) {
                current.push(SweepJob {
                    pass_started_at: latest.clone(),
                    ..job.clone()
                });
            }
        }
        let mut contexts = Vec::new();
        for job in &current {
            contexts.push(self.manager.params(job, self.now())?);
        }
        if let Some((at, result, cached)) = &self.mem().coverage
            && stamp - at < 60.0
            && *cached == contexts
        {
            return Ok(result.clone());
        }
        let passes = contexts.iter().map(|c| c.pass.clone());
        let floor = passes.min().unwrap_or(Some(now.clone()));
        let (dtek, yasno, tasks) = self
            .db
            .snapshot_read(|conn| coverage_rows(conn, &now, floor.as_deref(), &contexts))?;
        let total = dtek.union(&yasno).count();
        let only = yasno.difference(&dtek).count();
        let proxy = tasks.values().filter(|p| **p).count();
        let count = |n: usize| int(n as i64);
        let mut result = Dict::new();
        update!(&mut result, "dtek_houses" => count(dtek.len()), "yasno_houses" => count(yasno.len()),
            "yasno_only_houses" => count(only), "shared_houses" => count(dtek.intersection(&yasno).count()),
            "total_houses" => count(total), "contribution_percent" => percent(only, total),
            "counted_at" => text(&now), "dtek_streets" => count(tasks.len() - proxy),
            "yasno_streets" => count(proxy), "total_streets" => count(tasks.len()),
            "task_contribution_percent" => percent(proxy, tasks.len()));
        self.mem().coverage = Some((stamp, result.clone(), contexts));
        Ok(result)
    }

    fn renew_lease(&self) -> Result<(), LookupError> {
        let (token, live) = {
            let mem = self.mem();
            (mem.lease_token.clone(), mem.live.clone())
        };
        if let Some(token) = token {
            let until = iso_after(self.now(), LEASE_SECONDS)?;
            let renew = "UPDATE kyiv_group_sweep SET lease_until=?
                    WHERE id=1 AND lease_token=?";
            let updated = self
                .db
                .transaction(|conn| conn.execute(renew, params![until, token]).map_err(sql))?;
            if updated == 0 {
                return Err(aborted("worker lease lost"));
            }
        }
        let Some(live) = live else {
            return Ok(());
        };
        let token = task_token(&lock(&live))?;
        if let Some(token) = token {
            let renewed = match &token {
                PyValue::Str(t) => self.manager.coordination().renew(t, 120.0)?,
                _ => false,
            };
            if !renewed {
                set_token(&mut lock(&live), NONE);
                return Err(aborted("street assignment lost"));
            }
        }
        Ok(())
    }

    fn owns_lease(&self) -> Result<bool, PyError> {
        let Some(token) = self.mem().lease_token.clone() else {
            return Ok(true);
        };
        let row = one::<1>(
            &self.db,
            "SELECT lease_token FROM kyiv_group_sweep WHERE id=1",
            [],
        )?;
        Ok(row.is_some_and(|[c]| is_text(&c, &token)))
    }

    /// `_release_assignment(state, success=...)`: abandons (`None`) or finishes the street
    /// claim, unless another process replaced this worker's lease and may own it now.
    fn release_assignment(&self, state: &Shared, success: Option<bool>) -> Result<(), PyError> {
        if !self.owns_lease()? {
            return Ok(());
        }
        let token = task_token(&lock(state))?;
        if let Some(token) = token {
            if let PyValue::Str(token) = &token {
                let coordination = self.manager.coordination();
                match success {
                    None => coordination.abandon(token).map(drop)?,
                    Some(success) => coordination.finish(token, success).map(drop)?,
                }
            }
            set_token(&mut lock(state), NONE);
        }
        Ok(())
    }

    /// `_request_pacer()` on entry: waits out the delay since the last request of any worker
    /// (the shared settings row) and renews the leases.
    async fn pace(&self) -> Result<(), LookupError> {
        let query = "SELECT last_http_finished_at FROM kyiv_group_sweep_settings WHERE id=1";
        if let Some([cell]) = one::<1>(&self.db, query, [])?.filter(|[c]| c.truthy()) {
            let stamp = stamp_of(Cell::to_value(&cell))?.unwrap_or_default();
            let elapsed = -minus(parse_time(&stamp)?, self.now())?;
            let finished = self.manager.monotonic() - if elapsed > 0.0 { elapsed } else { 0.0 };
            let mut mem = self.mem();
            let base = mem
                .last_http_finished
                .filter(|v| *v != 0.0)
                .unwrap_or(f64::NEG_INFINITY);
            mem.last_http_finished = Some(if finished > base { finished } else { base });
        }
        loop {
            let last = self.mem().last_http_finished;
            let Some(last) = last else {
                break;
            };
            if !self.live_authorized()? {
                return Err(aborted(PAUSED));
            }
            let remaining = last + self.settings()?.delay_seconds - self.manager.monotonic();
            if remaining <= 0.0 {
                break;
            }
            self.renew_lease()?;
            // Fake clocks stay usable here; the event wakes real waits when settings or
            // operator controls change.
            let wake = self.event();
            tokio::select! {
                biased;
                () = self.manager.sleep(remaining.min(RECHECK_SECONDS as f64)) => {}
                () = wake.wait() => {}
            }
            self.event().set(false);
        }
        if !self.live_authorized()? {
            return Err(aborted(PAUSED));
        }
        self.renew_lease()
    }

    fn live_authorized(&self) -> Result<bool, PyError> {
        self.live()
            .map_or(Ok(false), |state| self.authorized(&state))
    }

    /// `_request_pacer()` on exit, also after errors and cancellation (whose write error is
    /// dropped: a dropped future cannot raise).
    fn paced(&self) -> Result<(), PyError> {
        self.mem().last_http_finished = Some(self.manager.monotonic());
        let stamp = py_datetime::Aware {
            local: self.now(),
            offset: 0,
        }
        .iso();
        let update = "UPDATE kyiv_group_sweep_settings SET last_http_finished_at=? WHERE id=1";
        self.db
            .transaction(|conn| conn.execute(update, [stamp]).map_err(sql))
            .map(drop)
    }

    /// `controls_mode(mode)`: an idle one-shot DTEK job can still own an unfinished proxy pass.
    pub fn controls_mode(&self, mode: &str) -> Result<bool, PyError> {
        let state = match self.live() {
            Some(state) => state,
            None => self.read_state()?,
        };
        let jobs = self.manager.jobs()?;
        let Some(job) = jobs.get(mode) else {
            return Ok(false);
        };
        let query = "SELECT generation FROM kyiv_group_sweep_controls WHERE mode=?";
        let row = one::<1>(&self.db, query, [mode])?;
        let generation = int(job.generation);
        let saved = || -> Result<PyValue, PyError> {
            Ok(owners(&state, "get")?.get(mode).cloned().unwrap_or(NONE))
        };
        let captured = match row {
            Some([cell]) => cell_eq(&cell, &generation),
            None => py_eq(&saved()?, &generation),
        };
        Ok(captured && (!py_eq(&saved()?, &generation) || is_none(at(&state, "pass_finished_at"))))
    }

    /// `_claim()`: the saved state, and a new lease token unless another worker holds an
    /// unexpired lease (`None`).
    pub fn claim(&self) -> Result<(Option<String>, Dict), PyError> {
        let now = self.now();
        self.db.transaction(|conn| {
            let query =
                "SELECT payload_json,lease_token,lease_until FROM kyiv_group_sweep WHERE id=1";
            let row = rows::<3>(conn, query, [])?.into_iter().next();
            let state = match &row {
                Some([payload, _, _]) => merged(payload)?,
                None => empty(),
            };
            if let Some([_, lease, until]) = &row
                && lease.truthy()
                && seconds_until(until.to_value(), self.now())? > 0.0
            {
                return Ok((None, state));
            }
            let token = (self.options.token)();
            let payload = kd_db_rs::port::api::dumps(&PyValue::Dict(state.clone()))?;
            let insert = "INSERT INTO kyiv_group_sweep VALUES(1,?,?,?) ON CONFLICT(id)
                DO UPDATE SET lease_token=excluded.lease_token,lease_until=excluded.lease_until";
            let until = iso_after(now, LEASE_SECONDS)?;
            conn.execute(insert, params![payload, token, until])
                .map_err(sql)?;
            Ok((Some(token), state))
        })
    }

    /// `_release(token, state)`: drops the lease, saving `state` (with `updated_at`) unless it is
    /// `None`.
    pub fn release(&self, token: &str, state: Option<&mut Dict>) -> Result<(), PyError> {
        self.db.transaction(|conn| {
            let Some(state) = state else {
                let update = "UPDATE kyiv_group_sweep SET lease_token=NULL,lease_until=NULL WHERE id=1 AND lease_token=?";
                return conn.execute(update, [token]).map_err(sql).map(drop);
            };
            state.insert("updated_at".into(), text(&iso_of(self.now())));
            let payload = kd_db_rs::port::api::dumps(&PyValue::Dict(state.clone()))?;
            let update = "UPDATE kyiv_group_sweep SET payload_json=?,lease_token=NULL,lease_until=NULL
                    WHERE id=1 AND lease_token=?";
            conn.execute(update, params![payload, token]).map_err(sql).map(drop)
        })
    }

    /// `_known_houses(settlement, street)`: the store's cached keys and the buildings of the
    /// hint cache, subscriptions and integration addresses (`Err` for a stored non-text one).
    fn known_houses(&self, settlement: &str, street: &str) -> Result<HashSet<String>, PyError> {
        let mut known: HashSet<String> = self
            .manager
            .cached_building_keys(settlement, street)?
            .into_iter()
            .collect();
        let mut bytes = false;
        self.db.snapshot_read(|conn| {
            for table in [
                "address_group_lookup_cache",
                "address_subscriptions",
                "integration_addresses",
            ] {
                let query = format!(
                    "SELECT building FROM {table} WHERE source_id=? AND settlement=? AND street=?"
                );
                for [building] in rows::<1>(conn, &query, [SOURCE, settlement, street])? {
                    match building {
                        Cell::Text(t) => drop(known.insert(t)),
                        _ => bytes = true,
                    }
                }
            }
            Ok(())
        })?;
        match bytes {
            true => Err(type_error(
                "'<' not supported between instances of 'bytes' and 'str'",
            )),
            false => Ok(known),
        }
    }

    /// `_completion(pending)`: (complete, conflict). Complete when the saved reference and every
    /// known house were verified through the proxy and their hints are still current; a
    /// conflict when a DTEK response confirms another group.
    fn completion(&self, pending: &PyValue) -> Result<(bool, bool), PyError> {
        let (settlement, street) = place_of(pending)?;
        let known = self.known_houses(&settlement, &street)?;
        let complete = get(pending, "complete_reference")?.is_some_and(PyValue::truthy)
            && item(pending, "reference")?.truthy()
            && {
                let reference = hashable(item(pending, "reference")?)?;
                let verified = hashable(item(pending, "verified")?)?;
                let has = |name: &PyValue| verified.iter().any(|v| py_ops::py_eq_item(v, name));
                reference.iter().all(has) && known.iter().all(|n| has(&text(n)))
            };
        if !complete {
            return Ok((false, false));
        }
        let reference = item(pending, "reference")?;
        let groups = get(pending, "resolved_groups")?
            .cloned()
            .unwrap_or(PyValue::Dict(Dict::new()));
        let stale = self.db.snapshot_read(|conn| {
            for building in py_ops::iterate(reference)?.iter() {
                let key = [SOURCE, &settlement, &street, &string(building)?].map(String::from);
                let current = match cached_group_at(conn, &key, self.now())? {
                    Some(hint @ GroupHint::Proxy { .. }) => {
                        get(&groups, &key[3])? == Some(&text(hint.group()))
                    }
                    _ => false,
                };
                if !current {
                    // A saved checkpoint can outlive the cache or be superseded while paused:
                    // it is not evidence of current coverage.
                    return Ok(true);
                }
            }
            Ok(false)
        })?;
        if stale {
            return Ok((false, false));
        }
        for (building, record) in self.manager.building_responses(&settlement, &street)? {
            let raw = py_ops::or_dict(get(&record, "raw")?, "get")?;
            let data = match raw.get("data") {
                Some(data) => get(data, &building)?.cloned(),
                None => None,
            };
            let values = match data.filter(PyValue::truthy) {
                Some(entry @ PyValue::Dict(_)) => get(&entry, "sub_type_reason")?.cloned(),
                _ => None,
            };
            let mut confirmed: Vec<&str> = Vec::new();
            if let Some(PyValue::List(values)) = &values {
                for value in values {
                    let group = if let PyValue::Str(s) = value {
                        py_text::strip(s)
                    } else {
                        ""
                    };
                    if !group.is_empty() && !confirmed.contains(&group) {
                        confirmed.push(group);
                    }
                }
            }
            if confirmed.is_empty() {
                continue;
            }
            let conflict = confirmed.len() > 1
                || match get(&groups, &building)? {
                    Some(PyValue::Str(g)) => !confirmed.contains(&g.as_str()),
                    Some(v @ (PyValue::List(_) | PyValue::Dict(_))) => {
                        return Err(type_error(format!("unhashable type: '{}'", v.type_name())));
                    }
                    _ => true,
                };
            if conflict {
                // Keeping DTEK precedence while skipping it forever would freeze an old group:
                // a conflict needs a new DTEK check.
                return Ok((false, true));
            }
        }
        Ok((true, false))
    }

    /// `_capture_controls()`: records which DTEK passes authorize the companion (the address
    /// service's street sweep calls it when an operator starts or resumes a job).
    pub fn capture_controls(&self) -> Result<(), PyError> {
        let jobs = self.manager.jobs()?;
        let active = jobs.iter().filter(|(_, job)| Self::active(job));
        let owners: Vec<(&String, i64)> = active.map(|(m, job)| (m, job.generation)).collect();
        if owners.is_empty() {
            return Ok(());
        }
        let upsert = "INSERT INTO kyiv_group_sweep_controls VALUES(?,?)
                    ON CONFLICT(mode) DO UPDATE SET generation=excluded.generation";
        self.db.transaction(|conn| {
            for (mode, generation) in &owners {
                conn.execute(upsert, params![mode, generation])
                    .map_err(sql)?;
            }
            Ok(())
        })
    }

    /// `_adoptable_owners()`: the active jobs' generations, and captured generations of jobs
    /// that went idle after a finished pass.
    pub fn adoptable_owners(&self) -> Result<Dict, PyError> {
        let jobs = self.manager.jobs()?;
        let active = jobs.iter().filter(|(_, job)| Self::active(job));
        let mut owners: Dict = active
            .map(|(m, job)| (m.clone(), int(job.generation)))
            .collect();
        let query = "SELECT mode,generation FROM kyiv_group_sweep_controls";
        for [mode, generation] in self.db.read(|conn| rows::<2>(conn, query, []))? {
            let (Cell::Text(mode), Some(generation)) = (mode, Cell::to_value(&generation)) else {
                continue;
            };
            if let Some(job) = jobs.get(&mode)
                && py_eq(&int(job.generation), &generation)
                && job.state == "idle"
                && job.last_pass.is_some()
            {
                owners.insert(mode, generation);
            }
        }
        Ok(owners)
    }

    fn jobs_paused(&self) -> Result<bool, PyError> {
        Ok(self.manager.jobs()?.values().any(|j| j.state == "paused"))
    }

    fn forget_step(&self) {
        let mut mem = self.mem();
        (mem.live, mem.lease_token) = (None, None);
    }

    /// `step()`: one bounded operation (a pass transition, a street's discovery or one house).
    pub async fn step(&self) -> Result<Option<Decision>, PyError> {
        if self.mem().closing {
            return Ok(None);
        }
        let (token, state) = self.claim()?;
        let Some(token) = token else {
            return Ok(Decision::wait(int(RECHECK_SECONDS)));
        };
        let shared: Shared = Arc::new(Mutex::new(state));
        {
            let mut mem = self.mem();
            (mem.live, mem.lease_token) = (Some(Arc::clone(&shared)), Some(token.clone()));
        }
        let mut guard = StepGuard {
            sweep: self,
            state: Arc::clone(&shared),
            token: Some(token.clone()),
        };
        let step = Box::pin(self.step_inner(&shared));
        let outcome = logs_rs::port::api::Purpose(Some(PURPOSE), step).await;
        guard.token = None;
        let mut keep = true;
        let result = match outcome {
            Ok(decision) => Ok(decision),
            Err(e) if e.class() == CANCELLED => {
                keep = false;
                let cancelled = Err(PyError::new(CANCELLED, e.message().to_string()));
                self.release_assignment(&shared, None).and(cancelled)
            }
            Err(e) if e.class() == ABORTED => self
                .release_assignment(&shared, None)
                .map(|()| Decision::act("interrupted")),
            Err(_) => {
                (self.options.log)(FAILED);
                self.backoff(&shared).map(|()| Decision::wait(int(60)))
            }
        };
        self.mem().current = None;
        let mut state = lock(&shared).clone();
        let released = self.release(&token, keep.then_some(&mut state));
        self.forget_step();
        released.and(result)
    }

    fn backoff(&self, shared: &Shared) -> Result<(), PyError> {
        self.release_assignment(shared, Some(false))?;
        let mut state = lock(shared);
        let (errors, until) = (bump(&state, "errors")?, iso_after(self.now(), 60)?);
        update!(&mut state, "errors" => errors, "phase" => text("backoff"),
            "last_error" => text(BACKOFF_ERROR), "backoff_until" => text(&until), "pending" => NONE);
        Ok(())
    }

    async fn step_inner(&self, shared: &Shared) -> Result<Option<Decision>, LookupError> {
        let st = || lock(shared);
        if !self.enabled()? {
            self.release_assignment(shared, None)?;
            update!(&mut st(), "state" => text("disabled"), "phase" => NONE);
            return Ok(None);
        }
        let active = self.adoptable_owners()?;
        if !active.is_empty() {
            let snapshot = st().clone();
            if !owners_match(&snapshot, &active)? {
                self.release_assignment(shared, None)?;
                let mut state = st();
                state.extend(empty());
                state.insert("owners".into(), PyValue::Dict(active));
            } else if let Some(PyValue::Dict(owners)) = st().get_mut("owners") {
                owners.extend(active);
            }
        }
        let snapshot = st().clone();
        if !self.authorized(&snapshot)? {
            self.release_assignment(shared, None)?;
            let name = if self.jobs_paused()? {
                "paused"
            } else {
                "idle"
            };
            update!(&mut st(), "state" => text(name), "phase" => NONE);
            return Ok(None);
        }
        if self.manager.backfill_pending() {
            update!(&mut st(), "state" => text("running"), "phase" => text("starting"));
            return Ok(Decision::wait(int(1)));
        }
        let backoff = || Some(at(&snapshot, "backoff_until").clone());
        if seconds_until(backoff(), self.now())? > 0.0 {
            st().insert("phase".into(), text("backoff"));
            return Ok(Decision::wait(recheck_min(seconds_until(
                backoff(),
                self.now(),
            )?)));
        }
        if is_none(at(&snapshot, "pass_started_at")) {
            let started = text(&iso_of(self.now()));
            update!(&mut st(), "state" => text("running"), "pass_started_at" => started);
        }
        update!(&mut st(), "state" => text("running"), "phase" => NONE, "next_pass_at" => NONE);
        let Some(keys) = self.manager.catalog_membership()?.and_then(|m| m.keys) else {
            st().insert("phase".into(), text("waiting_catalog"));
            return Ok(Decision::wait(int(RECHECK_SECONDS)));
        };
        let mut pending = st().get("pending").cloned().unwrap_or(NONE);
        if pending.truthy() {
            let (settlement, street) = place_of(&pending)?;
            if !self.eligible(shared, (&settlement, &street), false)? {
                self.release_assignment(shared, None)?;
                st().insert("pending".into(), NONE);
                pending = NONE;
            }
        }
        if pending.truthy() {
            let (settlement, street) = place_of(&pending)?;
            if !keys.contains(&(settlement.clone(), street.clone())) {
                self.release_assignment(shared, None)?;
                update!(&mut st(), "cursor_settlement" => text(&settlement),
                    "cursor_street" => text(&street), "cursor_building" => NONE, "pending" => NONE);
                return Ok(Decision::act("skip"));
            }
        }
        if is_none(&pending) {
            let Some(task) = self.manager.proxy_task()? else {
                return Ok(self.no_task(shared)?);
            };
            let mut state = st();
            if at(&state, "pass_finished_at").truthy() {
                let (owners, started) = (at(&state, "owners").clone(), text(&iso_of(self.now())));
                state.extend(empty());
                update!(&mut state, "owners" => owners, "pass_started_at" => started, "state" => text("running"));
            }
            let (settlement, street) = (text(&task.settlement), text(&task.street));
            let mut fresh = pairs([
                ("settlement", settlement),
                ("street", street),
                ("task", task.to_py()),
            ]);
            update!(&mut fresh, "houses" => NONE, "verified" => PyValue::List(Vec::new()),
                "reference" => PyValue::List(Vec::new()), "resolved_groups" => PyValue::Dict(Dict::new()));
            pending = PyValue::Dict(fresh);
            state.insert("pending".into(), pending.clone());
        }
        if let Some(task) = get(&pending, "task")?.filter(|t| t.truthy()) {
            if get(task, "token")?.is_none_or(is_none)
                && let Some(decision) = self.claim_street(shared, &pending, task)?
            {
                return Ok(decision);
            }
            self.renew_lease()?;
        }
        let pending = st().get("pending").cloned().unwrap_or(NONE);
        if is_none(item(&pending, "houses")?) {
            return self.discover(shared).await;
        }
        let (settlement, street) = place_of(&pending)?;
        if item(&pending, "houses")?.truthy() {
            return self
                .check_house(shared, &pending, &settlement, &street)
                .await;
        }
        let me = self.me.upgrade().ok_or_else(|| PyError::new(CANCELLED, ""))?;
        let pending_copy = pending.clone();
        let work: Box<dyn FnOnce() -> Result<(bool, bool), PyError> + Send> =
            Box::new(move || me.completion(&pending_copy));
        let (complete, conflict) = self
            .manager
            .run_store_work(StoreWork::Completion, work)
            .await??;
        if !self.eligible(shared, (&settlement, &street), true)? {
            self.release_assignment(shared, None)?;
            return Ok(Decision::act("interrupted"));
        }
        if conflict {
            let message = format!(
                "Групи YASNO потребують підтвердження ДТЕК; вулицю передано на перевірку: {street}"
            );
            let errors = bump(&st(), "errors")?;
            update!(&mut st(), "errors" => errors, "last_error" => text(&message));
        }
        self.release_assignment(shared, Some(complete))?;
        let done = bump(&st(), "streets_done")?;
        update!(&mut st(), "cursor_settlement" => text(&settlement), "cursor_street" => text(&street),
            "cursor_building" => NONE, "pending" => NONE, "streets_done" => done);
        Ok(Decision::act("street_finished"))
    }

    /// The claim of an assigned street without a token: `Some` decision when it is busy or done.
    fn claim_street(
        &self,
        shared: &Shared,
        pending: &PyValue,
        task: &PyValue,
    ) -> Result<Option<Option<Decision>>, PyError> {
        let (settlement, street) = place_of(pending)?;
        let mode = string(item(task, "mode")?)?;
        let pass = string(item(task, "pass_started_at")?)?;
        let generation = item(task, "generation")?.py_int()?.saturating_i64();
        let assignment = Assignment {
            provider: "proxy",
            mode: &mode,
            generation,
            pass_started_at: &pass,
            lease_seconds: 120.0,
            valid_after: None,
        };
        let coordination = self.manager.coordination();
        match coordination.claim(SOURCE, &settlement, &street, &assignment)? {
            Claim::Busy => Ok(Some(Decision::wait(int(1)))),
            Claim::Done => {
                let done = bump(&lock(shared), "streets_done")?;
                update!(&mut lock(shared), "pending" => NONE, "streets_done" => done);
                Ok(Some(Decision::act("street_finished")))
            }
            Claim::Claimed(token) => {
                set_token(&mut lock(shared), text(&token));
                Ok(None)
            }
        }
    }

    /// The end of a pass, or the wait for the next one, when no street is assigned.
    fn no_task(&self, shared: &Shared) -> Result<Option<Decision>, PyError> {
        let jobs = self.manager.jobs()?;
        let running = jobs.values().any(|j| {
            j.state == "running"
                || (j.state == "paused" && j.paused_reason.as_deref() == Some("provider_failures"))
        });
        let next_of = |j: &SweepJob| {
            j.next_pass_at
                .clone()
                .filter(|n| !n.is_empty() && j.state == "waiting")
        };
        let waiting: Vec<String> = jobs.values().filter_map(next_of).collect();
        let next = waiting.iter().min().map_or(NONE, |n| text(n));
        let name = if running || !waiting.is_empty() {
            "waiting"
        } else {
            "idle"
        };
        let mut state = lock(shared);
        update!(&mut state, "state" => text(name), "phase" => NONE, "next_pass_at" => next);
        if !running && !at(&state, "pass_finished_at").truthy() {
            state.insert("pass_finished_at".into(), text(&iso_of(self.now())));
        }
        Ok(match (running, waiting.is_empty()) {
            (true, _) => Decision::wait(int(1)),
            (false, false) => Decision::wait(int(RECHECK_SECONDS)),
            (false, true) => None,
        })
    }

    /// The street's houses: the proxy's list joined with every house already known.
    async fn discover(&self, shared: &Shared) -> Result<Option<Decision>, LookupError> {
        let st = || lock(shared);
        let pending = st().get("pending").cloned().unwrap_or(NONE);
        let (settlement, street) = place_of(&pending)?;
        let (eligible, raised) = self.eligible_for(shared, &settlement, &street);
        let eligible_now = || self.eligible(shared, (&settlement, &street), true);
        self.mem().current = Some((street.clone(), None));
        st().insert("phase".into(), text("requesting"));
        let pacer = Pacer(self);
        let options = DiscoverOptions {
            eligible: Some(&*eligible),
            request_pacer: Some(&pacer),
            request_delay_seconds: self.settings()?.delay_seconds,
            refused: None,
        };
        let found = self
            .manager
            .group_lookup()
            .discover_houses(&settlement, &street, options);
        let found = found.await;
        if let Some(e) = lock(&raised).take() {
            return Err(e.into());
        }
        let (street_id, houses) = match found {
            Err(LookupError::Lookup("_NoExactMatch", _)) => {
                if !eligible_now()? {
                    return Ok(Decision::act("interrupted"));
                }
                self.release_assignment(shared, Some(false))?;
                let mut state = st();
                let (done, errors) = (bump(&state, "streets_done")?, bump(&state, "errors")?);
                let message = format!("Вулиці немає в точному довіднику YASNO: {street}");
                update!(&mut state, "cursor_settlement" => text(&settlement), "cursor_street" => text(&street),
                    "cursor_building" => NONE, "pending" => NONE, "streets_done" => done,
                    "errors" => errors, "last_error" => text(&message));
                return Ok(Decision::act("street_skipped"));
            }
            other => other?,
        };
        if !eligible_now()? {
            return Ok(Decision::act("interrupted"));
        }
        let me = self.me.upgrade().ok_or_else(|| PyError::new(CANCELLED, ""))?;
        let (set, st_name) = (settlement.clone(), street.clone());
        let work: Box<dyn FnOnce() -> Result<HashSet<String>, PyError> + Send> =
            Box::new(move || me.known_houses(&set, &st_name));
        let mut names = self
            .manager
            .run_store_work(StoreWork::KnownHouses, work)
            .await??;
        let mut discovered: IndexMap<String, PyInt> = IndexMap::new();
        for house in houses {
            discovered.insert(house.name, house.id);
        }
        names.extend(discovered.keys().cloned());
        let mut reference: Vec<String> = names.into_iter().collect();
        reference.sort();
        let checked = self
            .manager
            .street_checked_at(&settlement, &street)?
            .is_some();
        let complete = checked || (1..20).contains(&discovered.len());
        let house = |name: &String| {
            let id = discovered
                .get(name)
                .map_or(NONE, |id| PyValue::Int(id.clone()));
            PyValue::Dict(pairs([("name", text(name)), ("id", id)]))
        };
        let houses = PyValue::List(reference.iter().map(house).collect());
        let reference = PyValue::List(reference.iter().map(|n| text(n)).collect());
        let mut state = st();
        if let Some(PyValue::Dict(pending)) = state.get_mut("pending") {
            update!(pending, "street_id" => PyValue::Int(street_id), "reference" => reference,
                "complete_reference" => PyValue::Bool(complete), "houses" => houses);
        }
        state.insert("cursor_building".into(), NONE);
        Ok(Decision::act("discovered"))
    }

    /// One house of the saved queue.
    async fn check_house(
        &self,
        shared: &Shared,
        pending: &PyValue,
        settlement: &str,
        street: &str,
    ) -> Result<Option<Decision>, LookupError> {
        let st = || lock(shared);
        let houses = py_ops::iterate(item(pending, "houses")?)?;
        let house = houses.first().map_or(NONE, |h| h.clone().into_owned());
        let building = string(item(&house, "name")?)?;
        let key: Key = [SOURCE, settlement, street, &building].map(String::from);
        let (eligible, raised) = self.eligible_for(shared, settlement, street);
        self.mem().current = Some((street.to_string(), Some(building.clone())));
        st().insert("phase".into(), text("requesting"));
        let id = item(&house, "id")?;
        let ids = match is_none(id) {
            true => None,
            false => Some((item(pending, "street_id")?, id)),
        };
        let (verified_ids, refused) = match ids {
            None => (None, None),
            Some((PyValue::Int(a), PyValue::Int(b))) => (Some((a.clone(), b.clone())), None),
            Some(_) => (None, Some(PyError::new("ValueError", IDS_ERROR))),
        };
        let pacer = Pacer(self);
        let options = ResolveOptions {
            refresh_after_seconds: Some(REFRESH_SECONDS as f64),
            verified_ids,
            eligible: Some(&*eligible),
            request_pacer: Some(&pacer),
            request_delay_seconds: self.settings()?.delay_seconds,
            refused,
        };
        let result = self.manager.group_lookup().resolve(&key, options).await;
        if let Some(e) = lock(&raised).take() {
            return Err(e.into());
        }
        let result = result?;
        if !self.eligible(shared, (settlement, street), true)? {
            return Ok(Decision::act("interrupted"));
        }
        let query = "SELECT reservation_token,next_allowed_at,last_error
                FROM address_group_lookup_cache WHERE source_id=? AND settlement=? AND street=? AND building=?";
        let lookup = one::<3>(&self.db, query, [&key[0], &key[1], &key[2], &key[3]])?;
        let [reservation, next_allowed, last_error] =
            lookup.unwrap_or([Cell::Null, Cell::Null, Cell::Null]);
        if reservation.truthy() && seconds_until(Cell::to_value(&next_allowed), self.now())? > 0.0 {
            return Ok(Decision::wait(int(1)));
        }
        if let Some(hint) = result {
            // Recheck after network and storage waits; the integration store rereads confirmed
            // DTEK state atomically and gives it precedence over a hint.
            let me = self.me.upgrade().ok_or_else(|| PyError::new(CANCELLED, ""))?;
            let (shared_copy, set, st_name, key_copy) = (
                Arc::clone(shared),
                settlement.to_string(),
                street.to_string(),
                key.clone(),
            );
            let work: Box<dyn FnOnce() -> Result<(), PyError> + Send> = Box::new(
                move || match me.eligible(&shared_copy, (&set, &st_name), true)? {
                    true => me.manager.materialize_reference(&key_copy),
                    false => Ok(()),
                },
            );
            self.manager
                .run_store_work(StoreWork::Materialize, work)
                .await??;
            let found = bump(&st(), "groups_found")?;
            st().insert("groups_found".into(), found);
            let checked = parse_time(hint.checked_at())?;
            let provenance = item(&hint.to_py(), "provenance")?.clone();
            let proxy = matches!(item(&provenance, "name")?, PyValue::Str(n) if n == "YASNO proxy");
            if proxy && -minus(checked, self.now())? <= REFRESH_SECONDS as f64 {
                let mut state = st();
                if let Some(PyValue::Dict(pending)) = state.get_mut("pending") {
                    if let Some(PyValue::List(verified)) = pending.get_mut("verified") {
                        verified.push(text(&building));
                    }
                    let groups = pending.entry("resolved_groups".to_string());
                    if let PyValue::Dict(groups) =
                        groups.or_insert_with(|| PyValue::Dict(Dict::new()))
                    {
                        groups.insert(building.clone(), text(hint.group()));
                    }
                }
            }
        } else {
            let message = format!("Не вдалося визначити точну чергу: {street}, {building}");
            let errors = bump(&st(), "errors")?;
            update!(&mut st(), "errors" => errors, "last_error" => text(&message));
            if is_text(&last_error, "lookup unavailable") {
                let until = iso_after(self.now(), 60)?;
                st().insert("backoff_until".into(), text(&until));
            }
        }
        let checked = bump(&st(), "houses_checked")?;
        let mut state = st();
        update!(&mut state, "houses_checked" => checked, "cursor_building" => text(&building));
        if let Some(PyValue::Dict(pending)) = state.get_mut("pending")
            && let Some(PyValue::List(houses)) = pending.get_mut("houses")
            && !houses.is_empty()
        {
            houses.remove(0);
        }
        Ok(Decision::act("house_checked"))
    }

    /// `wake()`: captures the authorization at once (a fast one-shot DTEK pass can finish while
    /// the companion waits for startup, backfill or an HTTP), then wakes or starts the runner.
    pub fn wake(&self) -> Result<(), PyError> {
        self.capture_controls()?;
        self.wake_after_capture()
    }

    /// `wake_async()`: the capture as store work, then the wake-up.
    pub async fn wake_async(&self) -> Result<(), PyError> {
        let me = self.me.upgrade().ok_or_else(|| PyError::new(CANCELLED, ""))?;
        let work: Box<dyn FnOnce() -> Result<(), PyError> + Send> =
            Box::new(move || me.capture_controls());
        self.manager
            .run_store_work(StoreWork::CaptureControls, work)
            .await??;
        self.wake_after_capture()
    }

    fn wake_after_capture(&self) -> Result<(), PyError> {
        self.event().set(true);
        let mut mem = self.mem();
        mem.woken = true;
        let idle = mem.task.as_ref().is_none_or(|(_, t)| t.is_finished());
        if !mem.started || mem.closing || !idle {
            return Ok(());
        }
        let no_loop = |_| PyError::new("RuntimeError", "no running event loop");
        let handle = tokio::runtime::Handle::try_current().map_err(no_loop)?;
        let Some(me) = self.me.upgrade() else {
            return Ok(());
        };
        mem.tasks += 1;
        let id = mem.tasks;
        mem.woken = false;
        let task = handle.spawn(async move {
            let _guard = RunnerGuard(Arc::downgrade(&me), id);
            // An error ends the runner, as an exception ends the original's task.
            if let Err(e) = me.run_inner(Some(id)).await {
                (me.options.log)(&format!(
                    "Kyiv group sweep stopped on error: {}: {}",
                    e.class, e.message
                ));
            }
        });
        mem.task = Some((id, task));
        Ok(())
    }

    /// `launch()`.
    pub async fn launch(&self) -> Result<(), PyError> {
        {
            let mut mem = self.mem();
            (mem.closing, mem.started) = (false, true);
        }
        let started_at = self.manager.monotonic();
        self.mem().started_at = started_at;
        self.wake_async().await
    }

    /// `shutdown()`: stops the runner and waits for it.
    pub async fn shutdown(&self) {
        {
            let mut mem = self.mem();
            (mem.closing, mem.started, mem.woken) = (true, false, false);
        }
        self.event().set(true);
        let task = self.mem().task.take();
        if let Some((_, task)) = task {
            task.abort();
            let _ = task.await;
        }
        *lock(&self.wake) = Event::new();
    }

    /// Whether the runner is alive (`_task is not None`).
    pub fn running(&self) -> bool {
        self.mem().task.is_some()
    }

    /// `_closing`; the harness ends `run` with it.
    pub fn set_closing(&self, closing: bool) {
        self.mem().closing = closing;
    }

    /// `_run()`: steps until disabled, closing or idle, waiting between them (woken by the event).
    pub async fn run(&self) -> Result<(), PyError> {
        self.run_inner(None).await
    }

    async fn run_inner(&self, task_id: Option<u64>) -> Result<(), PyError> {
        loop {
            {
                let mut mem = self.mem();
                if mem.closing {
                    break;
                }
                mem.woken = false;
            }
            self.event().set(false);
            let delay = self.manager.settings().street_sweep_startup_delay;
            let startup = self.mem().started_at + delay - self.manager.monotonic();
            let decision = match startup > 0.0 {
                true => Decision::wait(recheck_min(startup)),
                false => self.step().await?,
            };
            let Some(decision) = decision else {
                let mut mem = self.mem();
                if mem.woken && !mem.closing {
                    continue;
                }
                if let Some(id) = task_id
                    && mem.task.as_ref().is_some_and(|(tid, _)| *tid == id)
                {
                    mem.task = None;
                }
                return Ok(());
            };
            let seconds = match &decision.seconds {
                Some(PyValue::Int(i)) => i.saturating_i64() as f64,
                Some(PyValue::Float(x)) => *x,
                _ => 0.0,
            };
            if seconds == 0.0 {
                tokio::task::yield_now().await;
                continue;
            }
            let wake = self.event();
            tokio::select! {
                biased;
                () = wake.wait() => {}
                () = (self.options.timer)(seconds.min(RECHECK_SECONDS as f64)) => {}
            }
        }
        Ok(())
    }
}
