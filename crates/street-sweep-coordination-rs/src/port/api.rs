//! The Rust API of `street_sweep_coordination.py`: durable per-street claims shared by the DTEK
//! and Kyiv proxy sweep workers (GLOSSARY: street claim, sweep receipt). Failed proxy attempts
//! prevent repeated assignments in the same pass; only successful receipts remove a street from
//! the primary worker's eligibility.
//!
//! The coordination runs over a db-rs [`Database`] (its `transaction`), reads the time from a
//! [`Clock`] and draws claim tokens from a [`TokenSource`] (`uuid4().hex`). Errors are
//! `py_value::PyError` with the original's classes and texts.

use std::sync::Arc;

use db_rs::port::api::{Clock, Database, iso, sqlite_error, system_clock};
use py_datetime::{DAY_US, Naive, OUT_OF_RANGE};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::types::Value;
use rusqlite::{Connection, params};

use super::sql;

/// The default `lease_seconds` of `claim` and `renew`.
pub const LEASE_SECONDS: f64 = 120.0;
const NO_PASS: &str = "a street assignment requires a concrete sweep pass";
/// `timedelta`'s bound on `days`.
const MAX_DAYS: i64 = 999_999_999;

/// Where claim tokens come from: `uuid4().hex` in the original.
pub type TokenSource = Arc<dyn Fn() -> String + Send + Sync>;

/// `uuid4().hex`: 32 lowercase hex digits of a random version-4 UUID.
pub fn uuid4_hex() -> String {
    let mut bytes = [0u8; 16];
    // The OS generator does not fail on supported platforms; zeros would still be a valid shape.
    let _ = getrandom::fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What `claim` decided: `{"status": "done" | "busy" | "claimed", "token": None | str}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Claim {
    /// A receipt already covers the street in this pass (or a newer proxy success does).
    Done,
    /// Another worker holds an unexpired lease.
    Busy,
    /// The street is assigned to the caller under this token.
    Claimed(String),
}

impl Claim {
    /// The original's dict.
    pub fn to_py(&self) -> PyValue {
        let (status, token) = match self {
            Claim::Done => ("done", PyValue::Null),
            Claim::Busy => ("busy", PyValue::Null),
            Claim::Claimed(token) => ("claimed", PyValue::Str(token.clone())),
        };
        let status = PyValue::Str(status.to_string());
        PyValue::Dict([("status".to_string(), status), ("token".to_string(), token)].into())
    }
}

/// The keyword arguments of `claim`: the worker and the sweep pass the street belongs to.
#[derive(Clone, Copy, Debug)]
pub struct Assignment<'a> {
    pub provider: &'a str,
    pub mode: &'a str,
    pub generation: i64,
    pub pass_started_at: &'a str,
    /// `lease_seconds` (default [`LEASE_SECONDS`]); an `int` converts exactly.
    pub lease_seconds: f64,
    /// Proxy receipts finished at or after this time cover the street (`pass_started_at` when
    /// `None` or empty).
    pub valid_after: Option<&'a str>,
}

/// `timedelta(seconds=x)` in microseconds, with CPython's errors (`Modules/_datetimemodule.c`
/// `delta_new`: the fraction is rounded half to even onto the whole microseconds).
pub fn timedelta_us(seconds: f64) -> Result<i128, PyError> {
    if seconds.is_nan() {
        return Err(PyError::new(
            "ValueError",
            "cannot convert float NaN to integer",
        ));
    }
    if seconds.is_infinite() {
        let message = "cannot convert float infinity to integer";
        return Err(PyError::new("OverflowError", message));
    }
    let c_int = || PyError::new("OverflowError", "Python int too large to convert to C int");
    if seconds.abs() >= 1e18 {
        return Err(c_int());
    }
    let whole = seconds.trunc();
    let micros = (seconds - whole) * 1e6;
    let mut us = whole as i128 * 1_000_000 + micros.trunc() as i128;
    let left = micros - micros.trunc();
    if left != 0.0 {
        let odd = (us & 1) as f64;
        let mut round = left.round();
        if (round - left).abs() == 0.5 {
            round = 2.0 * ((left + odd) * 0.5).round() - odd;
        }
        us += round as i128;
    }
    let days = us.div_euclid(i128::from(DAY_US));
    match i32::try_from(days) {
        Err(_) => Err(c_int()),
        Ok(days) if i64::from(days).abs() > MAX_DAYS => Err(PyError::new(
            "OverflowError",
            format!("days={days}; must have magnitude <= {MAX_DAYS}"),
        )),
        Ok(_) => Ok(us),
    }
}

/// `iso(now + timedelta(seconds=seconds))`.
pub fn lease_until(now: jiff::Timestamp, seconds: f64) -> Result<String, PyError> {
    // A timedelta beyond an i64 of microseconds (about 292000 years) leaves every date.
    let delta = i64::try_from(timedelta_us(seconds)?).ok();
    let now = Naive::from_unix_us(now.as_microsecond()).zip(delta);
    let until = now.and_then(|(now, delta)| now.checked_add(delta));
    let until = until.ok_or_else(|| PyError::new("OverflowError", OUT_OF_RANGE))?;
    let ((y, mo, d), (h, mi, s, _)) = (until.ymd(), until.time());
    Ok(format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}+00:00"))
}

/// The rows of `conn.execute(sql, params)` up to `limit`, with the column names.
fn fetch(
    conn: &Connection,
    sql: &str,
    params: Vec<PyValue>,
    limit: usize,
) -> Result<(Vec<String>, Vec<Vec<Value>>), PyError> {
    let mut prepared = py_sqlite::prepare(conn, sql)?;
    let mut cursor = prepared.execute(&PyValue::List(params))?;
    let names = cursor.names().to_vec();
    let mut rows = Vec::new();
    while rows.len() < limit
        && let Some(row) = cursor.next_row()?
    {
        rows.push(row);
    }
    Ok((names, rows))
}

fn text(value: &str) -> PyValue {
    PyValue::Str(value.to_string())
}

/// `conn.execute(sql, params).rowcount` of a statement that returns no rows.
fn exec(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<usize, PyError> {
    conn.execute(sql, params).map_err(sqlite_error)
}

/// `str` is the type name of a TEXT value; the others as `type(x).__name__`.
fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Integer(_) => "int",
        Value::Real(_) => "float",
        Value::Text(_) => "str",
        Value::Blob(_) => "bytes",
    }
}

/// `row[name]` of a `sqlite3.Row` (column names compare without ASCII case).
fn column<'r>(names: &[String], row: &'r [Value], name: &str) -> Result<&'r Value, PyError> {
    let found = names.iter().position(|n| n.eq_ignore_ascii_case(name));
    let found = found.and_then(|i| row.get(i));
    found.ok_or_else(|| PyError::new("IndexError", "No item with that key"))
}

/// `StreetSweepCoordination`: street claims and receipts in the database `db`.
pub struct StreetSweepCoordination {
    pub db: Arc<Database>,
    now: Clock,
    token: TokenSource,
}

impl StreetSweepCoordination {
    /// `StreetSweepCoordination(db, now=now)`: creates the claim and receipt tables (and the
    /// `succeeded` column of an older receipt table) in one transaction. `None` reads the wall
    /// clock (`utcnow`).
    pub fn new(db: Arc<Database>, now: Option<Clock>) -> Result<Self, PyError> {
        Self::with_tokens(db, now, Arc::new(uuid4_hex))
    }

    /// [`StreetSweepCoordination::new`] with the tokens drawn from `token`.
    pub fn with_tokens(
        db: Arc<Database>,
        now: Option<Clock>,
        token: TokenSource,
    ) -> Result<Self, PyError> {
        let now = now.unwrap_or_else(system_clock);
        db.transaction(|conn| {
            exec(conn, sql::CREATE_CLAIMS, [])?;
            exec(conn, sql::CREATE_RECEIPTS, [])?;
            let (names, rows) = fetch(conn, sql::TABLE_INFO, Vec::new(), usize::MAX)?;
            let mut columns = Vec::new();
            for row in &rows {
                columns.push(column(&names, row, "name")?.clone());
            }
            if !columns.contains(&Value::Text("succeeded".into())) {
                exec(conn, sql::ADD_SUCCEEDED, [])?;
            }
            exec(conn, sql::CREATE_INDEX, []).map(drop)
        })?;
        Ok(StreetSweepCoordination { db, now, token })
    }

    /// `claim(source_id, settlement, street, provider=..., mode=..., generation=...,
    /// pass_started_at=..., lease_seconds=..., valid_after=...)`.
    pub fn claim(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        a: &Assignment<'_>,
    ) -> Result<Claim, PyError> {
        if a.pass_started_at.is_empty() {
            return Err(PyError::new("ValueError", NO_PASS));
        }
        let now = (self.now)();
        let key = [text(source_id), text(settlement), text(street)];
        let pass = [text(a.mode), PyValue::Int(PyInt::Small(a.generation))];
        let after = a
            .valid_after
            .filter(|v| !v.is_empty())
            .unwrap_or(a.pass_started_at);
        let mut done = key.to_vec();
        done.extend(pass.iter().cloned());
        done.extend([a.pass_started_at, a.provider, a.mode, after].map(text));
        self.db.transaction(|conn| {
            if !fetch(conn, sql::DONE, done, 1)?.1.is_empty() {
                return Ok(Claim::Done);
            }
            let (_, existing) = fetch(conn, sql::EXISTING, key.to_vec(), 1)?;
            if let Some(lease) = existing.first().map(|row| &row[1]) {
                let busy = match lease {
                    Value::Text(lease) => lease.as_str() > iso(now).as_str(),
                    other => {
                        let message = format!(
                            "'>' not supported between instances of '{}' and 'str'",
                            type_name(other)
                        );
                        return Err(PyError::new("TypeError", message));
                    }
                };
                if busy {
                    return Ok(Claim::Busy);
                }
            }
            let token = (self.token)();
            let until = lease_until(now, a.lease_seconds)?;
            let (generation, started) = (a.generation, a.pass_started_at);
            let (provider, mode) = (a.provider, a.mode);
            let claim = params![
                source_id, settlement, street, token, provider, mode, generation, started, until
            ];
            exec(conn, sql::UPSERT_CLAIM, claim)?;
            // Receipts are needed only for the current pass of each mode. Old primary cursors
            // and house observations remain entirely untouched.
            exec(
                conn,
                sql::PRUNE_RECEIPTS,
                params![source_id, a.mode, generation, started],
            )?;
            Ok(Claim::Claimed(token))
        })
    }

    /// `renew(token, lease_seconds=...)`: whether the claim still existed.
    pub fn renew(&self, token: &str, lease_seconds: f64) -> Result<bool, PyError> {
        self.db.transaction(|conn| {
            let until = lease_until((self.now)(), lease_seconds)?;
            Ok(exec(conn, sql::RENEW, params![until, token])? > 0)
        })
    }

    /// `abandon(token)`: drops interrupted work without recording a failed provider attempt.
    pub fn abandon(&self, token: &str) -> Result<bool, PyError> {
        self.db
            .transaction(|conn| Ok(exec(conn, sql::DELETE_CLAIM, [token])? > 0))
    }

    /// `release`, the original's alias of `abandon`.
    pub fn release(&self, token: &str) -> Result<bool, PyError> {
        self.abandon(token)
    }

    /// `finish(token, success=...)`: records the receipt (a success, or a failed proxy
    /// attempt) and drops the claim; `false` when the claim no longer exists.
    pub fn finish(&self, token: &str, success: bool) -> Result<bool, PyError> {
        self.db.transaction(|conn| {
            let (names, rows) = fetch(conn, sql::CLAIM_ROW, vec![text(token)], 1)?;
            let Some(row) = rows.first() else {
                return Ok(false);
            };
            let get = |name: &str| column(&names, row, name);
            let proxy = matches!(get("provider")?, Value::Text(p) if p == "proxy");
            if success || proxy {
                let key = [get("source_id")?, get("settlement")?, get("street")?];
                if success && proxy {
                    // The latest proxy success covers every pass that began before it, so older
                    // proxy successes for this street add no coverage.
                    exec(conn, sql::DROP_PROXY_RECEIPTS, key)?;
                }
                let pass = [get("mode")?, get("generation")?, get("pass_started_at")?];
                let provider = get("provider")?;
                let end = [
                    Value::Text(iso((self.now)())),
                    Value::Integer(i64::from(success)),
                ];
                let receipt: Vec<&Value> = key
                    .into_iter()
                    .chain(pass)
                    .chain([provider])
                    .chain(&end)
                    .collect();
                exec(
                    conn,
                    sql::UPSERT_RECEIPT,
                    rusqlite::params_from_iter(receipt),
                )?;
            }
            exec(conn, sql::DELETE_CLAIM, [token])?;
            Ok(true)
        })
    }
}
