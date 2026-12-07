//! The harness export `script` (`src/port.rs`): the Rust twin of
//! `record-env/notifications_twin.py`, which documents the steps, the kinds of arguments and the
//! encoding of results. Test scaffolding, like `tests/`: it lives outside `src/` and is included
//! with `#[path]`. client-db-rs adds its store through [`Extension`] (its own twin loads the
//! Python one the same way).

use super::api::{self, Env, NotificationStore, Record, py};
use address_db_rs::port::api::AddressStore;
use db_rs::port::api::{self as db, Catalog, Clock, Database};
use indexmap::IndexMap;
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::Connection;
use rusqlite::types::Value;
use serde_json::Value as Json;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

const LONG: usize = 300;
const DUMPED: &str = "(tbl_name LIKE 'client\\_%' ESCAPE '\\' OR tbl_name IN ('address_subscriptions','mqtt_accounts'))";

/// The argument kinds of the twin (`any`, `int`, ...).
#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Any,
    Int,
    Str,
    OptStr,
    Dict,
    Page,
    Auth,
}

use Kind::*;

/// A method's keyword arguments: name, kind and whether it is required.
pub type Spec = &'static [(&'static str, Kind, bool)];
/// The methods of a store: name, keyword arguments, and whether others are `**changes`.
pub type Methods = &'static [(&'static str, Spec, bool)];

/// `NOTICE_METHODS` of the twin.
#[rustfmt::skip]
const NOTICE_METHODS: Methods = &[
    ("subscription_streets", &[("source_id", Str, true)], false),
    ("sync_catalog", &[("source_id", Any, true), ("missing_streets", Any, true), ("present_streets", Any, false), ("expected_revision", Page, false)], false),
    ("list", &[("user_id", Int, true), ("unread_only", Any, false), ("limit", Any, false), ("offset", Page, false)], false),
    ("acknowledge", &[("user_id", Int, true), ("notification_id", Int, true)], false),
    ("pending_delivery", &[("channel", Any, true), ("limit", Any, false)], false),
    ("delivery_current", &[("notification_id", Int, true), ("channel", Any, true)], false),
    ("delivery_allowed", &[("notification_id", Int, true), ("channel", Any, true)], false),
    ("claim_delivery", &[("notification_id", Int, true), ("channel", Any, true), ("lease_seconds", Any, false)], false),
    ("release_delivery", &[("notification_id", Int, true), ("channel", Any, true), ("claim_token", OptStr, true)], false),
    ("telegram_blocked_at", &[("user_id", Int, true)], false),
    ("set_telegram_blocked", &[("telegram_id", Any, true), ("blocked", Any, true), ("authorize", Auth, false)], false),
    ("telegram_blocked", &[("notification_id", Int, true), ("claim_token", OptStr, true)], false),
    ("delivery_success", &[("notification_id", Int, true), ("channel", Any, true), ("claim_token", OptStr, false)], false),
    ("delivery_failed", &[("notification_id", Int, true), ("channel", Any, true), ("error", Any, true), ("retry_after", Any, true), ("claim_token", OptStr, false)], false),
    ("establish_import_baseline", &[("subscription_id", Page, true), ("present", Any, true)], false),
];

/// `ADDRESS_METHODS` of the twin.
#[rustfmt::skip]
const ADDRESS_METHODS: Methods = &[
    ("upsert_subscription", &[("settlement", Str, true), ("street", Str, true), ("building", Str, true), ("label", Str, false)], false),
    ("subscription", &[("subscription_id", Int, true)], false),
];

/// A step the script cannot run: the whole script fails.
pub struct Malformed;

/// Why a step gave no result.
pub enum Failure {
    Malformed,
    Py(PyError),
}

impl From<PyError> for Failure {
    fn from(e: PyError) -> Self {
        Failure::Py(e)
    }
}

impl From<Malformed> for Failure {
    fn from(_: Malformed) -> Self {
        Failure::Malformed
    }
}

/// The result of one step.
pub type Step = Result<PyValue, Failure>;

fn fnv64(data: &[u8]) -> String {
    let mut value: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in data {
        value = (value ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{value:016x}")
}

/// A dict of the given items.
pub fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn shrink(text: &str) -> PyValue {
    let n = text.chars().count();
    if n > LONG {
        let hash = PyValue::Str(fnv64(text.as_bytes()));
        return dict([("$len", api::int(n as i64)), ("$fnv", hash)]);
    }
    PyValue::Str(text.to_string())
}

/// `enc` of the twin: long strings shrunk.
pub fn enc(value: &PyValue) -> PyValue {
    match value {
        PyValue::Str(s) => shrink(s),
        PyValue::List(items) => PyValue::List(items.iter().map(enc).collect()),
        PyValue::Dict(map) => PyValue::Dict(map.iter().map(|(k, v)| (k.clone(), enc(v))).collect()),
        other => other.clone(),
    }
}

/// A dict result.
pub fn record(row: Record) -> PyValue {
    enc(&PyValue::Dict(row))
}

/// A list of dicts.
pub fn records(rows: Vec<Record>) -> PyValue {
    PyValue::List(rows.into_iter().map(record).collect())
}

/// A dict or `None`.
pub fn maybe(row: Option<Record>) -> PyValue {
    row.map_or(PyValue::Null, record)
}

/// `enc` of a value SQLite returned.
fn sql(value: &Value) -> PyValue {
    match value {
        Value::Null => PyValue::Null,
        Value::Integer(i) => api::int(*i),
        Value::Real(x) => PyValue::Float(*x),
        Value::Text(s) => shrink(s),
        Value::Blob(data) => {
            let hex: String = data.iter().map(|b| format!("{b:02x}")).collect();
            dict([("$hex", shrink(&hex))])
        }
    }
}

/// `datetime.fromisoformat(text)` as an instant (a naive time is UTC, as `iso` reads it).
fn moment(value: &PyValue) -> Result<jiff::Timestamp, Malformed> {
    let PyValue::Str(text) = value else {
        return Err(Malformed);
    };
    let (local, offset) = py_datetime::fromisoformat(text).ok_or(Malformed)?;
    let utc = local.unix_us() - offset.unwrap_or(0);
    jiff::Timestamp::from_microsecond(utc).map_err(|_| Malformed)
}

/// The twin's `argument`: whether a value has its kind.
fn argument(kind: Kind, value: &PyValue) -> Result<(), Malformed> {
    let ok = match kind {
        Any => true,
        Int => matches!(value, PyValue::Int(PyInt::Small(_))),
        Str => matches!(value, PyValue::Str(_)),
        OptStr => matches!(value, PyValue::Str(_) | PyValue::Null),
        Dict => matches!(value, PyValue::Dict(_)),
        Page => !matches!(value, PyValue::Int(PyInt::Big(_))),
        Auth => match value {
            PyValue::Null => true,
            PyValue::Dict(map) => {
                map.len() == 1
                    && ["raise", "exec"]
                        .iter()
                        .any(|k| matches!(map.get(*k), Some(PyValue::Str(_))))
            }
            _ => false,
        },
    };
    if ok { Ok(()) } else { Err(Malformed) }
}

static NULL: PyValue = PyValue::Null;

/// The checked keyword arguments of one call.
pub struct Args<'a> {
    kwargs: &'a IndexMap<String, PyValue>,
    spec: Spec,
}

impl<'a> Args<'a> {
    /// The twin's `arguments(methods, method, kwargs)`.
    pub fn new(
        methods: Methods,
        method: &str,
        kwargs: &'a IndexMap<String, PyValue>,
    ) -> Result<Self, Malformed> {
        let (_, spec, changes) = methods
            .iter()
            .find(|(m, _, _)| *m == method)
            .ok_or(Malformed)?;
        for (name, value) in kwargs {
            match spec.iter().find(|(n, _, _)| n == name) {
                Some((_, kind, _)) => argument(*kind, value)?,
                None if *changes && name != "self" => {}
                None => return Err(Malformed),
            }
        }
        if spec
            .iter()
            .any(|(n, _, required)| *required && !kwargs.contains_key(*n))
        {
            return Err(Malformed);
        }
        Ok(Args { kwargs, spec })
    }

    /// The argument (`None` when omitted: [`Args::or`] gives defaults).
    pub fn any(&self, name: &str) -> &'a PyValue {
        self.kwargs.get(name).unwrap_or(&NULL)
    }

    /// The argument, or `default` when omitted.
    pub fn or<'b>(&self, name: &str, default: &'b PyValue) -> &'b PyValue
    where
        'a: 'b,
    {
        self.kwargs.get(name).unwrap_or(default)
    }

    /// An `int` argument.
    pub fn int(&self, name: &str) -> i64 {
        match self.any(name) {
            PyValue::Int(PyInt::Small(i)) => *i,
            _ => 0,
        }
    }

    /// A `str` argument.
    pub fn str(&self, name: &str) -> &'a str {
        match self.any(name) {
            PyValue::Str(s) => s,
            _ => "",
        }
    }

    /// An `opt_str` argument.
    pub fn opt_str(&self, name: &str) -> Option<&'a str> {
        match self.any(name) {
            PyValue::Str(s) => Some(s),
            _ => None,
        }
    }

    /// The `**changes`: every argument that is not a named one.
    pub fn changes(&self) -> IndexMap<String, PyValue> {
        let named = |k: &String| self.spec.iter().any(|(n, _, _)| n == k);
        let changes = self.kwargs.iter().filter(|(k, _)| !named(k));
        changes.map(|(k, v)| (k.clone(), v.clone())).collect()
    }
}

/// A store of the script.
pub trait Store: Send + Sync {
    /// The methods the twin lets a step call.
    fn methods(&self) -> Methods;
    /// `store.<method>(**kwargs)`, encoded.
    fn call(&self, method: &str, args: &Args<'_>) -> Result<PyValue, PyError>;
    /// `store.notifications` (`["notices_of", ...]`).
    fn notices(&self) -> Option<Arc<NotificationStore>> {
        None
    }
}

/// The ops another twin adds (client-db-rs): `[op, name, db]` makes a store.
pub trait Extension: Sync {
    fn store(
        &self,
        op: &str,
        db: Arc<Database>,
        env: &Env,
    ) -> Option<Result<Arc<dyn Store>, PyError>>;
}

struct Notices(Arc<NotificationStore>);
struct Addresses(Arc<AddressStore>);

/// `authorize=` of the twin: refuse, or run SQL on the transaction's connection.
fn authorize(conn: &Connection, how: &PyValue) -> Result<(), PyError> {
    match (how.get("raise"), how.get("exec")) {
        (Some(PyValue::Str(message)), _) => Err(PyError::new("PermissionError", message.clone())),
        (_, Some(PyValue::Str(statement))) => {
            let mut prepared = py_sqlite::prepare(conn, statement)?;
            prepared.execute(&PyValue::List(Vec::new())).map(drop)
        }
        _ => Ok(()),
    }
}

impl Store for Notices {
    fn methods(&self) -> Methods {
        NOTICE_METHODS
    }

    fn notices(&self) -> Option<Arc<NotificationStore>> {
        None
    }

    fn call(&self, method: &str, a: &Args<'_>) -> Result<PyValue, PyError> {
        let n = &self.0;
        let id = a.int("notification_id");
        let channel = || py::channel(a.any("channel"));
        let token = a.opt_str("claim_token");
        Ok(match method {
            "subscription_streets" => {
                let pairs = n.subscription_streets(a.str("source_id"))?;
                let pair = |(x, y): (String, String)| PyValue::List(vec![shrink(&x), shrink(&y)]);
                PyValue::List(pairs.into_iter().map(pair).collect())
            }
            "sync_catalog" => {
                let source = py::source_id(a.any("source_id"))?;
                let revision = py::revision(a.any("expected_revision"))?;
                let missing = py::streets(a.any("missing_streets"))?;
                let empty = PyValue::List(Vec::new());
                let present = py::streets(a.or("present_streets", &empty))?;
                api::int(n.sync_catalog(source, &missing, &present, revision)?)
            }
            "list" => {
                let (yes, fifty, zero) = (PyValue::Bool(true), api::int(50), api::int(0));
                let unread = a.or("unread_only", &yes);
                let (unread, limit, offset) =
                    py::page(unread, a.or("limit", &fifty), a.or("offset", &zero))?;
                enc(&n.list(a.int("user_id"), unread, limit, offset)?.to_py())
            }
            "acknowledge" => record(n.acknowledge(a.int("user_id"), id)?),
            "pending_delivery" => {
                let channel = channel()?;
                let twenty = api::int(20);
                records(n.pending_delivery(channel, py::batch(a.or("limit", &twenty))?)?)
            }
            "delivery_current" => maybe(n.delivery_current(id, channel()?)?),
            "delivery_allowed" => PyValue::Bool(n.delivery_allowed(id, channel()?)?),
            "claim_delivery" => {
                let channel = channel()?;
                let sixty = api::int(60);
                let lease = py::lease(a.or("lease_seconds", &sixty))?;
                maybe(n.claim_delivery(id, channel, lease)?)
            }
            "release_delivery" => PyValue::Bool(n.release_delivery(id, channel()?, token)?),
            "telegram_blocked_at" => {
                let at = n.telegram_blocked_at(a.int("user_id"))?;
                at.map_or(PyValue::Null, |v| enc(&v))
            }
            "set_telegram_blocked" => {
                let (telegram_id, blocked) =
                    py::block_report(a.any("telegram_id"), a.any("blocked"))?;
                let how = a.any("authorize");
                let check = |conn: &Connection| authorize(conn, how);
                let check: Option<api::Authorize<'_>> =
                    (!matches!(how, PyValue::Null)).then_some(&check);
                let report = n.set_telegram_blocked(telegram_id, blocked, check)?;
                report.map_or(PyValue::Null, |r| enc(&r.to_py()))
            }
            "telegram_blocked" => PyValue::Bool(n.telegram_blocked(id, token)?),
            "delivery_success" => PyValue::Bool(n.delivery_success(id, channel()?, token)?),
            "delivery_failed" => {
                let channel = channel()?;
                let retry = py::retry_after(a.any("retry_after"))?;
                let error = a.any("error").py_str();
                PyValue::Bool(n.delivery_failed(id, channel, &error, retry, token)?)
            }
            "establish_import_baseline" => {
                n.db.transaction(|conn| {
                    let (sid, present) = py::baseline(a.any("subscription_id"), a.any("present"))?;
                    api::establish_import_baseline(conn, sid, present)
                })?;
                PyValue::Null
            }
            _ => return Err(PyError::new("AttributeError", method.to_string())),
        })
    }
}

impl Store for Addresses {
    fn methods(&self) -> Methods {
        ADDRESS_METHODS
    }

    fn call(&self, method: &str, a: &Args<'_>) -> Result<PyValue, PyError> {
        Ok(match method {
            "upsert_subscription" => {
                let (settlement, street) = (a.str("settlement"), a.str("street"));
                let label = a.opt_str("label").unwrap_or("");
                let building = a.str("building");
                record(
                    self.0
                        .upsert_subscription(settlement, street, building, label, true)?,
                )
            }
            _ => record(self.0.subscription(a.int("subscription_id"))?),
        })
    }
}

/// sqlite_master and the rows of the dumped tables, as the twin's `dump`.
fn dump(conn: &Connection) -> Result<PyValue, PyError> {
    let query = |sql_text: &str| -> Result<(Vec<String>, Vec<Vec<Value>>), PyError> {
        let mut prepared = py_sqlite::prepare(conn, sql_text)?;
        let mut cursor = prepared.execute(&PyValue::List(Vec::new()))?;
        let names = cursor.names().to_vec();
        let mut rows = Vec::new();
        while let Some(values) = cursor.next_row()? {
            rows.push(values);
        }
        Ok((names, rows))
    };
    let (_, mut master) = query(&format!(
        "SELECT type,name,tbl_name,sql FROM sqlite_master WHERE {DUMPED}"
    ))?;
    let key = |r: &Vec<Value>| match (&r[0], &r[1]) {
        (Value::Text(a), Value::Text(b)) => (a.clone(), b.clone()),
        _ => (String::new(), String::new()),
    };
    master.sort_by_key(key);
    let master = master
        .iter()
        .map(|r| PyValue::List(r.iter().map(sql).collect()));
    let names = format!(
        "SELECT name FROM sqlite_master WHERE type='table' AND {} ORDER BY name",
        DUMPED.replace("tbl_name", "name")
    );
    let (_, names) = query(&names)?;
    let mut out = IndexMap::new();
    for name in names {
        let Value::Text(name) = &name[0] else {
            continue;
        };
        let (columns, rows) = query(&format!("SELECT * FROM \"{name}\""))?;
        let mut texts: Vec<String> = rows
            .iter()
            .map(|r| db::dumps(&PyValue::List(r.iter().map(sql).collect())))
            .collect();
        texts.sort();
        let columns = PyValue::List(columns.into_iter().map(PyValue::Str).collect());
        let rows = texts
            .iter()
            .map(|t| db::loads(t))
            .collect::<Result<_, _>>()?;
        out.insert(
            name.clone(),
            dict([("columns", columns), ("rows", PyValue::List(rows))]),
        );
    }
    Ok(dict([
        ("master", PyValue::List(master.collect())),
        ("tables", PyValue::Dict(out)),
    ]))
}

/// `["exec", db, sql, params]`: the rows of one statement inside a write transaction.
fn exec(db: &Database, statement: &str, params: &[PyValue]) -> Result<PyValue, PyError> {
    db.transaction(|conn| {
        let mut prepared = py_sqlite::prepare(conn, statement)?;
        let mut cursor = prepared.execute(&PyValue::List(params.to_vec()))?;
        let mut rows = Vec::new();
        while let Some(values) = cursor.next_row()? {
            rows.push(PyValue::List(values.iter().map(sql).collect()));
        }
        Ok(PyValue::List(rows))
    })
}

fn file_path(folder: &Path, file: &PyValue) -> Result<PathBuf, Malformed> {
    let PyValue::Str(file) = file else {
        return Err(Malformed);
    };
    if file == ":memory:" {
        return Ok(PathBuf::from(file));
    }
    if file.is_empty() || file.starts_with(['/', '\\']) || file.contains("..") || file.contains(':')
    {
        return Err(Malformed);
    }
    Ok(file
        .split('/')
        .fold(folder.to_path_buf(), |p, part| p.join(part)))
}

fn observed(step: Step) -> Result<PyValue, Malformed> {
    match step {
        Ok(value) => Ok(dict([("ok", value)])),
        Err(Failure::Py(e)) => Ok(dict([("error", PyValue::Str(e.to_string()))])),
        Err(Failure::Malformed) => Err(Malformed),
    }
}

/// `summary` of the twin: an outcome of `["parallel", ...]`.
fn summary(outcome: Result<PyValue, PyError>) -> PyValue {
    match outcome {
        Err(e) => PyValue::Str(e.to_string()),
        Ok(value @ (PyValue::Null | PyValue::Bool(_) | PyValue::Int(_))) => value,
        Ok(_) => PyValue::Str("ok".to_string()),
    }
}

/// The script's state: its folder, clocks, databases and stores.
struct Run<'x> {
    folder: PathBuf,
    now: Arc<Mutex<f64>>,
    utc: Arc<Mutex<jiff::Timestamp>>,
    env: Env,
    dbs: HashMap<String, Arc<Database>>,
    stores: HashMap<String, Arc<dyn Store>>,
    extension: Option<&'x dyn Extension>,
}

impl Run<'_> {
    fn db(&self, name: &PyValue) -> Result<Arc<Database>, Malformed> {
        match name {
            PyValue::Str(name) => self.dbs.get(name).cloned().ok_or(Malformed),
            _ => Err(Malformed),
        }
    }

    /// `["call", ...]` checked: the store, method and arguments.
    fn prepared<'a>(
        &self,
        item: &'a PyValue,
    ) -> Result<(Arc<dyn Store>, &'a str, Args<'a>), Malformed> {
        let PyValue::List(items) = item else {
            return Err(Malformed);
        };
        let [
            PyValue::Str(store),
            PyValue::Str(method),
            PyValue::Dict(kwargs),
        ] = items.as_slice()
        else {
            return Err(Malformed);
        };
        let store = self.stores.get(store).cloned().ok_or(Malformed)?;
        let args = Args::new(store.methods(), method, kwargs)?;
        Ok((store, method, args))
    }

    fn step(&mut self, op: &str, args: &[PyValue]) -> Step {
        let null = Ok(PyValue::Null);
        match (op, args) {
            ("clock", [value]) => {
                let x = match value {
                    PyValue::Int(PyInt::Small(i)) => *i as f64,
                    PyValue::Float(x) => *x,
                    _ => return Err(Failure::Malformed),
                };
                if !(0.0..1e11).contains(&x) {
                    return Err(Failure::Malformed);
                }
                *self.now.lock().unwrap_or_else(PoisonError::into_inner) = x;
                null
            }
            ("utcnow", [at]) => {
                let at = moment(at)?;
                *self.utc.lock().unwrap_or_else(PoisonError::into_inner) = at;
                null
            }
            ("open", [PyValue::Str(name), file, source]) => {
                let source = match source {
                    PyValue::Null => db::DEFAULT_SOURCE,
                    PyValue::Str(s) => s.as_str(),
                    _ => return Err(Failure::Malformed),
                };
                let path = file_path(&self.folder, file)?;
                let opened = Database::open_with(&path, source, self.env.utcnow.clone())?;
                self.dbs.insert(name.clone(), Arc::new(opened));
                null
            }
            ("scope", [PyValue::Str(name), base, PyValue::Str(source)]) => {
                let scoped = self.db(base)?.for_source(source);
                self.dbs.insert(name.clone(), Arc::new(scoped));
                null
            }
            ("close", [name]) => {
                self.db(name)?.close();
                null
            }
            ("addresses" | "notices", [PyValue::Str(name), base]) => {
                let db = self.db(base)?;
                let store: Arc<dyn Store> = if op == "addresses" {
                    let utcnow = self.env.utcnow.clone();
                    Arc::new(Addresses(Arc::new(AddressStore::with_clock(db, utcnow)?)))
                } else {
                    let notices = NotificationStore::with_env(db, self.env.clone())?;
                    Arc::new(Notices(Arc::new(notices)))
                };
                self.stores.insert(name.clone(), store);
                null
            }
            ("notices_of", [PyValue::Str(name), PyValue::Str(of)]) => {
                let store = self.stores.get(of).ok_or(Malformed)?;
                let notices = store.notices().ok_or(Malformed)?;
                self.stores.insert(name.clone(), Arc::new(Notices(notices)));
                null
            }
            ("call", [store, method, kwargs]) => {
                let item = PyValue::List(vec![store.clone(), method.clone(), kwargs.clone()]);
                let (store, method, args) = self.prepared(&item)?;
                Ok(store.call(method, &args)?)
            }
            ("parallel", [PyValue::List(items)]) if !items.is_empty() => {
                let calls = items
                    .iter()
                    .map(|item| self.prepared(item))
                    .collect::<Result<Vec<_>, _>>()?;
                let outcomes: Vec<PyValue> = std::thread::scope(|scope| {
                    let workers: Vec<_> = calls
                        .iter()
                        .map(|(store, method, args)| scope.spawn(move || store.call(method, args)))
                        .collect();
                    let joined = workers.into_iter().map(|w| {
                        w.join()
                            .unwrap_or_else(|_| Err(PyError::new("RuntimeError", "panic")))
                    });
                    joined.map(summary).collect()
                });
                let mut texts: Vec<(String, PyValue)> =
                    outcomes.into_iter().map(|v| (db::dumps(&v), v)).collect();
                texts.sort_by(|a, b| a.0.cmp(&b.0));
                Ok(PyValue::List(texts.into_iter().map(|(_, v)| v).collect()))
            }
            ("exec", [name, PyValue::Str(statement), PyValue::List(params)]) => {
                Ok(exec(&*self.db(name)?, statement, params)?)
            }
            ("catalog", [name, streets @ PyValue::List(_)]) => {
                let db = self.db(name)?;
                let value = dict([
                    ("streets", streets.clone()),
                    ("address_catalog", streets.clone()),
                ]);
                let catalog = Catalog::normalize(&value)?;
                Ok(api::int(db.save_catalog(&catalog, None)?))
            }
            ("dump", [name]) => Ok(self.db(name)?.read(dump)?),
            ("total_changes", [name]) => {
                let n = self.db(name)?.read(|conn| Ok(conn.total_changes()))?;
                Ok(api::int(i64::try_from(n).unwrap_or(i64::MAX)))
            }
            (op, [PyValue::Str(name), base]) => {
                let extension = self.extension.ok_or(Malformed)?;
                let db = self.db(base)?;
                let store = extension.store(op, db, &self.env).ok_or(Malformed)??;
                self.stores.insert(name.clone(), store);
                null
            }
            _ => Err(Failure::Malformed),
        }
    }
}

/// A fresh folder for one script.
fn folder() -> Result<PathBuf, String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..100 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let name = format!("notifications-twin-{}-{n}-{nanos}", std::process::id());
        let path = std::env::temp_dir().join(name);
        if std::fs::create_dir(&path).is_ok() {
            return Ok(path);
        }
    }
    Err("OSError: no temporary folder".to_string())
}

/// Harness export `script(steps)`, with the ops of `extension` (client-db-rs).
pub fn script(steps: &Json, extension: Option<&dyn Extension>) -> Result<Json, String> {
    let Json::Array(steps) = steps else {
        return Err("TypeError: steps must be a list".to_string());
    };
    let start =
        jiff::Timestamp::from_second(1_767_225_600).map_err(|e| format!("ValueError: {e}"))?;
    let (now, utc) = (
        Arc::new(Mutex::new(1_700_000_000.0)),
        Arc::new(Mutex::new(start)),
    );
    let issued = Arc::new(AtomicU64::new(0));
    let (clock, utcnow) = (Arc::clone(&now), Arc::clone(&utc));
    let utcnow: Clock = Arc::new(move || *utcnow.lock().unwrap_or_else(PoisonError::into_inner));
    let env = Env {
        clock: Arc::new(move || *clock.lock().unwrap_or_else(PoisonError::into_inner)),
        utcnow,
        tokens: Arc::new(move |n| {
            let k = issued.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(format!("tok{k}x{n}"))
        }),
    };
    let mut run = Run {
        folder: folder()?,
        now,
        utc,
        env,
        dbs: HashMap::new(),
        stores: HashMap::new(),
        extension,
    };
    let outcome = (|| {
        let mut results = Vec::new();
        for (index, item) in steps.iter().enumerate() {
            let malformed = || format!("TypeError: malformed step {index}");
            let Some(item) = from_bridge(item).ok().and_then(|v| v.into_list().ok()) else {
                return Err(malformed());
            };
            let Some((PyValue::Str(op), args)) = item.split_first() else {
                return Err(malformed());
            };
            let result = observed(run.step(op, args)).map_err(|Malformed| malformed())?;
            results.push(result);
        }
        Ok(PyValue::List(results))
    })();
    run.stores.clear();
    for db in run.dbs.values() {
        db.close();
    }
    run.dbs.clear();
    let _ = std::fs::remove_dir_all(&run.folder);
    outcome.map(|v| to_bridge(&v))
}
