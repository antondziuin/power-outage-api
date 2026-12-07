//! The Rust API of `app/mcp_data.py`: bounded, read-only queries over the business databases
//! for the MCP server. Each read opens its own read-only SQLite handle by path (never the
//! application's shared connection), installs an authorizer that admits only reviewed tables
//! and non-secret columns, and budgets the decoded result to 4 MiB.
//!
//! Arguments arrive as the MCP client sent them (`PyValue`, decoded from JSON), and every check
//! the original makes on their Python types is made here in the same order. Errors are
//! `PyError {class, message}` with the original's class (`ValueError`, `_ResultLimit`,
//! `RecursionError`, an `sqlite3` class from `list_tables`) and text.

use base64::Engine;
use indexmap::IndexMap;
use journal_codec_rs::port::api::{FORMAT_PAYLOAD, Stored, UndecodableValue, decode};
use py_sqlite::Cursor;
use py_value::{DecodeError, PyError, PyInt, PyValue};
use rusqlite::functions::FunctionFlags;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::limits::Limit;
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Reviewed tables per database (`TABLES`), separated by spaces; nothing else is ever readable.
pub const TABLES: [(&str, &[&str]); 3] = [
    (
        "power",
        &[
            "source_catalogs snapshots streets changes poll_runs address_subscriptions",
            "address_street_responses address_street_heads address_building_heads",
            "address_street_checks address_snapshots address_events address_group_overrides",
            "address_group_lookup_cache address_group_lookup_budget client_users",
            "client_subscriptions client_telegram_blocks client_notifications",
            "client_notification_absences client_notification_import_baselines",
            "client_notification_deliveries integration_addresses integration_events",
            "integration_meta integration_schedule_fallbacks integration_watches",
            "integration_clients integration_subscription_links",
            "integration_subscription_bootstraps mqtt_accounts mqtt_deliveries",
            "schedule_fallback_cache",
        ],
    ),
    ("kd", &["kd_subs kd_pushes"]),
    ("yasno", &["yasno_subs yasno_pushes"]),
];
pub const LABELS: [(&str, &str); 3] = [
    (
        "power",
        "All regions, schedules, addresses, history, users, subscriptions and deliveries",
    ),
    ("kd", "Kyiv Digital subscriptions and push history"),
    ("yasno", "YASNO subscriptions and push history"),
];
/// SQL functions a query may call (`FUNCTIONS`), lower case, separated by spaces.
pub const FUNCTIONS: [&str; 8] = [
    "abs avg char coalesce concat concat_ws count date datetime floor ceil ceiling format glob",
    "group_concat hex if ifnull iif instr json json_array json_array_length json_error_position",
    "json_extract json_insert json_object json_patch json_pretty json_quote json_remove",
    "json_replace json_set json_text json_type json_valid json_group_array json_group_object",
    "julianday length like likelihood likely lower ltrim max min nullif octet_length printf quote",
    "replace round rtrim sign strftime string_agg substr substring sum time timediff total trim",
    "typeof unicode unixepoch unlikely upper row_number rank dense_rank percent_rank cume_dist",
    "ntile lag lead first_value last_value nth_value",
];
pub const MAX_ROWS: i64 = 500;
pub const MAX_COLUMNS: i64 = 32;
pub const MAX_RESULT_BYTES: i64 = 4 * 1024 * 1024;
pub const QUERY_SECONDS: f64 = 3.0;
const MAX_SQL_BYTES: usize = 16384;
const SECRET_PARTS: [&str; 5] = ["token", "password", "secret", "credential", "private_key"];
const EXCLUDED: &str =
    "Credentials, sessions, provider authentication, proxy secrets and internal configuration";
/// `_ResultLimit(ValueError)`: a cell or row cannot fit in the remaining result budget.
pub const RESULT_LIMIT: &str = "_ResultLimit";
const ROW_LIMIT: &str = "Row exceeds the 4 MiB result limit; select fewer columns or use substr";
const SQL_SHAPE: &str = "sql must be a single SELECT statement of at most 16 KiB";
const PARAMETERS_SHAPE: &str = "parameters must be a list or object of at most 100 values";
const REJECTED: &str =
    "Query rejected: only bounded SELECTs over exported tables and columns are allowed";
const TOOLS: &str = "list_databases list_tables describe_table read_rows query";

fn value_error(message: impl Into<String>) -> PyError {
    PyError::new("ValueError", message)
}

fn dict(items: impl IntoIterator<Item = (&'static str, PyValue)>) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn int(value: i64) -> PyValue {
    PyValue::Int(PyInt::Small(value))
}

/// The reviewed tables of a database, `None` for a name that is not in `TABLES`.
pub fn exported_tables(database: &str) -> Option<impl Iterator<Item = &'static str>> {
    let (_, tables) = TABLES.iter().find(|(name, _)| *name == database)?;
    Some(tables.iter().flat_map(|t| t.split(' ')))
}

/// `_quote`: an SQL identifier in double quotes.
pub fn quote(identifier: &str) -> String {
    format!(r#""{}""#, identifier.replace('"', r#""""#))
}

/// `_secret`: a column whose lower-case name holds a credential word is never exported.
pub fn secret(column: &str) -> bool {
    let lower = column.to_lowercase();
    SECRET_PARTS.iter().any(|part| lower.contains(part))
}

/// `_integer`: an `int` (not a `bool`) in `minimum..=maximum`.
pub fn integer(value: &PyValue, name: &str, minimum: i64, maximum: i64) -> Result<i64, PyError> {
    match value {
        PyValue::Int(PyInt::Small(v)) if (minimum..=maximum).contains(v) => Ok(*v),
        _ => Err(value_error(format!(
            "{name} must be an integer between {minimum} and {maximum}"
        ))),
    }
}

/// `_QUERY_SLOTS`, a `BoundedSemaphore(2)` shared by every MCP query of the process.
static QUERY_SLOTS: AtomicUsize = AtomicUsize::new(2);

/// A held query slot; dropping it releases the slot.
pub struct QuerySlot(());

impl Drop for QuerySlot {
    fn drop(&mut self) {
        QUERY_SLOTS.fetch_add(1, Ordering::SeqCst);
    }
}

/// `_query_slot`: a slot, or the capacity error at once (never waits).
pub fn query_slot() -> Result<QuerySlot, PyError> {
    let taken = QUERY_SLOTS.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
    let capacity = || value_error("MCP query capacity reached; retry shortly");
    taken.map(|_| QuerySlot(())).map_err(|_| capacity())
}

fn result_limit(message: &str) -> PyError {
    PyError::new(RESULT_LIMIT, message)
}

/// `_value`: a result cell. A BLOB that decodes (zlib, or zdict with `dictionary`) to JSON
/// becomes that value; any other BLOB becomes `{"encoding": "base64", "data": ...}`.
pub fn value(
    cell: Value,
    max_bytes: usize,
    dictionary: impl FnOnce(u32) -> Option<Vec<u8>>,
) -> Result<PyValue, PyError> {
    let blob = match cell {
        Value::Blob(blob) => blob,
        Value::Null => return Ok(PyValue::Null),
        Value::Integer(i) => return Ok(int(i)),
        Value::Real(x) => return Ok(PyValue::Float(x)),
        Value::Text(text) => return Ok(PyValue::Str(text)),
    };
    match decode(Stored::Bytes(&blob), dictionary, max_bytes) {
        Ok(Some(text)) => match py_value::loads(&text) {
            Ok(value) => return Ok(value),
            Err(DecodeError::Json(_)) => {}
            Err(DecodeError::Other(error)) => return Err(error),
        },
        Err(UndecodableValue::TooLarge) => {
            return Err(result_limit(
                "Decoded cell exceeds the 4 MiB result limit; select fewer columns",
            ));
        }
        Ok(None) | Err(_) => {}
    }
    // Check base64 expansion before allocating its encoded copy.
    let wrapper = r#"{"encoding": "base64", "data": ""}"#.len();
    if 4 * blob.len().div_ceil(3) + wrapper > max_bytes {
        return Err(result_limit(
            "Encoded cell exceeds the 4 MiB result limit; select fewer columns",
        ));
    }
    let data = base64::engine::general_purpose::STANDARD.encode(&blob);
    Ok(dict([
        ("encoding", PyValue::Str("base64".into())),
        ("data", PyValue::Str(data)),
    ]))
}

/// The byte length of `json.dumps(value, ensure_ascii=False, allow_nan=False)` in UTF-8, or its
/// `ValueError` for NaN and infinities.
pub fn dumps_len(value: &PyValue) -> Result<usize, PyError> {
    let separators = |n: usize| 2 * n.saturating_sub(1);
    Ok(match value {
        PyValue::Null | PyValue::Bool(true) => 4,
        PyValue::Bool(false) => 5,
        PyValue::Int(i) => i.to_string().len(),
        PyValue::Float(x) if !x.is_finite() => {
            return Err(value_error(format!(
                "Out of range float values are not JSON compliant: {}",
                py_value::float_str(*x)
            )));
        }
        PyValue::Float(x) => py_json::float_repr(*x).len(),
        PyValue::Str(s) => str_len(s),
        PyValue::List(items) => {
            let start = 2 + separators(items.len());
            items.iter().try_fold(start, |n, v| Ok(n + dumps_len(v)?))?
        }
        PyValue::Dict(map) => {
            let start = 2 + separators(map.len());
            map.iter()
                .try_fold(start, |n, (k, v)| Ok(n + str_len(k) + 2 + dumps_len(v)?))?
        }
    })
}

/// A JSON string with `ensure_ascii=False`: quotes, `"` `\` and the five short escapes take two
/// bytes, other C0 controls six (`\u00XX`), everything else its UTF-8 bytes.
fn str_len(text: &str) -> usize {
    2 + text
        .chars()
        .map(|c| match c as u32 {
            0x22 | 0x5c | 0x0a | 0x0d | 0x09 | 0x08 | 0x0c => 2,
            0..0x20 => 6,
            _ => c.len_utf8(),
        })
        .sum::<usize>()
}

/// `_json_text`: SQL `json_text(value)`, the stored JSON text of a compressed cell, NULL if it
/// cannot be decoded; other values pass through.
pub fn json_text(value: ValueRef<'_>, dictionaries: &HashMap<u32, Vec<u8>>) -> Value {
    match value {
        ValueRef::Blob(blob) => {
            let found = |key| dictionaries.get(&key).cloned();
            match decode(Stored::Bytes(blob), found, MAX_RESULT_BYTES as usize) {
                Ok(Some(text)) => Value::Text(text.into_owned()),
                Ok(None) | Err(_) => Value::Null,
            }
        }
        other => py_sqlite::owned(other),
    }
}

/// One exported column of `PRAGMA table_info`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub r#type: String,
    pub nullable: bool,
    pub primary_key: bool,
}

impl Column {
    fn to_value(&self) -> PyValue {
        dict([
            ("name", PyValue::Str(self.name.clone())),
            ("type", PyValue::Str(self.r#type.clone())),
            ("nullable", PyValue::Bool(self.nullable)),
            ("primary_key", PyValue::Bool(self.primary_key)),
        ])
    }

    fn list(columns: &[Column]) -> PyValue {
        PyValue::List(columns.iter().map(Column::to_value).collect())
    }
}

/// Exported tables (sorted) and their non-secret columns.
pub type Schema = BTreeMap<String, Vec<Column>>;

/// `McpReader._schema`: the reviewed tables present in the file, without secret columns.
pub fn schema(conn: &Connection, database: &str) -> rusqlite::Result<Schema> {
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type='table'")?;
    let tables = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<String>>>()?;
    let mut out = Schema::new();
    for table in exported_tables(database).into_iter().flatten() {
        if !tables.contains(table) {
            continue;
        }
        let mut info = conn.prepare(&format!("PRAGMA table_info({})", quote(table)))?;
        let columns = info.query_map([], |row| {
            Ok(Column {
                name: row.get(1)?,
                r#type: row.get(2)?,
                nullable: row.get::<_, i64>(3)? == 0,
                primary_key: row.get::<_, i64>(5)? != 0,
            })
        })?;
        let columns = columns.collect::<rusqlite::Result<Vec<_>>>()?;
        out.insert(
            table.to_string(),
            columns.into_iter().filter(|c| !secret(&c.name)).collect(),
        );
    }
    Ok(out)
}

/// The authorizer action codes the original names (`sqlite3.SQLITE_READ`, ...).
pub const SQLITE_READ: i32 = 20;
pub const SQLITE_SELECT: i32 = 21;
pub const SQLITE_FUNCTION: i32 = 31;
pub const SQLITE_RECURSIVE: i32 = 33;

/// A request's action code and first two arguments, as Python's `sqlite3` hands them over.
fn raw(action: AuthAction<'_>) -> (i32, Option<&str>, Option<&str>) {
    match action {
        AuthAction::Select => (SQLITE_SELECT, None, None),
        AuthAction::Recursive => (SQLITE_RECURSIVE, None, None),
        AuthAction::Read {
            table_name,
            column_name,
        } => (SQLITE_READ, Some(table_name), Some(column_name)),
        AuthAction::Function { function_name } => (SQLITE_FUNCTION, None, Some(function_name)),
        AuthAction::Unknown { code, arg1, arg2 } => (code, arg1, arg2),
        _ => (-1, None, None),
    }
}

/// `McpReader._authorizer`: the SQLite authorizer of a query.
#[derive(Clone, Debug, Default)]
pub struct Authorizer {
    columns: HashMap<String, HashSet<String>>,
    views: HashSet<String>,
}

impl Authorizer {
    /// From the exported schema and the names of the stored views.
    pub fn new(schema: &Schema, views: &[String]) -> Self {
        let names = |cols: &[Column]| cols.iter().map(|c| c.name.to_lowercase()).collect();
        Self {
            columns: schema.iter().map(|(t, c)| (t.clone(), names(c))).collect(),
            views: views.iter().map(|v| v.to_lowercase()).collect(),
        }
    }

    /// The callback: `true` for `SQLITE_OK`, `false` for `SQLITE_DENY`.
    pub fn allows(
        &self,
        action: i32,
        first: Option<&str>,
        second: Option<&str>,
        db_name: Option<&str>,
        trigger: Option<&str>,
    ) -> bool {
        // SQLite can flatten COUNT/EXISTS over a view without authorizing a read of the view
        // itself; its execution context is rejected as well. CTE contexts stay allowed unless
        // they shadow a stored view.
        if trigger.is_some_and(|t| !t.is_empty() && self.views.contains(&t.to_lowercase())) {
            return false;
        }
        match action {
            SQLITE_SELECT | SQLITE_RECURSIVE => true,
            SQLITE_READ => {
                // An empty column is SQLite's count(*) read.
                let Some(allowed) = self.columns.get(&first.unwrap_or("").to_lowercase()) else {
                    return false;
                };
                match second.filter(|c| !c.is_empty()) {
                    None => matches!(db_name, Some("main") | None),
                    Some(column) => {
                        let column = column.to_lowercase();
                        db_name == Some("main")
                            && (allowed.contains(&column)
                                || ["rowid", "oid", "_rowid_"].contains(&column.as_str()))
                    }
                }
            }
            SQLITE_FUNCTION => {
                let name = second.unwrap_or("").to_lowercase();
                FUNCTIONS.iter().any(|f| f.split(' ').any(|f| f == name))
            }
            _ => false,
        }
    }

    /// `conn.set_authorizer(...)`.
    pub fn install(self, conn: &Connection) -> rusqlite::Result<()> {
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            let (action, first, second) = raw(ctx.action);
            if self.allows(action, first, second, ctx.database_name, ctx.accessor) {
                Authorization::Allow
            } else {
                Authorization::Deny
            }
        }));
        Ok(())
    }
}

/// `McpReader._journal_dictionaries`: the payload dictionaries whose key is their Adler-32 (an
/// INTEGER or REAL equal to it, as Python's `==` compares them). Read before the authorizer is
/// set: the internal table itself is never exported.
pub fn journal_dictionaries(conn: &Connection) -> rusqlite::Result<HashMap<u32, Vec<u8>>> {
    let sql = "SELECT 1 FROM sqlite_master WHERE type='table' AND name='integration_codec_dicts'";
    if conn.query_row(sql, [], |_| Ok(())).optional()?.is_none() {
        return Ok(HashMap::new());
    }
    let mut stmt =
        conn.prepare("SELECT adler32,zdict FROM integration_codec_dicts WHERE format=?")?;
    let mut rows = stmt.query([FORMAT_PAYLOAD])?;
    let mut out = HashMap::new();
    while let Some(row) = rows.next()? {
        let (key, zdict): (Value, Value) = (row.get(0)?, row.get(1)?);
        let Value::Blob(zdict) = zdict else { continue };
        let adler = zlib_rs::adler32::adler32(1, &zdict);
        let equal = match key {
            Value::Integer(key) => key == i64::from(adler),
            Value::Real(key) => key == f64::from(adler),
            _ => false,
        };
        if equal {
            out.insert(adler, zdict);
        }
    }
    Ok(out)
}

/// An exception inside `query`'s `try`; `?` gives a rusqlite error its `sqlite3` class.
#[derive(Debug)]
struct Fail(PyError);

impl From<rusqlite::Error> for Fail {
    fn from(error: rusqlite::Error) -> Self {
        Fail(py_sqlite::error(&error))
    }
}

impl From<PyError> for Fail {
    fn from(error: PyError) -> Self {
        Fail(error)
    }
}

/// `except (sqlite3.Error, OverflowError)` in `query`: `sqlite3.Error` and its subclasses.
const REJECTED_CLASSES: &str = "Error DatabaseError OperationalError ProgrammingError \
    IntegrityError InterfaceError InternalError DataError NotSupportedError OverflowError";

/// The rows of one query (`McpReader._result`), within `limit` rows and the 4 MiB budget.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryResult {
    pub database: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<PyValue>>,
    pub truncated: bool,
}

impl QueryResult {
    /// `{"database", "columns", "rows", "returned", "truncated"}`, as `query` returns it.
    pub fn to_map(&self) -> IndexMap<String, PyValue> {
        let columns = self.columns.iter().cloned().map(PyValue::Str);
        let rows = self.rows.iter().cloned().map(PyValue::List);
        let items = [
            ("database", PyValue::Str(self.database.clone())),
            ("columns", PyValue::List(columns.collect())),
            ("rows", PyValue::List(rows.collect())),
            ("returned", int(self.rows.len() as i64)),
            ("truncated", PyValue::Bool(self.truncated)),
        ];
        items.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }
}

fn result(
    database: &str,
    cursor: &mut Cursor<'_>,
    limit: usize,
    dictionaries: &HashMap<u32, Vec<u8>>,
) -> Result<QueryResult, Fail> {
    let columns = cursor.names().to_vec();
    let (mut rows, mut size, mut truncated) = (Vec::new(), 0i64, false);
    while let Some(raw) = cursor.next_row().map_err(Fail)? {
        if rows.len() == limit {
            truncated = true;
            break;
        }
        // Reserve array brackets and separators, then decode one cell at a time, so repeated
        // compressed columns cannot each allocate 4 MiB before the row is found too large.
        let mut row = Vec::with_capacity(raw.len());
        let mut row_size = 2 + 2 * (raw.len() as i64 - 1).max(0);
        let cells = || -> Result<(), PyError> {
            for cell in raw {
                let remaining = MAX_RESULT_BYTES - size - row_size;
                if remaining <= 0 {
                    return Err(result_limit(ROW_LIMIT));
                }
                let value = value(cell, remaining as usize, |key| {
                    dictionaries.get(&key).cloned()
                })?;
                let cell_size = dumps_len(&value)? as i64;
                if cell_size > remaining {
                    return Err(result_limit(ROW_LIMIT));
                }
                row.push(value);
                row_size += cell_size;
            }
            Ok(())
        };
        match cells() {
            Err(error) if error.class == RESULT_LIMIT && !rows.is_empty() => {
                truncated = true;
                break;
            }
            Err(error) => return Err(Fail(error)),
            Ok(()) => {}
        }
        size += row_size;
        rows.push(row);
    }
    Ok(QueryResult {
        database: database.to_string(),
        columns,
        rows,
        truncated,
    })
}

/// Arguments of `read_rows`. The original's defaults: `columns`, `filters` and `order_by`
/// `None`, `descending` `False`, `limit` 100, `offset` 0.
#[derive(Clone, Debug, PartialEq)]
pub struct ReadRows {
    pub database: PyValue,
    pub table: PyValue,
    pub columns: PyValue,
    pub filters: PyValue,
    pub order_by: PyValue,
    pub descending: PyValue,
    pub limit: PyValue,
    pub offset: PyValue,
}

type Hook = Box<dyn Fn() -> rusqlite::Result<()> + Send + Sync>;

/// `McpReader`: bounded queries over the business databases by name.
pub struct McpReader {
    /// Database name to file, for names in `TABLES` only, in the caller's order.
    pub paths: IndexMap<String, PathBuf>,
    /// `QUERY_SECONDS`: the execution deadline of a connection.
    pub query_seconds: f64,
    /// Test seam: runs right after a query has read the journal dictionaries.
    pub after_dictionaries: Option<Hook>,
}

impl McpReader {
    pub fn new(paths: impl IntoIterator<Item = (String, PathBuf)>) -> Self {
        let paths = paths
            .into_iter()
            .filter(|(name, _)| exported_tables(name).is_some())
            .collect();
        Self {
            paths,
            query_seconds: QUERY_SECONDS,
            after_dictionaries: None,
        }
    }

    pub fn list_databases(&self) -> PyValue {
        let label = |name: &str| {
            LABELS
                .iter()
                .find(|(n, _)| *n == name)
                .map_or("", |(_, l)| *l)
        };
        let databases = self.paths.iter().map(|(name, path)| {
            dict([
                ("id", PyValue::Str(name.clone())),
                ("description", PyValue::Str(label(name).to_string())),
                ("available", PyValue::Bool(path.is_file())),
            ])
        });
        dict([
            ("databases", PyValue::List(databases.collect())),
            ("read_only", PyValue::Bool(true)),
            ("max_rows", int(MAX_ROWS)),
            ("max_result_bytes", int(MAX_RESULT_BYTES)),
            ("excluded", PyValue::Str(EXCLUDED.to_string())),
        ])
    }

    /// `McpReader._connection`: a read-only handle with the query limits and the deadline,
    /// and the database name it was opened for.
    fn open<'a>(&self, database: &'a PyValue) -> Result<(Connection, &'a str), Fail> {
        let unknown = || value_error("Unknown database; use list_databases");
        let PyValue::Str(name) = database else {
            return Err(unknown().into());
        };
        let path = self.paths.get(name).ok_or_else(unknown)?;
        let path = std::path::absolute(path).unwrap_or_else(|_| path.clone());
        if !path.is_file() {
            return Err(value_error("Database is not available yet").into());
        }
        // A read-only open is independent of the application writer and cannot create files.
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&path, flags)?;
        conn.busy_timeout(Duration::from_secs(1))?;
        conn.execute_batch("PRAGMA query_only=ON")?;
        conn.execute_batch("PRAGMA trusted_schema=OFF")?;
        conn.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, MAX_SQL_BYTES as i32)?;
        conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_RESULT_BYTES as i32)?;
        conn.set_limit(Limit::SQLITE_LIMIT_LIKE_PATTERN_LENGTH, 256)?;
        conn.set_limit(Limit::SQLITE_LIMIT_COLUMN, MAX_COLUMNS as i32)?;
        conn.set_limit(Limit::SQLITE_LIMIT_EXPR_DEPTH, 50)?;
        conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?;
        let now = Instant::now();
        let deadline = match Duration::try_from_secs_f64(self.query_seconds) {
            Ok(seconds) => now.checked_add(seconds),
            Err(_) if self.query_seconds > 0.0 => None,
            Err(_) => Some(now),
        };
        let expired = move || deadline.is_some_and(|d| Instant::now() > d);
        conn.progress_handler(1000, Some(expired));
        Ok((conn, name))
    }

    fn tables(&self, database: &PyValue) -> Result<Schema, PyError> {
        let (conn, name) = self.open(database).map_err(|Fail(e)| e)?;
        schema(&conn, name).map_err(|e| py_sqlite::error(&e))
    }

    pub fn list_tables(&self, database: &PyValue) -> Result<PyValue, PyError> {
        let tables = self.tables(database)?;
        let tables = tables.iter().map(|(t, c)| (t.clone(), Column::list(c)));
        Ok(dict([
            ("database", database.clone()),
            ("tables", PyValue::Dict(tables.collect())),
        ]))
    }

    /// The exported columns of a table (`describe_table(...)["columns"]`).
    pub fn columns(&self, database: &PyValue, table: &PyValue) -> Result<Vec<Column>, PyError> {
        let mut tables = self.tables(database)?;
        let table = match table {
            PyValue::Str(table) => tables.remove(table),
            _ => None,
        };
        table.ok_or_else(|| value_error("Table is not exported; use list_tables"))
    }

    pub fn describe_table(&self, database: &PyValue, table: &PyValue) -> Result<PyValue, PyError> {
        let columns = self.columns(database, table)?;
        Ok(dict([
            ("database", database.clone()),
            ("table", table.clone()),
            ("columns", Column::list(&columns)),
            ("read_only", PyValue::Bool(true)),
        ]))
    }

    /// `query`: one bounded SELECT; `parameters` `None` is no parameters.
    pub fn query(
        &self,
        database: &PyValue,
        sql: &PyValue,
        parameters: &PyValue,
        limit: &PyValue,
    ) -> Result<PyValue, PyError> {
        let result = self.query_result(database, sql, parameters, limit)?;
        Ok(PyValue::Dict(result.to_map()))
    }

    /// The typed result of `query`.
    pub fn query_result(
        &self,
        database: &PyValue,
        sql: &PyValue,
        parameters: &PyValue,
        limit: &PyValue,
    ) -> Result<QueryResult, PyError> {
        let limit = integer(limit, "limit", 1, MAX_ROWS)?;
        let sql = match sql {
            PyValue::Str(sql) if !py_text::strip(sql).is_empty() && sql.len() <= MAX_SQL_BYTES => {
                sql
            }
            _ => return Err(value_error(SQL_SHAPE)),
        };
        let parameters = match parameters {
            PyValue::Null => &PyValue::List(Vec::new()),
            other => other,
        };
        let values: Vec<&PyValue> = match parameters {
            PyValue::List(items) if items.len() <= 100 => items.iter().collect(),
            PyValue::Dict(map) if map.len() <= 100 => map.values().collect(),
            _ => return Err(value_error(PARAMETERS_SHAPE)),
        };
        let scalar = |v: &&PyValue| {
            matches!(
                v,
                PyValue::Null | PyValue::Int(_) | PyValue::Float(_) | PyValue::Str(_)
            )
        };
        if !values.iter().all(scalar) {
            return Err(value_error("SQL parameters must be scalar JSON values"));
        }
        let _slot = query_slot()?;
        let rejected = |class| REJECTED_CLASSES.split_whitespace().any(|c| c == class);
        let answer = self.run_query(database, sql, parameters, limit as usize);
        answer.map_err(|Fail(e)| {
            if rejected(e.class) {
                value_error(REJECTED)
            } else {
                e
            }
        })
    }

    fn run_query(
        &self,
        database: &PyValue,
        sql: &str,
        parameters: &PyValue,
        limit: usize,
    ) -> Result<QueryResult, Fail> {
        let (conn, name) = self.open(database)?;
        // One read snapshot for the journal dictionaries and the query: a concurrent prune
        // cannot pair rows with dictionaries of another snapshot.
        conn.execute_batch("BEGIN")?;
        let dictionaries = Arc::new(journal_dictionaries(&conn)?);
        if let Some(hook) = &self.after_dictionaries {
            hook()?;
        }
        let found = Arc::clone(&dictionaries);
        conn.create_scalar_function(
            "json_text",
            1,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            move |ctx| match ctx.get_raw(0) {
                ValueRef::Text(bytes) if std::str::from_utf8(bytes).is_err() => {
                    Err(rusqlite::Error::UserFunctionError(
                        "user-defined function raised exception".into(),
                    ))
                }
                value => Ok(json_text(value, &found)),
            },
        )?;
        let schema = schema(&conn, name)?;
        let mut views = conn.prepare("SELECT name FROM sqlite_master WHERE type='view'")?;
        let views = views
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Authorizer::new(&schema, &views).install(&conn)?;
        let mut stmt = py_sqlite::prepare(&conn, sql).map_err(Fail)?;
        let mut cursor = stmt.execute(parameters).map_err(Fail)?;
        if cursor.names().is_empty() {
            return Err(value_error("Only SELECT queries are allowed").into());
        }
        result(name, &mut cursor, limit, &dictionaries)
    }

    /// `read_rows`: rows of one exported table, filtered by exact values, in a stable order.
    pub fn read_rows(&self, args: &ReadRows) -> Result<PyValue, PyError> {
        let limit = integer(&args.limit, "limit", 1, MAX_ROWS)?;
        let offset = integer(&args.offset, "offset", 0, 1_000_000)?;
        let PyValue::Bool(descending) = args.descending else {
            return Err(value_error("descending must be a boolean"));
        };
        let schema = self.columns(&args.database, &args.table)?;
        let PyValue::Str(table) = &args.table else {
            return Err(value_error("Table is not exported; use list_tables"));
        };
        let available: HashSet<&str> = schema.iter().map(|c| c.name.as_str()).collect();
        let names: Vec<PyValue> = schema
            .iter()
            .map(|c| PyValue::Str(c.name.clone()))
            .collect();
        let columns = match &args.columns {
            PyValue::Null => &names,
            PyValue::List(items) => items,
            _ => return Err(value_error("columns must be exported column names")),
        };
        let exported = |c: &PyValue| matches!(c, PyValue::Str(c) if available.contains(c.as_str()));
        if columns.is_empty() || columns.len() as i64 > MAX_COLUMNS || !columns.iter().all(exported)
        {
            return Err(value_error("columns must be exported column names"));
        }
        let columns: Vec<&str> = columns
            .iter()
            .filter_map(|c| match c {
                PyValue::Str(c) => Some(c.as_str()),
                _ => None,
            })
            .collect();
        let empty = IndexMap::new();
        let filters = match &args.filters {
            PyValue::Null => &empty,
            PyValue::Dict(map)
                if map.len() <= 20 && map.keys().all(|c| available.contains(c.as_str())) =>
            {
                map
            }
            _ => {
                return Err(value_error(
                    "filters must map exported column names to exact values",
                ));
            }
        };
        let order_by = match &args.order_by {
            PyValue::Null => None,
            PyValue::Str(column) if available.contains(column.as_str()) => Some(column.as_str()),
            _ => return Err(value_error("order_by must be an exported column name")),
        };
        // A primary key gives stable pagination for the ordinary read tool.
        let keys: Vec<&str> = schema
            .iter()
            .filter(|c| c.primary_key)
            .map(|c| c.name.as_str())
            .collect();
        let order_by = order_by.or(keys.first().copied()).unwrap_or(columns[0]);
        let expression = |column: &str| {
            // State projection filters, sorting and results keep their original TEXT semantics.
            if table == "integration_addresses" && column == "state_json" {
                r#"coalesce(json_text("state_json"),"state_json")"#.to_string()
            } else {
                quote(column)
            }
        };
        let selected: Vec<String> = columns
            .iter()
            .map(|c| expression(c) + " AS " + &quote(c))
            .collect();
        let mut sql = format!("SELECT {} FROM {}", selected.join(","), quote(table));
        let mut params: Vec<PyValue> = filters.values().cloned().collect();
        if !filters.is_empty() {
            let terms: Vec<String> = filters.keys().map(|c| expression(c) + " IS ?").collect();
            sql += &format!(" WHERE {}", terms.join(" AND "));
        }
        sql += &format!(
            " ORDER BY {}{}",
            expression(order_by),
            if descending { " DESC" } else { " ASC" }
        );
        // Tie-break by every remaining primary-key column for composite keys.
        for key in keys.iter().filter(|k| **k != order_by) {
            sql += &format!(",{}", quote(key));
        }
        sql += " LIMIT ? OFFSET ?";
        params.extend([int(limit + 1), int(offset)]);
        let params = PyValue::List(params);
        let result = self.query_result(&args.database, &PyValue::Str(sql), &params, &int(limit))?;
        let next = int(offset + result.rows.len() as i64);
        let mut answer = result.to_map();
        answer.insert("table".into(), args.table.clone());
        answer.insert("offset".into(), int(offset));
        let next = if result.truncated {
            next
        } else {
            PyValue::Null
        };
        answer.insert("next_offset".into(), next);
        Ok(PyValue::Dict(answer))
    }

    /// `call`: one MCP tool by name with its keyword arguments.
    pub fn call(&self, name: &PyValue, arguments: &PyValue) -> Result<PyValue, PyError> {
        let tool = match name {
            PyValue::List(_) | PyValue::Dict(_) => {
                return Err(PyError::new(
                    "TypeError",
                    format!("unhashable type: '{}'", name.type_name()),
                ));
            }
            PyValue::Str(tool) if TOOLS.split(' ').any(|t| t == tool) => tool.as_str(),
            _ => return Err(value_error("Unknown read-only tool")),
        };
        let invalid = || value_error("Invalid tool arguments");
        let PyValue::Dict(arguments) = arguments else {
            return Err(invalid());
        };
        // `getattr(self, name)(**arguments)`: a TypeError for an unknown or missing argument.
        let (names, required) = match tool {
            "list_databases" => ("", 0),
            "list_tables" => ("database", 1),
            "describe_table" => ("database table", 2),
            "query" => ("database sql parameters limit", 2),
            _ => (
                "database table columns filters order_by descending limit offset",
                2,
            ),
        };
        let names: Vec<&str> = names.split_whitespace().collect();
        let unknown = arguments.keys().any(|k| !names.contains(&k.as_str()));
        if unknown
            || names[..required]
                .iter()
                .any(|n| !arguments.contains_key(*n))
        {
            return Err(invalid());
        }
        let arg = |n: &str, default| arguments.get(n).cloned().unwrap_or(default);
        let database = arg("database", PyValue::Null);
        match tool {
            "list_databases" => Ok(self.list_databases()),
            "list_tables" => self.list_tables(&database),
            "describe_table" => self.describe_table(&database, &arg("table", PyValue::Null)),
            "query" => self.query(
                &database,
                &arg("sql", PyValue::Null),
                &arg("parameters", PyValue::Null),
                &arg("limit", int(100)),
            ),
            _ => self.read_rows(&ReadRows {
                database,
                table: arg("table", PyValue::Null),
                columns: arg("columns", PyValue::Null),
                filters: arg("filters", PyValue::Null),
                order_by: arg("order_by", PyValue::Null),
                descending: arg("descending", PyValue::Bool(false)),
                limit: arg("limit", int(100)),
                offset: arg("offset", int(0)),
            }),
        }
    }
}
