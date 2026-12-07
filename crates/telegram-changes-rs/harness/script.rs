//! The Rust twin of `record-env/telegram_changes_twin.py`: the same steps on one fresh database,
//! driving [`super::api`] where the twin drives the original (its docstring documents the steps,
//! the small store and the scripted request).

use super::api::{self, AddressHint, ChangePage, ChangeStore, Disconnect};
use change_signal_rs::port::api::ChangeSignal;
use db_rs::port::api::{DEFAULT_SOURCE, Database};
use indexmap::IndexMap;
use py_sqlite_rows::Cell;
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::Connection;
use rusqlite::types::{Value as SqlValue, ValueRef};
use serde_json::Value as Json;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

type Dict = IndexMap<String, PyValue>;
type Statements = Vec<(String, Vec<SqlValue>)>;

/// A step the script cannot run: the whole script fails.
struct Malformed;

enum Failure {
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

type Step = Result<PyValue, Failure>;

fn check(condition: bool) -> Result<(), Malformed> {
    condition.then_some(()).ok_or(Malformed)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn int(i: i64) -> PyValue {
    PyValue::Int(PyInt::Small(i))
}

fn text(s: &str) -> PyValue {
    PyValue::Str(s.to_string())
}

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// `enc` of a value `sqlite3` returned: bytes as `{"$hex": ...}`.
fn enc(cell: &Cell) -> PyValue {
    match cell {
        Cell::Blob(b) => {
            let hex: String = b.iter().map(|byte| format!("{byte:02x}")).collect();
            dict([("$hex", PyValue::Str(hex))])
        }
        // INFALLIBLE: every cell but bytes has a PyValue.
        other => other.to_value().unwrap_or(PyValue::Null),
    }
}

fn int_of(value: &PyValue) -> Result<i64, Malformed> {
    match value {
        PyValue::Int(PyInt::Small(i)) => Ok(*i),
        _ => Err(Malformed),
    }
}

fn optional_int(value: &PyValue) -> Result<Option<i64>, Malformed> {
    match value {
        PyValue::Null => Ok(None),
        other => int_of(other).map(Some),
    }
}

fn str_of(value: &PyValue) -> Result<&str, Malformed> {
    match value {
        PyValue::Str(s) => Ok(s),
        _ => Err(Malformed),
    }
}

fn list_of(value: &PyValue) -> Result<&[PyValue], Malformed> {
    match value {
        PyValue::List(items) => Ok(items),
        _ => Err(Malformed),
    }
}

fn ints(value: &PyValue) -> Result<Vec<i64>, Malformed> {
    list_of(value)?.iter().map(int_of).collect()
}

fn sql_param(value: &PyValue) -> Result<SqlValue, Malformed> {
    Ok(match value {
        PyValue::Null => SqlValue::Null,
        PyValue::Bool(b) => SqlValue::Integer(i64::from(*b)),
        PyValue::Int(_) => SqlValue::Integer(int_of(value)?),
        PyValue::Float(x) => SqlValue::Real(*x),
        PyValue::Str(s) => SqlValue::Text(s.clone()),
        PyValue::Dict(map) if map.len() == 1 => {
            let hex = str_of(map.get("$blob").ok_or(Malformed)?)?;
            check(hex.len().is_multiple_of(2) && hex.is_ascii())?;
            let bytes = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16));
            SqlValue::Blob(bytes.collect::<Result<_, _>>().map_err(|_| Malformed)?)
        }
        _ => return Err(Malformed),
    })
}

fn statements_of(value: &PyValue) -> Result<Statements, Malformed> {
    list_of(value)?
        .iter()
        .map(|item| match list_of(item)? {
            [PyValue::Str(sql), PyValue::List(params)] => Ok((
                sql.clone(),
                params.iter().map(sql_param).collect::<Result<_, _>>()?,
            )),
            _ => Err(Malformed),
        })
        .collect()
}

/// `conn.execute(sql, params).fetchall()` with rows as dicts (the first of equal names).
fn execute(conn: &Connection, sql: &str, params: &[SqlValue]) -> Result<PyValue, PyError> {
    let mut prepared = py_sqlite::prepare(conn, sql)?;
    let count = prepared.stmt.parameter_count();
    if params.len() != count {
        return Err(PyError::new(
            "ProgrammingError",
            format!(
                "Incorrect number of bindings supplied. The current statement uses {count}, and there are {} supplied.",
                params.len()
            ),
        ));
    }
    for (i, value) in params.iter().enumerate() {
        prepared
            .stmt
            .raw_bind_parameter(i + 1, value)
            .map_err(|e| py_sqlite::error(&e))?;
    }
    if prepared.empty {
        return Ok(PyValue::List(Vec::new()));
    }
    let names: Vec<String> = prepared
        .stmt
        .column_names()
        .into_iter()
        .map(String::from)
        .collect();
    let mut rows = prepared.stmt.raw_query();
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|e| py_sqlite::error(&e))? {
        let mut item = Dict::new();
        for (i, name) in names.iter().enumerate() {
            let value = row.get_ref(i).map_err(|e| py_sqlite::error(&e))?;
            let cell = match (value, Cell::of(value)) {
                (_, Some(cell)) => cell,
                (ValueRef::Text(t), None) => return Err(py_sqlite_rows::undecodable(name, t)),
                _ => Cell::Null,
            };
            item.entry(name.clone()).or_insert(enc(&cell));
        }
        out.push(PyValue::Dict(item));
    }
    Ok(PyValue::List(out))
}

fn run_statements(conn: &Connection, statements: &Statements) -> Result<Vec<PyValue>, PyError> {
    statements
        .iter()
        .map(|(sql, params)| execute(conn, sql, params))
        .collect()
}

/// The twin's `scrub`: the script's folder as `<tmp>`, also with backslashes doubled.
fn scrub(text: &str, folder: &str) -> String {
    let back = char::from(92).to_string();
    let doubled = folder.replace(&back, &back.repeat(2));
    text.replace(&doubled, "<tmp>").replace(folder, "<tmp>")
}

/// The twin's `Store`: bot_api's `BotStore.context` and `authorize_mutation` in small.
struct Store {
    db: Arc<Database>,
    catalog: IndexMap<String, String>,
    calls: Mutex<Vec<PyValue>>,
}

impl Store {
    fn new(db: &Arc<Database>, spec: &PyValue) -> Result<Self, Malformed> {
        let PyValue::Dict(spec) = spec else {
            return Err(Malformed);
        };
        check(spec.len() == 1)?;
        let PyValue::Dict(catalog) = spec.get("catalog").ok_or(Malformed)? else {
            return Err(Malformed);
        };
        let catalog = catalog
            .iter()
            .map(|(k, v)| Ok((k.clone(), str_of(v)?.to_string())))
            .collect::<Result<_, Malformed>>()?;
        Ok(Store {
            db: Arc::clone(db),
            catalog,
            calls: Mutex::new(Vec::new()),
        })
    }

    fn call(&self, items: Vec<PyValue>) {
        lock(&self.calls).push(PyValue::List(items));
    }

    fn calls(&self) -> PyValue {
        PyValue::List(lock(&self.calls).clone())
    }
}

/// The one cell of `conn.execute(sql, (id,)).fetchone()`'s row, `None` without a row.
fn first_row(conn: &Connection, sql: &str, id: &str) -> Result<Option<Dict>, PyError> {
    let rows = execute(conn, sql, &[SqlValue::Text(id.to_string())])?;
    Ok(rows
        .into_list()
        .ok()
        .and_then(|rows| rows.into_iter().next().and_then(|row| row.into_dict().ok())))
}

fn json_list(value: Option<&PyValue>) -> Result<Vec<PyValue>, PyError> {
    let text = match value {
        Some(PyValue::Str(s)) => s.as_str(),
        _ => return Err(PyError::new("TypeError", "the JSON object must be str")),
    };
    match py_value::loads(text) {
        Ok(value) => Ok(value.into_list().unwrap_or_default()),
        Err(py_value::DecodeError::Json(message)) => Err(PyError::new("JSONDecodeError", message)),
        Err(py_value::DecodeError::Other(e)) => Err(e),
    }
}

impl ChangeStore for Store {
    fn context<R, F>(
        &self,
        client_id: &str,
        token: &str,
        scope: &str,
        schedules: bool,
        body: F,
    ) -> Result<R, PyError>
    where
        F: FnOnce(&Connection, &BTreeSet<String>) -> Result<R, PyError>,
    {
        self.call(vec![
            text("context"),
            text(scope),
            PyValue::Bool(false),
            PyValue::Bool(schedules),
        ]);
        self.db.snapshot_read(|conn| {
            self.authorize_mutation(conn, client_id, token, scope)?;
            let sql = "SELECT allowed_sources FROM integration_clients WHERE id=?";
            let row = first_row(conn, sql, client_id)?.unwrap_or_default();
            let sources = json_list(row.get("allowed_sources"))?
                .into_iter()
                .filter_map(|key| key.into_str().ok())
                .filter(|key| match self.catalog.get(key).map(String::as_str) {
                    Some("dtek") => true,
                    Some("oe_outage") => schedules,
                    _ => false,
                })
                .collect();
            body(conn, &sources)
        })
    }

    fn authorize_mutation(
        &self,
        conn: &Connection,
        client_id: &str,
        token: &str,
        scope: &str,
    ) -> Result<(), PyError> {
        self.call(vec![text("authorize"), text(scope)]);
        let sql = "SELECT enabled,token_hash,scopes FROM integration_clients WHERE id=?";
        let allowed = match first_row(conn, sql, client_id)? {
            None => false,
            Some(row) => {
                let enabled = row.get("enabled").is_some_and(PyValue::truthy);
                let same = matches!(row.get("token_hash"), Some(PyValue::Str(t)) if t == token);
                enabled
                    && same
                    && json_list(row.get("scopes"))?
                        .iter()
                        .any(|s| matches!(s, PyValue::Str(s) if s == scope))
            }
        };
        if allowed {
            Ok(())
        } else {
            Err(PyError::new(
                "PermissionError",
                "Service permissions changed",
            ))
        }
    }

    fn change_signal(&self) -> &ChangeSignal {
        self.db.change_signal()
    }
}

/// The twin's `Request`: scripted answers and writes per call of `is_disconnected`.
struct Request {
    db: Arc<Database>,
    disconnected: Vec<bool>,
    writes: HashMap<usize, (Statements, bool)>,
    trace: bool,
    polls: AtomicUsize,
    /// A write that failed: the original's request would have raised it out of the wait.
    failed: Mutex<Option<PyError>>,
}

impl Request {
    fn new(db: &Arc<Database>, spec: &PyValue) -> Result<Self, Malformed> {
        let PyValue::Dict(spec) = spec else {
            return Err(Malformed);
        };
        check(
            spec.keys()
                .all(|k| ["disconnected", "writes", "trace"].contains(&k.as_str())),
        )?;
        let disconnected = match spec.get("disconnected") {
            None => Vec::new(),
            Some(value) => list_of(value)?
                .iter()
                .map(|x| match x {
                    PyValue::Bool(b) => Ok(*b),
                    _ => Err(Malformed),
                })
                .collect::<Result<_, _>>()?,
        };
        let mut writes = HashMap::new();
        match spec.get("writes") {
            None => {}
            Some(PyValue::Dict(map)) => {
                for (key, write) in map {
                    check(!key.is_empty() && key.bytes().all(|b| b.is_ascii_digit()))?;
                    let n = key.parse::<usize>().map_err(|_| Malformed)?;
                    let PyValue::Dict(write) = write else {
                        return Err(Malformed);
                    };
                    check(write.len() == 2)?;
                    let statements = statements_of(write.get("statements").ok_or(Malformed)?)?;
                    let Some(PyValue::Bool(signal)) = write.get("signal") else {
                        return Err(Malformed);
                    };
                    writes.insert(n, (statements, *signal));
                }
            }
            Some(_) => return Err(Malformed),
        }
        let trace = match spec.get("trace") {
            None => false,
            Some(PyValue::Bool(b)) => *b,
            Some(_) => return Err(Malformed),
        };
        Ok(Request {
            db: Arc::clone(db),
            disconnected,
            writes,
            trace,
            polls: AtomicUsize::new(0),
            failed: Mutex::new(None),
        })
    }
}

impl Disconnect for Request {
    async fn is_disconnected(&self) -> bool {
        {
            let n = self.polls.fetch_add(1, Ordering::SeqCst);
            if let Some((statements, signal)) = self.writes.get(&n) {
                let written = self.db.transaction(|conn| {
                    run_statements(conn, statements)?;
                    if *signal {
                        self.db
                            .change_signal()
                            .pending
                            .store(true, Ordering::SeqCst);
                    }
                    Ok(())
                });
                if let Err(e) = written {
                    *lock(&self.failed) = Some(e);
                    return true;
                }
            }
            match self.disconnected.last() {
                None => false,
                Some(last) => *self.disconnected.get(n).unwrap_or(last),
            }
        }
    }
}

/// `dict(row)` of an address hint.
fn addresses_value(hints: &[AddressHint]) -> PyValue {
    let rows = hints.iter().map(|a| {
        dict([
            ("cursor", int(a.cursor)),
            ("event_id", enc(&a.event_id)),
            ("address_id", enc(&a.address_id)),
            ("source_id", enc(&a.source_id)),
            ("kind", enc(&a.kind)),
            ("revision", enc(&a.revision)),
            ("committed_at", enc(&a.committed_at)),
        ])
    });
    PyValue::List(rows.collect())
}

/// `enc` of change_page's dict.
fn page_value(page: &ChangePage) -> PyValue {
    let regions = page.regions.iter().map(|r| {
        dict([
            ("source_id", enc(&r.source_id)),
            ("snapshot_id", int(r.snapshot_id)),
            ("committed_at", enc(&r.committed_at)),
        ])
    });
    dict([
        ("regional_cursor", enc(&page.regional_cursor)),
        ("address_cursor", int(page.address_cursor)),
        ("epoch", enc(&page.epoch)),
        ("reset", PyValue::Bool(page.reset)),
        ("regions", PyValue::List(regions.collect())),
        ("addresses", addresses_value(&page.addresses)),
    ])
}

fn checkpoint(value: Option<i64>) -> Cell {
    value.map_or(Cell::Null, Cell::Int)
}

fn step(db: &Arc<Database>, op: &str, args: &[PyValue]) -> Step {
    match (op, args) {
        ("exec", [statements]) => {
            let statements = statements_of(statements)?;
            Ok(PyValue::List(
                db.transaction(|conn| run_statements(conn, &statements))?,
            ))
        }
        ("schema", []) => {
            db.transaction(|conn| execute(conn, api::INTEREST_SCHEMA, &[]))?;
            Ok(PyValue::Null)
        }
        ("constants", []) => Ok(PyValue::List(vec![
            int(api::ADDRESS_WINDOW),
            int(api::ADDRESS_PAGE as i64),
            PyValue::Float(api::CROSS_PROCESS_RECHECK.as_secs_f64()),
            text(api::INTEREST_SCHEMA),
        ])),
        ("missing_interests", [client, ids]) => {
            let (client, ids) = (str_of(client)?, ints(ids)?);
            let missing = db.snapshot_read(|conn| api::missing_interests(conn, client, &ids))?;
            Ok(PyValue::List(missing.into_iter().map(int).collect()))
        }
        ("record_interests", [client, user, ids]) => {
            let (client, user, ids) = (str_of(client)?, int_of(user)?, ints(ids)?);
            db.transaction(|conn| api::record_interests(conn, client, user, &ids))?;
            Ok(PyValue::Null)
        }
        ("address_page", [client, sources, after, head]) => {
            let client = str_of(client)?;
            let sources: BTreeSet<String> = list_of(sources)?
                .iter()
                .map(|s| str_of(s).map(String::from))
                .collect::<Result<_, _>>()?;
            let (after, head) = (int_of(after)?, int_of(head)?);
            let (rows, cursor) =
                db.snapshot_read(|conn| api::address_page(conn, client, &sources, after, head))?;
            Ok(PyValue::List(vec![addresses_value(&rows), int(cursor)]))
        }
        ("change_page", [spec, client, token, regional, address, epoch]) => {
            let store = Store::new(db, spec)?;
            let (client, token) = (str_of(client)?, str_of(token)?);
            let regional = checkpoint(optional_int(regional)?);
            let (address, epoch) = (optional_int(address)?, optional_int(epoch)?);
            let (page, more) = api::change_page(&store, client, token, &regional, address, epoch)?;
            Ok(dict([
                ("page", page_value(&page)),
                ("more", PyValue::Bool(more)),
                ("calls", store.calls()),
            ]))
        }
        ("wait_for_changes", [spec, request, client, token, regional, address, epoch, wait]) => {
            let store = Arc::new(Store::new(db, spec)?);
            let request = Request::new(db, request)?;
            let (client, token) = (str_of(client)?, str_of(token)?);
            let regional = checkpoint(optional_int(regional)?);
            let (address, epoch) = (optional_int(address)?, optional_int(epoch)?);
            let wait = int_of(wait)?;
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .map_err(|e| PyError::new("RuntimeError", e.to_string()))?;
            let page = runtime.block_on(api::wait_for_changes(
                &request, &store, client, token, regional, address, epoch, wait,
            ));
            if let Some(e) = lock(&request.failed).take() {
                return Err(e.into());
            }
            let mut out: Dict = [("page".to_string(), page_value(&page?))]
                .into_iter()
                .collect();
            if request.trace {
                out.insert("calls".into(), store.calls());
                let polls = i64::try_from(request.polls.load(Ordering::SeqCst)).unwrap_or(i64::MAX);
                out.insert("polls".into(), int(polls));
            }
            Ok(PyValue::Dict(out))
        }
        ("dump", []) => Ok(db.read(|conn| {
            execute(
                conn,
                "SELECT client_id,subscription_id FROM integration_telegram_interests
                ORDER BY client_id,subscription_id",
                &[],
            )
        })?),
        _ => Err(Failure::Malformed),
    }
}

/// The harness export `script(steps)`.
pub fn script(steps: &Json) -> Result<Json, String> {
    let Json::Array(steps) = steps else {
        return Err("TypeError: steps must be a list".to_string());
    };
    let folder: PathBuf = std::env::temp_dir().join(format!(
        "telegram-changes-twin-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&folder).map_err(|e| format!("OSError: {e}"))?;
    let folder_text = folder.to_string_lossy().into_owned();
    let outcome = (|| {
        let db = Database::open(folder.join("power.db"), DEFAULT_SOURCE)
            .map_err(|e| scrub(&format!("{}: {}", e.class, e.message), &folder_text))?;
        let db = Arc::new(db);
        let mut results = Vec::new();
        for (index, item) in steps.iter().enumerate() {
            let malformed = || format!("TypeError: malformed step {index}");
            let Some(item) = from_bridge(item).ok().and_then(|v| v.into_list().ok()) else {
                db.close();
                return Err(malformed());
            };
            let Some((PyValue::Str(op), args)) = item.split_first() else {
                db.close();
                return Err(malformed());
            };
            let result = match step(&db, op, args) {
                Ok(value) => dict([("ok", value)]),
                Err(Failure::Py(e)) => {
                    let text = scrub(&format!("{}: {}", e.class, e.message), &folder_text);
                    dict([("error", PyValue::Str(text))])
                }
                Err(Failure::Malformed) => {
                    db.close();
                    return Err(malformed());
                }
            };
            results.push(result);
        }
        db.close();
        Ok(PyValue::List(results))
    })();
    let _ = std::fs::remove_dir_all(&folder);
    outcome.map(|v| to_bridge(&v))
}
