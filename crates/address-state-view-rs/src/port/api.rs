//! The Rust API of `address_state_view.py`: the one cache-only view of an address state that
//! personal HTTP and MQTT consumers read. It never polls: it reads the canonical street
//! projection (`integration_addresses`) or the older personal snapshot (`address_snapshots`),
//! refreshes the derived schedule fields for the view date, says how fresh the facts are, and adds
//! a reference schedule when the house's group is only hinted.
//!
//! The clock is a parameter: `now` is what the original's `datetime.now(timezone.utc)` (and
//! `utcnow()`) would read.

use std::cmp::Ordering;

use address_model_rs::port::api::{At, current_schedule_state};
use address_schedule_fallback_rs::port::api::{Tz, When, confirmed_groups, reference_schedule};
use address_state_codec_rs::port::api::{Stored, state as decode_state};
use jiff::Timestamp;
use py_datetime::Naive;
use py_sqlite_rows::Cell;
use rusqlite::{Connection, params_from_iter, types::Value, types::ValueRef};

pub use address_schedule_fallback_rs::port::api::{ReferenceSettings, Row};
pub use py_value::{PyError, PyInt, PyValue};

/// `maximum_age` when the caller gives none (seconds).
pub const DEFAULT_MAX_AGE: i64 = 600;
pub const PENDING_MESSAGE: &str = "Постачальник ще не надав дані будинку. Очікуємо відповідь.";
pub const RETAINED_MESSAGE: &str =
    "Постачальник тимчасово не підтверджує дані. Показано останній успішно отриманий стан.";
/// The address key columns of a subscription row, in key order.
pub const KEY_COLUMNS: [&str; 4] = ["source_id", "settlement", "street", "building"];
pub const TABLE_SQL: &str =
    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='integration_addresses'";
pub const PROJECTION_SQL: &str = "SELECT * FROM integration_addresses WHERE
            source_id=? AND settlement=? AND street=? AND building=?";
pub const SNAPSHOT_SQL: &str =
    "SELECT state_json,observed_at,street_response_id FROM address_snapshots
        WHERE source_id=? AND subscription_id=? ORDER BY id DESC LIMIT 1";

/// `timedelta.total_seconds()`: microseconds over 10**6, correctly rounded.
fn total_seconds(us: i128) -> f64 {
    let (sign, a) = (if us < 0 { "-" } else { "" }, us.unsigned_abs());
    let text = format!("{sign}{}.{:06}", a / 1_000_000, a % 1_000_000);
    text.parse().unwrap_or(f64::NAN)
}

/// `expired_check(checked_at, maximum_age)`: true unless `checked_at` is ISO text (a `Z` means
/// UTC, a naive time is UTC) at most `maximum_age` seconds before `now`. `None` stands for a
/// value that is not a `str`; a `maximum_age` that is not a number is the original's caught
/// `TypeError`, so true as well.
pub fn expired_check(checked_at: Option<&str>, maximum_age: &PyValue, now: Timestamp) -> bool {
    let parsed = checked_at.and_then(|t| py_datetime::fromisoformat(&t.replace('Z', "+00:00")));
    let number = matches!(
        maximum_age,
        PyValue::Bool(_) | PyValue::Int(_) | PyValue::Float(_)
    );
    let (Some((local, offset)), true) = (parsed, number) else {
        return true;
    };
    let checked = i128::from(Naive(local.0 - offset.unwrap_or(0)).unix_us());
    let age = PyValue::Float(total_seconds(i128::from(now.as_microsecond()) - checked));
    py_ops::cmp_numbers(&age, maximum_age) == Some(Ordering::Greater)
}

/// `data_status["status"]` and its message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataStatus {
    /// No state yet.
    Pending,
    /// The last good state, shown while it is stale.
    Retained,
    Current,
}

impl DataStatus {
    pub fn as_str(self) -> &'static str {
        ["pending", "retained", "current"][self as usize]
    }

    pub fn message(self) -> &'static str {
        [PENDING_MESSAGE, RETAINED_MESSAGE, ""][self as usize]
    }
}

/// `freshness_metadata(...)` (`{"is_stale", "availability", "data_status"}`), with the caller's
/// `availability` value left to the caller: the original passes any value on unchanged unless
/// it replaces it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Freshness {
    pub is_stale: bool,
    /// The name that replaces the caller's availability (`"pending"`, `"stale"`); `None` keeps it.
    pub replaced: Option<&'static str>,
    pub data_status: DataStatus,
}

/// `freshness_metadata(state, last_checked_at, is_stale=..., availability=..., maximum_age=...)`
/// with `state is not None` as `has_state`, `bool(is_stale)` as `is_stale` and
/// `availability == "available"` as `available`.
pub fn freshness_metadata(
    has_state: bool,
    last_checked_at: Option<&str>,
    is_stale: bool,
    available: bool,
    maximum_age: &PyValue,
    now: Timestamp,
) -> Freshness {
    let stale = is_stale || !has_state || expired_check(last_checked_at, maximum_age, now);
    let (replaced, data_status) = match (has_state, stale) {
        (false, _) => (Some("pending"), DataStatus::Pending),
        (true, true) => (available.then_some("stale"), DataStatus::Retained),
        (true, false) => (None, DataStatus::Current),
    };
    Freshness {
        is_stale: stale,
        replaced,
        data_status,
    }
}

/// The subscription row `saved_address_state` reads by name: a `sqlite3.Row` ([`Row`]: any
/// ASCII case, `IndexError`) or a `dict` of one (exact names, `KeyError`; the harness's
/// `DictRow`).
pub trait Fields {
    fn field(&self, name: &str) -> Result<&Value, PyError>;
}

impl Fields for Row {
    fn field(&self, name: &str) -> Result<&Value, PyError> {
        self.get(name)
    }
}

/// `bool(value)` of a value `sqlite3` read.
pub fn truthy(value: &Value) -> bool {
    Cell::of(ValueRef::from(value)).is_some_and(|cell| cell.truthy())
}

fn text(value: &Value) -> Option<&str> {
    ValueRef::from(value).as_str().ok()
}

/// `conn.execute(sql, params).fetchone()` as a `sqlite3.Row`.
fn fetch_one(conn: &Connection, sql: &str, params: &[&Value]) -> Result<Option<Row>, PyError> {
    let error = |e| py_sqlite::error(&e);
    let mut statement = conn.prepare_cached(sql).map_err(error)?;
    let names: Vec<String> = statement
        .column_names()
        .iter()
        .map(|n| n.to_string())
        .collect();
    let mut rows = statement.query(params_from_iter(params)).map_err(error)?;
    let Some(row) = rows.next().map_err(error)? else {
        return Ok(None);
    };
    let cells = (0..names.len()).map(|i| row.get::<_, Value>(i).map_err(error));
    Ok(Some(Row(names
        .into_iter()
        .zip(cells.collect::<Result<Vec<_>, _>>()?)
        .collect())))
}

/// The view `saved_address_state` builds, in the original dict's key order.
#[derive(Clone, Debug, PartialEq)]
pub struct SavedState {
    /// The projection's `address_id`; NULL without a projection row.
    pub address_id: Value,
    /// The stored state with its schedule fields refreshed (`current_schedule_state`).
    pub state: Option<PyValue>,
    pub observed_at: Value,
    pub last_checked_at: Value,
    pub freshness: Freshness,
    /// The `availability` shown: the projection's or `"available"`/`"pending"`, unless
    /// [`Freshness::replaced`] names its replacement (already applied here).
    pub availability: Value,
    /// `schedule_fallback`: the reference schedule, present only when there is one.
    pub schedule_fallback: Option<PyValue>,
}

/// `saved_address_state(conn, row, maximum_age=..., settings=...)`: the saved facts of the
/// subscription `row` and their truthful freshness, with the projection and snapshot rows it
/// read. Reads only; no cursor changes.
pub fn saved_address_state(
    conn: &Connection,
    row: &dyn Fields,
    maximum_age: &PyValue,
    settings: &ReferenceSettings,
    now: Timestamp,
) -> Result<(SavedState, Option<Row>, Option<Row>), PyError> {
    let [a, b, c, d] = KEY_COLUMNS.map(|name| row.field(name));
    let key = [a?, b?, c?, d?];
    let mut projection = None;
    if fetch_one(conn, TABLE_SQL, &[])?.is_some() {
        projection = fetch_one(conn, PROJECTION_SQL, &key)?;
    }
    let params = [
        row.field("source_id")?,
        row.field("address_subscription_id")?,
    ];
    let snapshot = fetch_one(conn, SNAPSHOT_SQL, &params)?;
    let projected = match &projection {
        Some(p) if *p.get("state_json")? != Value::Null => Some(p),
        _ => None,
    };
    let raw = match (projected, &snapshot) {
        (Some(r), _) | (None, Some(r)) => r.get("state_json")?.clone(),
        (None, None) => Value::Null,
    };
    let state = decode_state(Stored::from(ValueRef::from(&raw)))?.unwrap_or(PyValue::Null);
    let state = current_schedule_state(&state, &At::Value(&PyValue::Null), now)?;
    let state = (state != PyValue::Null).then_some(state);
    let (fields, flag): (&dyn Fields, _) = match projected {
        Some(p) => (p, "is_stale"),
        None => (row, "last_error"),
    };
    let last_checked = fields.field("last_checked_at")?;
    let stale = truthy(fields.field(flag)?);
    let named = Value::Text(
        if state.is_some() {
            "available"
        } else {
            "pending"
        }
        .into(),
    );
    let availability = projected.map_or(Ok(&named), |p| p.get("availability"))?;
    let address_id = projection
        .as_ref()
        .map(|p| p.get("address_id").cloned())
        .transpose()?;
    let observed_at = match (projected, &snapshot) {
        (Some(p), _) => p.get("updated_at")?.clone(),
        (None, Some(s)) => s.get("observed_at")?.clone(),
        (None, None) => Value::Null,
    };
    let (has_state, available) = (state.is_some(), text(availability) == Some("available"));
    let checked = text(last_checked);
    let freshness = freshness_metadata(has_state, checked, stale, available, maximum_age, now);
    let availability = freshness
        .replaced
        .map_or(availability.clone(), |n| n.to_string().into());
    let schedule_fallback = match key.map(text) {
        [Some(a), Some(b), Some(c), Some(d)] => {
            let key = [a, b, c, d].map(str::to_string);
            // INFALLIBLE: `now` lies within years 1..=9999.
            let utc = Naive::from_unix_us(now.as_microsecond()).unwrap_or(Naive(0));
            let now = When::at(utc, 0, Tz::Utc);
            reference_schedule(conn, &key, state.as_ref(), settings, &now, None)?
        }
        // A key that is not all text has no cached hint (`_supported`).
        _ if settings.group_lookup_enabled => confirmed_groups(state.as_ref()).map(|_| None)?,
        _ => None,
    };
    let (last_checked_at, address_id) = (last_checked.clone(), address_id.unwrap_or(Value::Null));
    let view = SavedState {
        address_id,
        state,
        observed_at,
        last_checked_at,
        freshness,
        availability,
        schedule_fallback,
    };
    Ok((view, projection, snapshot))
}
