//! `StreetSweepStore`: sweep jobs, the provider's health and street outcomes in the shared
//! database (tables `address_sweep_jobs`, `address_sweep_health`, `address_sweep_streets`).

use std::sync::Arc;

use db_rs::port::api::{Clock, Database, iso, sqlite_error};
use indexmap::IndexMap;
use py_value::{PyError, PyInt, PyValue};
use rusqlite::Connection;
use rusqlite::types::Value;

use super::sql;

/// `MODES`.
pub const MODES: [&str; 2] = ["all", "missing"];
const STATES: [&str; 4] = ["idle", "running", "waiting", "paused"];
const PAUSE_REASONS: [&str; 3] = ["operator", "provider_failures", "source_disabled"];
/// `MAX_SLOWDOWN`.
pub const MAX_SLOWDOWN: f64 = 16.0;

#[rustfmt::skip]
const JOB_COLUMNS: [(&str, &str); 30] = [
    ("state", "TEXT NOT NULL DEFAULT 'idle'"), ("paused_reason", "TEXT"),
    ("generation", "INTEGER NOT NULL DEFAULT 0"), ("delay_seconds", "REAL NOT NULL DEFAULT 10"),
    ("period_seconds", "INTEGER NOT NULL DEFAULT 86400"),
    ("use_proxy", "INTEGER NOT NULL DEFAULT 0 CHECK (use_proxy IN (0,1))"),
    ("catalog_revision", "INTEGER"), ("cursor_settlement", "TEXT"), ("cursor_street", "TEXT"),
    ("pass_started_at", "TEXT"), ("previous_pass_finished_at", "TEXT"),
    ("pass_total", "INTEGER NOT NULL DEFAULT 0"), ("pass_ok", "INTEGER NOT NULL DEFAULT 0"),
    ("pass_errors", "INTEGER NOT NULL DEFAULT 0"), ("pass_skipped", "INTEGER NOT NULL DEFAULT 0"),
    ("pass_provider_failures", "INTEGER NOT NULL DEFAULT 0"), ("pass_houses", "INTEGER NOT NULL DEFAULT 0"),
    ("pass_grouped_houses", "INTEGER NOT NULL DEFAULT 0"), ("pass_new_houses", "INTEGER NOT NULL DEFAULT 0"),
    ("pass_new_streets", "INTEGER NOT NULL DEFAULT 0"), ("last_pass_json", "TEXT"), ("next_pass_at", "TEXT"),
    ("recent_errors_json", "TEXT NOT NULL DEFAULT '[]'"), ("total_requests", "INTEGER NOT NULL DEFAULT 0"),
    ("total_ok", "INTEGER NOT NULL DEFAULT 0"), ("total_errors", "INTEGER NOT NULL DEFAULT 0"),
    ("total_houses", "INTEGER NOT NULL DEFAULT 0"), ("total_new_houses", "INTEGER NOT NULL DEFAULT 0"),
    ("created_at", "TEXT NOT NULL DEFAULT ''"), ("updated_at", "TEXT NOT NULL DEFAULT ''"),
];
#[rustfmt::skip]
const HEALTH_COLUMNS: [(&str, &str); 7] = [
    ("slowdown", "REAL NOT NULL DEFAULT 1"), ("consecutive_failures", "INTEGER NOT NULL DEFAULT 0"),
    ("success_streak", "INTEGER NOT NULL DEFAULT 0"), ("backoff_until", "TEXT"),
    ("avg_request_seconds", "REAL"), ("last_failure_kind", "TEXT"), ("updated_at", "TEXT NOT NULL DEFAULT ''"),
];
#[rustfmt::skip]
const STREET_COLUMNS: [(&str, &str); 10] = [
    ("mode", "TEXT NOT NULL DEFAULT ''"), ("outcome", "TEXT NOT NULL DEFAULT ''"),
    ("last_swept_at", "TEXT NOT NULL DEFAULT ''"), ("houses", "INTEGER NOT NULL DEFAULT 0"),
    ("new_houses", "INTEGER NOT NULL DEFAULT 0"), ("grouped_houses", "INTEGER NOT NULL DEFAULT 0"),
    ("failures", "INTEGER NOT NULL DEFAULT 0"), ("provider_failures", "INTEGER NOT NULL DEFAULT 0"),
    ("next_retry_at", "TEXT"), ("error", "TEXT"),
];
/// `_PASS_COUNTERS`.
pub const PASS_COUNTERS: [&str; 9] = [
    "pass_total",
    "pass_ok",
    "pass_errors",
    "pass_skipped",
    "pass_provider_failures",
    "pass_houses",
    "pass_grouped_houses",
    "pass_new_houses",
    "pass_new_streets",
];

/// The changes of a job row, in the original's dict order (`{**a, **b}` keeps a key's place).
pub type Changes = IndexMap<&'static str, PyValue>;

/// `_CLEARED_PASS`.
pub fn cleared_pass() -> Changes {
    let mut changes: Changes = [
        "pass_started_at",
        "previous_pass_finished_at",
        "cursor_settlement",
        "cursor_street",
        "catalog_revision",
    ]
    .into_iter()
    .map(|name| (name, PyValue::Null))
    .collect();
    for name in PASS_COUNTERS {
        changes.insert(name, int(0));
    }
    changes
}

pub(crate) fn int(value: i64) -> PyValue {
    PyValue::Int(PyInt::Small(value))
}

pub(crate) fn text(value: &str) -> PyValue {
    PyValue::Str(value.to_string())
}

pub(crate) fn opt_text(value: Option<&str>) -> PyValue {
    value.map_or(PyValue::Null, text)
}

/// The defaults a job row is created with (`_defaults(mode)`).
#[derive(Clone, Copy, Debug)]
pub struct Defaults {
    pub delay_seconds: f64,
    pub period_seconds: i64,
    pub use_proxy: bool,
}

/// One sweep job (`_job(row)`, or the unsaved default of `_jobs`).
#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    pub source_id: String,
    pub mode: String,
    pub state: String,
    pub paused_reason: Option<String>,
    pub generation: i64,
    pub delay_seconds: f64,
    pub period_seconds: i64,
    pub use_proxy: bool,
    pub catalog_revision: Option<i64>,
    pub cursor_settlement: Option<String>,
    pub cursor_street: Option<String>,
    pub pass_started_at: Option<String>,
    pub previous_pass_finished_at: Option<String>,
    /// `pass_total` ... `pass_new_streets` in [`PASS_COUNTERS`] order.
    pub pass: [i64; 9],
    pub last_pass: Option<PyValue>,
    pub next_pass_at: Option<String>,
    pub recent_errors: Vec<PyValue>,
    /// `total_requests`, `total_ok`, `total_errors`, `total_houses`, `total_new_houses`.
    pub totals: [i64; 5],
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

impl Job {
    /// A pass counter by its column name.
    pub fn counter(&self, name: &str) -> i64 {
        PASS_COUNTERS
            .iter()
            .position(|n| *n == name)
            .map_or(0, |i| self.pass[i])
    }

    /// The unsaved job of `_jobs`.
    pub fn unsaved(source_id: &str, mode: &str, defaults: Defaults) -> Job {
        Job {
            source_id: source_id.to_string(),
            mode: mode.to_string(),
            state: "idle".into(),
            paused_reason: None,
            generation: 0,
            delay_seconds: defaults.delay_seconds,
            period_seconds: defaults.period_seconds,
            use_proxy: defaults.use_proxy,
            catalog_revision: None,
            cursor_settlement: None,
            cursor_street: None,
            pass_started_at: None,
            previous_pass_finished_at: None,
            pass: [0; 9],
            last_pass: None,
            next_pass_at: None,
            recent_errors: Vec::new(),
            totals: [0; 5],
            created_at: None,
            updated_at: None,
        }
    }
}

/// The provider's health of a source (`health(source_id)`).
#[derive(Clone, Debug, PartialEq)]
pub struct Health {
    pub slowdown: f64,
    pub consecutive_failures: i64,
    pub success_streak: i64,
    pub backoff_until: Option<String>,
    pub avg_request_seconds: Option<f64>,
    pub last_failure_kind: Option<String>,
}

/// The saved outcome of a street the sweep reads back (`street(...)`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StreetPrev {
    pub failures: i64,
    pub provider_failures: i64,
    pub next_retry_at: Option<String>,
}

/// A street outcome to save (`street_row`).
#[derive(Clone, Debug, PartialEq)]
pub struct StreetRow {
    pub mode: String,
    pub outcome: String,
    pub last_swept_at: String,
    pub houses: i64,
    pub new_houses: i64,
    pub grouped_houses: i64,
    pub failures: i64,
    pub provider_failures: i64,
    pub next_retry_at: Option<String>,
    pub error: Option<String>,
}

/// The rows of `conn.execute(sql, params)`, with the column names.
pub(crate) fn rows(
    conn: &Connection,
    sql: &str,
    params: &PyValue,
) -> Result<(Vec<String>, Vec<Vec<Value>>), PyError> {
    let mut prepared = py_sqlite::prepare(conn, sql)?;
    let mut cursor = prepared.execute(params)?;
    let names = cursor.names().to_vec();
    let mut out = Vec::new();
    while let Some(row) = cursor.next_row()? {
        out.push(row);
    }
    Ok((names, out))
}

/// `conn.execute(sql, params).rowcount`.
fn exec(conn: &Connection, sql: &str, params: &[Value]) -> Result<usize, PyError> {
    conn.execute(sql, rusqlite::params_from_iter(params))
        .map_err(sqlite_error)
}

/// A dict built from a row: the cell of a column by name (`row[name]`).
struct Row<'a> {
    names: &'a [String],
    cells: &'a [Value],
}

impl Row<'_> {
    fn get(&self, name: &str) -> Result<&Value, PyError> {
        let at = self.names.iter().position(|n| n == name);
        at.and_then(|i| self.cells.get(i))
            .ok_or_else(|| PyError::new("KeyError", format!("'{name}'")))
    }
    fn text(&self, name: &str) -> Result<Option<String>, PyError> {
        Ok(match self.get(name)? {
            Value::Text(t) => Some(t.clone()),
            Value::Integer(i) => Some(i.to_string()),
            Value::Real(x) => Some(py_json::float_repr(*x)),
            Value::Null | Value::Blob(_) => None,
        })
    }
    fn int(&self, name: &str) -> Result<i64, PyError> {
        Ok(match self.get(name)? {
            Value::Integer(i) => *i,
            Value::Real(x) => *x as i64,
            Value::Text(t) => t.trim().parse().unwrap_or(0),
            _ => 0,
        })
    }
    fn opt_int(&self, name: &str) -> Result<Option<i64>, PyError> {
        Ok(match self.get(name)? {
            Value::Null => None,
            _ => Some(self.int(name)?),
        })
    }
    fn float(&self, name: &str) -> Result<Option<f64>, PyError> {
        Ok(match self.get(name)? {
            Value::Integer(i) => Some(*i as f64),
            Value::Real(x) => Some(*x),
            Value::Text(t) => t.trim().parse().ok(),
            _ => None,
        })
    }
    fn truthy(&self, name: &str) -> Result<bool, PyError> {
        Ok(match self.get(name)? {
            Value::Integer(i) => *i != 0,
            Value::Real(x) => *x != 0.0,
            Value::Text(t) => !t.is_empty(),
            Value::Blob(b) => !b.is_empty(),
            Value::Null => false,
        })
    }
}

/// `json.loads(text)`; a `ValueError` (the decode errors) gives `None`.
fn loads(text: &str) -> Result<Option<PyValue>, PyError> {
    match db_rs::port::api::loads(text) {
        Ok(value) => Ok(Some(value)),
        Err(e) if matches!(e.class, "JSONDecodeError" | "ValueError") => Ok(None),
        Err(e) => Err(e),
    }
}

/// `_json(value)`: canonical JSON text.
pub fn dumps(value: &PyValue) -> String {
    py_json::canonical(&value.to_py_json())
}

/// A Python value bound as an SQLite parameter, as `sqlite3` binds it.
fn bind(value: &PyValue, index: usize) -> Result<Value, PyError> {
    Ok(match value {
        PyValue::Null => Value::Null,
        PyValue::Bool(b) => Value::Integer(i64::from(*b)),
        PyValue::Int(PyInt::Small(i)) => Value::Integer(*i),
        PyValue::Int(PyInt::Big(_)) => {
            let message = "Python int too large to convert to SQLite INTEGER";
            return Err(PyError::new("OverflowError", message));
        }
        PyValue::Float(x) => Value::Real(*x),
        PyValue::Str(s) => Value::Text(s.clone()),
        other => {
            let name = other.type_name();
            let message =
                format!("Error binding parameter {index}: type '{name}' is not supported");
            return Err(PyError::new("ProgrammingError", message));
        }
    })
}

/// `_values(changes)`: the parameters of the `SET` clauses.
fn values(changes: &Changes) -> Result<Vec<Value>, PyError> {
    let mut out = Vec::new();
    for (name, value) in changes {
        let value = match *name {
            "use_proxy" => Value::Integer(i64::from(value.truthy())),
            "recent_errors_json" => Value::Text(dumps(value)),
            "last_pass_json" if *value != PyValue::Null => Value::Text(dumps(value)),
            _ => bind(value, out.len() + 1)?,
        };
        out.push(value);
    }
    Ok(out)
}

fn set_clause(changes: &Changes) -> String {
    let names: Vec<String> = changes.keys().map(|name| format!("{name}=?")).collect();
    names.join(", ")
}

/// A table of the store: name, key columns, columns, constraint.
type Table<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)], Option<&'a str>);

/// `StreetSweepStore(db)`.
pub struct StreetSweepStore {
    pub db: Arc<Database>,
    /// `utcnow` of the module: the time of `created_at`/`updated_at`.
    now: Clock,
}

impl StreetSweepStore {
    /// Creates the three tables and adds the columns of newer versions to older tables, in one
    /// transaction.
    pub fn new(db: Arc<Database>, now: Clock) -> Result<Self, PyError> {
        let tables: [Table<'_>; 3] = [
            (
                "address_sweep_jobs",
                "source_id TEXT NOT NULL, mode TEXT NOT NULL CHECK (mode IN ('all','missing'))",
                &JOB_COLUMNS,
                Some("PRIMARY KEY (source_id, mode)"),
            ),
            (
                "address_sweep_health",
                "source_id TEXT PRIMARY KEY",
                &HEALTH_COLUMNS,
                None,
            ),
            (
                "address_sweep_streets",
                "source_id TEXT NOT NULL, settlement TEXT NOT NULL, street TEXT NOT NULL",
                &STREET_COLUMNS,
                Some("PRIMARY KEY (source_id, settlement, street)"),
            ),
        ];
        db.transaction(|conn| {
            for (table, keys, columns, constraint) in tables {
                let mut definitions = vec![keys.to_string()];
                definitions.extend(columns.iter().map(|(n, d)| format!("{n} {d}")));
                definitions.extend(constraint.map(str::to_string));
                let create = format!(
                    "CREATE TABLE IF NOT EXISTS {table} ({})",
                    definitions.join(", ")
                );
                exec(conn, &create, &[])?;
                let info = format!("PRAGMA table_info({table})");
                let (_, present) = rows(conn, &info, &PyValue::List(Vec::new()))?;
                let present: Vec<&Value> = present.iter().filter_map(|row| row.get(1)).collect();
                for (name, definition) in columns {
                    if !present.contains(&&Value::Text((*name).to_string())) {
                        let alter = format!("ALTER TABLE {table} ADD COLUMN {name} {definition}");
                        exec(conn, &alter, &[])?;
                    }
                }
            }
            Ok(())
        })?;
        Ok(StreetSweepStore { db, now })
    }

    fn stamp(&self) -> String {
        iso((self.now)())
    }

    fn job(names: &[String], cells: &[Value]) -> Result<Job, PyError> {
        let row = Row { names, cells };
        let mut state = row.text("state")?.unwrap_or_default();
        if !STATES.contains(&state.as_str()) {
            state = "idle".into();
        }
        let mut paused_reason = row.text("paused_reason")?;
        if !paused_reason
            .as_deref()
            .is_some_and(|r| PAUSE_REASONS.contains(&r))
        {
            paused_reason = (state == "paused").then(|| "operator".to_string());
        }
        let errors = row.text("recent_errors_json")?.filter(|t| !t.is_empty());
        let errors = loads(errors.as_deref().unwrap_or("[]"))?;
        let recent_errors = errors.and_then(|e| e.into_list().ok()).unwrap_or_default();
        let last = row.text("last_pass_json")?.filter(|t| !t.is_empty());
        let last_pass = match last {
            Some(t) => loads(&t)?.filter(|v| matches!(v, PyValue::Dict(_))),
            None => None,
        };
        let mut pass = [0; 9];
        for (slot, name) in pass.iter_mut().zip(PASS_COUNTERS) {
            *slot = row.int(name)?;
        }
        let mut totals = [0; 5];
        let names = [
            "total_requests",
            "total_ok",
            "total_errors",
            "total_houses",
            "total_new_houses",
        ];
        for (slot, name) in totals.iter_mut().zip(names) {
            *slot = row.int(name)?;
        }
        Ok(Job {
            source_id: row.text("source_id")?.unwrap_or_default(),
            mode: row.text("mode")?.unwrap_or_default(),
            state,
            paused_reason,
            generation: row.int("generation")?,
            delay_seconds: row.float("delay_seconds")?.unwrap_or(0.0),
            period_seconds: row.int("period_seconds")?,
            use_proxy: row.truthy("use_proxy")?,
            catalog_revision: row.opt_int("catalog_revision")?,
            cursor_settlement: row.text("cursor_settlement")?,
            cursor_street: row.text("cursor_street")?,
            pass_started_at: row.text("pass_started_at")?,
            previous_pass_finished_at: row.text("previous_pass_finished_at")?,
            pass,
            last_pass,
            next_pass_at: row.text("next_pass_at")?,
            recent_errors,
            totals,
            created_at: row.text("created_at")?,
            updated_at: row.text("updated_at")?,
        })
    }

    /// `jobs(source_id)`: the saved jobs by mode.
    pub fn jobs(&self, source_id: &str) -> Result<IndexMap<String, Job>, PyError> {
        let sql = "SELECT * FROM address_sweep_jobs WHERE source_id=?";
        let (names, found) = self
            .db
            .read(|conn| rows(conn, sql, &PyValue::List(vec![text(source_id)])))?;
        let mut out = IndexMap::new();
        for cells in &found {
            let mode = Row {
                names: &names,
                cells,
            }
            .text("mode")?;
            if let Some(mode) = mode.filter(|m| MODES.contains(&m.as_str())) {
                out.insert(mode, Self::job(&names, cells)?);
            }
        }
        Ok(out)
    }

    fn sources(&self, sql: &str, params: Vec<PyValue>) -> Result<Vec<String>, PyError> {
        let (_, found) = self
            .db
            .read(|conn| rows(conn, sql, &PyValue::List(params)))?;
        Ok(found
            .into_iter()
            .map(|row| match row.into_iter().next() {
                Some(Value::Text(t)) => t,
                _ => String::new(),
            })
            .collect())
    }

    /// `active_sources()`.
    pub fn active_sources(&self) -> Result<Vec<String>, PyError> {
        self.sources(
            "SELECT DISTINCT source_id FROM address_sweep_jobs
                WHERE state IN ('running','waiting') ORDER BY source_id",
            Vec::new(),
        )
    }

    /// `paused_sources(reason)`.
    pub fn paused_sources(&self, reason: &str) -> Result<Vec<String>, PyError> {
        self.sources(
            "SELECT DISTINCT source_id FROM address_sweep_jobs
                WHERE state='paused' AND paused_reason=? ORDER BY source_id",
            vec![text(reason)],
        )
    }

    fn insert_job(
        &self,
        conn: &Connection,
        source_id: &str,
        mode: &str,
        d: Defaults,
        now: &str,
    ) -> Result<(), PyError> {
        let params = [
            Value::Text(source_id.into()),
            Value::Text(mode.into()),
            Value::Real(d.delay_seconds),
            Value::Integer(d.period_seconds),
            Value::Integer(i64::from(d.use_proxy)),
            Value::Text(now.into()),
            Value::Text(now.into()),
        ];
        exec(conn, sql::INSERT_JOB, &params).map(drop)
    }

    /// `update_job(...)`: creates the job row on first use; with `generation` the update applies
    /// only to that pass lineage.
    pub fn update_job(
        &self,
        source_id: &str,
        mode: &str,
        defaults: Defaults,
        changes: &Changes,
        generation: Option<i64>,
    ) -> Result<bool, PyError> {
        let now = self.stamp();
        self.db.transaction(|conn| {
            self.insert_job(conn, source_id, mode, defaults, &now)?;
            let sep = if changes.is_empty() { "" } else { ", " };
            let mut sql = format!(
                "UPDATE address_sweep_jobs SET {}{sep}updated_at=? WHERE source_id=? AND mode=?",
                set_clause(changes)
            );
            let mut params = values(changes)?;
            params.extend([now.as_str(), source_id, mode].map(|v| Value::Text(v.into())));
            if let Some(generation) = generation {
                sql.push_str(" AND generation=?");
                params.push(Value::Integer(generation));
            }
            Ok(exec(conn, &sql, &params)? > 0)
        })
    }

    /// `health(source_id)`.
    pub fn health(&self, source_id: &str) -> Result<Health, PyError> {
        let sql = "SELECT * FROM address_sweep_health WHERE source_id=?";
        let (names, found) = self
            .db
            .read(|conn| rows(conn, sql, &PyValue::List(vec![text(source_id)])))?;
        let Some(cells) = found.first() else {
            return Ok(Health {
                slowdown: 1.0,
                consecutive_failures: 0,
                success_streak: 0,
                backoff_until: None,
                avg_request_seconds: None,
                last_failure_kind: None,
            });
        };
        let row = Row {
            names: &names,
            cells,
        };
        let raw = row.float("slowdown")?.filter(|x| *x != 0.0).unwrap_or(1.0);
        let at_least = if raw > 1.0 { raw } else { 1.0 };
        Ok(Health {
            slowdown: if at_least < MAX_SLOWDOWN {
                at_least
            } else {
                MAX_SLOWDOWN
            },
            consecutive_failures: row.int("consecutive_failures")?,
            success_streak: row.int("success_streak")?,
            backoff_until: row.text("backoff_until")?,
            avg_request_seconds: row.float("avg_request_seconds")?,
            last_failure_kind: row.text("last_failure_kind")?,
        })
    }

    /// `street(source_id, settlement, street)`.
    pub fn street(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> Result<Option<StreetPrev>, PyError> {
        let sql =
            "SELECT * FROM address_sweep_streets WHERE source_id=? AND settlement=? AND street=?";
        let params = PyValue::List(vec![text(source_id), text(settlement), text(street)]);
        let (names, found) = self.db.read(|conn| rows(conn, sql, &params))?;
        let Some(cells) = found.first() else {
            return Ok(None);
        };
        let row = Row {
            names: &names,
            cells,
        };
        Ok(Some(StreetPrev {
            failures: row.int("failures")?,
            provider_failures: row.int("provider_failures")?,
            next_retry_at: row.text("next_retry_at")?,
        }))
    }

    fn put_health(
        &self,
        conn: &Connection,
        source_id: &str,
        health: &Health,
        now: &str,
    ) -> Result<(), PyError> {
        let names: Vec<&str> = HEALTH_COLUMNS[..6].iter().map(|(n, _)| *n).collect();
        let marks = vec!["?"; names.len() + 2].join(",");
        let updates: Vec<String> = names
            .iter()
            .chain(["updated_at"].iter())
            .map(|n| format!("{n}=excluded.{n}"))
            .collect();
        let sql = format!(
            "INSERT INTO address_sweep_health(source_id,{},updated_at) VALUES({marks}) ON CONFLICT(source_id) DO UPDATE SET {}",
            names.join(","),
            updates.join(",")
        );
        let opt = |v: &Option<String>| v.clone().map_or(Value::Null, Value::Text);
        let params = [
            Value::Text(source_id.into()),
            Value::Real(health.slowdown),
            Value::Integer(health.consecutive_failures),
            Value::Integer(health.success_streak),
            opt(&health.backoff_until),
            health.avg_request_seconds.map_or(Value::Null, Value::Real),
            opt(&health.last_failure_kind),
            Value::Text(now.into()),
        ];
        exec(conn, &sql, &params).map(drop)
    }

    /// `save_result(...)`: one street outcome, atomically; the job part applies only to its own
    /// generation. Whether the job part applied.
    #[expect(
        clippy::too_many_arguments,
        reason = "the original's keyword arguments"
    )]
    pub fn save_result(
        &self,
        source_id: &str,
        mode: &str,
        settlement: &str,
        street: &str,
        street_row: Option<&StreetRow>,
        health: Option<&Health>,
        job_changes: Option<&Changes>,
        generation: i64,
        defaults: Defaults,
    ) -> Result<bool, PyError> {
        let now = self.stamp();
        self.db.transaction(|conn| {
            if let Some(r) = street_row {
                let names: Vec<&str> = STREET_COLUMNS.iter().map(|(n, _)| *n).collect();
                let marks = vec!["?"; names.len() + 3].join(",");
                let updates: Vec<String> =
                    names.iter().map(|n| format!("{n}=excluded.{n}")).collect();
                let sql = format!(
                    "INSERT INTO address_sweep_streets(source_id,settlement,street,{}) VALUES({marks}) ON CONFLICT(source_id,settlement,street) DO UPDATE SET {}",
                    names.join(","),
                    updates.join(",")
                );
                let opt = |v: &Option<String>| v.clone().map_or(Value::Null, Value::Text);
                let params = [
                    Value::Text(source_id.into()),
                    Value::Text(settlement.into()),
                    Value::Text(street.into()),
                    Value::Text(r.mode.clone()),
                    Value::Text(r.outcome.clone()),
                    Value::Text(r.last_swept_at.clone()),
                    Value::Integer(r.houses),
                    Value::Integer(r.new_houses),
                    Value::Integer(r.grouped_houses),
                    Value::Integer(r.failures),
                    Value::Integer(r.provider_failures),
                    opt(&r.next_retry_at),
                    opt(&r.error),
                ];
                exec(conn, &sql, &params)?;
            }
            if let Some(health) = health {
                self.put_health(conn, source_id, health, &now)?;
            }
            let mut applied = false;
            if let Some(changes) = job_changes.filter(|c| !c.is_empty()) {
                self.insert_job(conn, source_id, mode, defaults, &now)?;
                let sql = format!(
                    "UPDATE address_sweep_jobs SET {}, updated_at=? WHERE source_id=? AND mode=? AND generation=?",
                    set_clause(changes)
                );
                let mut params = values(changes)?;
                params.extend([now.as_str(), source_id, mode].map(|v| Value::Text(v.into())));
                params.push(Value::Integer(generation));
                applied = exec(conn, &sql, &params)? > 0;
            }
            Ok(applied)
        })
    }

    /// `update_health(source_id, changes)`, with the changes applied by `change`.
    pub fn update_health(
        &self,
        source_id: &str,
        change: impl FnOnce(&mut Health),
    ) -> Result<(), PyError> {
        let mut health = self.health(source_id)?;
        change(&mut health);
        let now = self.stamp();
        self.db
            .transaction(|conn| self.put_health(conn, source_id, &health, &now))
    }
}
