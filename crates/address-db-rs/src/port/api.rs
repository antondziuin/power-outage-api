//! The Rust API of `app/address_db.py`: address subscriptions, the raw responses of street
//! requests with their street and house heads, and the observation history of each address
//! (GLOSSARY: personal subscription, address state, address event).
//!
//! [`AddressStore`] is the original's class over db-rs's [`Database`]: it uses the database's
//! connection, lock and transactions, and the source scope of the database it was given.
//! Methods return the original's dicts: [`Record`] is `dict(row)` of a `SELECT *` (the
//! columns in the table's own order, which differs in a migrated table) with the original's
//! additions. Errors are the original's Python exceptions ([`PyError`]: class and message;
//! `sqlite3` errors with CPython's classes through py-sqlite).

use db_rs::port::api::{self as db, Clock, Database};
use indexmap::IndexMap;
use py_value::{PyError, PyInt, PyValue};
use rusqlite::Connection;
use rusqlite::types::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

pub mod sql;

pub use db_rs::port::api::ObservedAt;

/// A dict the original returns: `dict(row)` plus the keys it adds, in Python's key order.
pub type Record = IndexMap<String, PyValue>;

/// Raw fields that change every ~15 minutes without any house changing (`_VOLATILE_RAW_FIELDS`).
pub const VOLATILE_RAW_FIELDS: [&str; 1] = ["updateTimestamp"];
/// `_time`'s `TypeError` for a value that is neither a datetime nor a str.
pub const TIME_TYPE: &str = "Час має бути datetime або рядком ISO 8601";
const OBSERVED_FOREIGN: &str = "Observed building must belong to this provider response";
const CACHED_FOREIGN: &str = "Cached building must belong to this provider response";
const STATE_NOT_DICT: &str = "Нормалізований стан адреси має бути об'єктом";
const REPLACE_WITH_EVENTS: &str = "Знімок зі змістовними подіями не замінює попередній";
const SUBSCRIPTION_FIELDS: [&str; 3] = ["label", "enabled", "archived"];

fn error(class: &'static str, message: impl Into<String>) -> PyError {
    PyError::new(class, message)
}

fn key_error(key: &PyValue) -> PyError {
    error("KeyError", key.repr())
}

fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_string())
}

fn int(i: i64) -> PyValue {
    PyValue::Int(PyInt::Small(i))
}

/// `_json`: `json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))`.
pub fn json(value: &PyValue) -> String {
    db::dumps(value)
}

/// `_raw_digest`: the content hash of a raw response without its volatile fields.
pub fn raw_digest(raw: &PyValue) -> String {
    match raw {
        PyValue::Dict(map) => {
            let kept = map
                .iter()
                .filter(|(k, _)| !VOLATILE_RAW_FIELDS.contains(&k.as_str()));
            let kept = kept.map(|(k, v)| (k.clone(), v.clone())).collect();
            db::content_hash(&PyValue::Dict(kept))
        }
        other => db::content_hash(other),
    }
}

/// `_time(value)`: `iso` of the clock (`None`), of a datetime, or of an ISO 8601 text (a `Z`
/// read as `+00:00`, a naive time as UTC).
pub fn time(value: Option<ObservedAt<'_>>, clock: &Clock) -> Result<String, PyError> {
    match value {
        None => Ok(db::iso(clock())),
        Some(ObservedAt::Text(text)) => db::iso_text(text),
        Some(ObservedAt::Time(at)) => Ok(db::iso(at)),
    }
}

fn text_error(field: &str, empty: bool) -> PyError {
    let what = if empty {
        "рядком"
    } else {
        "непорожнім рядком"
    };
    error("ValueError", format!("{field} має бути {what}"))
}

/// `_text` on a str: blank is refused unless `empty`.
pub fn check_text(value: &str, field: &str, empty: bool) -> Result<(), PyError> {
    if !empty && py_text::strip(value).is_empty() {
        return Err(text_error(field, empty));
    }
    Ok(())
}

/// `_text(value, field, empty=...)`: the str, or the original's `ValueError`.
pub fn text<'v>(value: &'v PyValue, field: &str, empty: bool) -> Result<&'v str, PyError> {
    match value {
        PyValue::Str(text) => check_text(text, field, empty).map(|()| text.as_str()),
        _ => Err(text_error(field, empty)),
    }
}

/// `_boolean(value, field)`.
pub fn boolean(value: &PyValue, field: &str) -> Result<bool, PyError> {
    match value {
        PyValue::Bool(b) => Ok(*b),
        _ => Err(error(
            "ValueError",
            format!("{field} має бути true або false"),
        )),
    }
}

/// `_street(value, settlement)`: a street may be empty only in a named settlement (villages
/// whose catalogue has only `['']`).
pub fn check_street(street: &str, settlement: &str) -> Result<(), PyError> {
    check_text(street, "street", !py_text::strip(settlement).is_empty())
}

/// `_page(limit, offset)` on ints.
pub fn check_page(limit: i64, offset: i64) -> Result<(), PyError> {
    if limit < 1 {
        return Err(error("ValueError", "limit має бути додатним цілим числом"));
    }
    if offset < 0 {
        return Err(error(
            "ValueError",
            "offset має бути невід'ємним цілим числом",
        ));
    }
    Ok(())
}

/// A cell as the Python value `sqlite3` hands back (BLOBs are not carried: module README).
fn cell(value: Value) -> Result<PyValue, PyError> {
    Ok(match value {
        Value::Null => PyValue::Null,
        Value::Integer(i) => int(i),
        Value::Real(x) => PyValue::Float(x),
        Value::Text(t) => PyValue::Str(t),
        Value::Blob(_) => return Err(error("TypeError", "a BLOB cell is not carried")),
    })
}

/// `conn.execute(sql, params)`, each row handed to `f` as a dict until it returns `false`.
fn each(
    conn: &Connection,
    sql: &str,
    params: Vec<PyValue>,
    mut f: impl FnMut(Record) -> Result<bool, PyError>,
) -> Result<(), PyError> {
    let mut prepared = py_sqlite::prepare(conn, sql)?;
    let mut cursor = prepared.execute(&PyValue::List(params))?;
    let names = cursor.names().to_vec();
    while let Some(values) = cursor.next_row()? {
        let mut row = Record::new();
        for (name, value) in names.iter().zip(values) {
            let value = cell(value)?;
            row.entry(name.clone()).or_insert(value);
        }
        if !f(row)? {
            break;
        }
    }
    Ok(())
}

/// `.fetchall()`.
fn all(conn: &Connection, sql: &str, params: Vec<PyValue>) -> Result<Vec<Record>, PyError> {
    let mut rows = Vec::new();
    each(conn, sql, params, |row| {
        rows.push(row);
        Ok(true)
    })?;
    Ok(rows)
}

/// `.fetchone()`.
fn one(conn: &Connection, sql: &str, params: Vec<PyValue>) -> Result<Option<Record>, PyError> {
    let mut first = None;
    each(conn, sql, params, |row| {
        first = Some(row);
        Ok(false)
    })?;
    Ok(first)
}

/// `conn.execute(sql, params)` of a statement without rows.
fn run(conn: &Connection, sql: &str, params: Vec<PyValue>) -> Result<(), PyError> {
    each(conn, sql, params, |_| Ok(false))
}

/// `row[name]` of a dict.
fn at<'r>(row: &'r Record, name: &str) -> Result<&'r PyValue, PyError> {
    row.get(name)
        .ok_or_else(|| error("KeyError", py_text::repr(name)))
}

/// `row.pop(name)`.
fn pop(row: &mut Record, name: &str) -> Result<PyValue, PyError> {
    row.shift_remove(name)
        .ok_or_else(|| error("KeyError", py_text::repr(name)))
}

/// `json.loads(value)` of a stored column.
fn loads(value: &PyValue) -> Result<PyValue, PyError> {
    match value {
        PyValue::Str(text) => db::loads(text),
        other => Err(error(
            "TypeError",
            format!(
                "the JSON object must be str, bytes or bytearray, not {}",
                other.type_name()
            ),
        )),
    }
}

/// An id column (`INTEGER PRIMARY KEY`).
fn id_of(value: &PyValue) -> Result<i64, PyError> {
    match value {
        PyValue::Int(PyInt::Small(i)) => Ok(*i),
        other => Err(error("TypeError", format!("id is {}", other.type_name()))),
    }
}

/// A TEXT column (`NOT NULL`).
fn text_of(value: &PyValue) -> Result<String, PyError> {
    match value {
        PyValue::Str(text) => Ok(text.clone()),
        other => Err(error("TypeError", format!("text is {}", other.type_name()))),
    }
}

/// `value.get(key) if isinstance(value, dict) else None`.
fn dict_get(value: &PyValue, key: &str) -> PyValue {
    value.get(key).cloned().unwrap_or(PyValue::Null)
}

/// `isinstance(raw, dict) and isinstance(raw.get("data"), dict) and
/// isinstance(raw["data"].get(building), dict)`.
fn belongs(raw: &PyValue, building: &str) -> bool {
    let house = raw.get("data").and_then(|data| match data {
        PyValue::Dict(houses) => houses.get(building),
        _ => None,
    });
    matches!(house, Some(PyValue::Dict(_)))
}

/// `_subscription_dict`: the flags as bools.
fn subscription_dict(mut row: Record) -> Result<Record, PyError> {
    for name in ["enabled", "archived", "admin_managed"] {
        let flag = at(&row, name)?.truthy();
        row.insert(name.to_string(), PyValue::Bool(flag));
    }
    Ok(row)
}

/// `_street_response_dict`: the JSON columns decoded, under their API names.
fn street_response_dict(mut row: Record) -> Result<Record, PyError> {
    let raw = loads(&pop(&mut row, "raw_json")?)?;
    row.insert("raw".to_string(), raw);
    let first = loads(&pop(&mut row, "first_request_json")?)?;
    row.insert("first_request_data".to_string(), first);
    let latest = loads(&pop(&mut row, "latest_request_json")?)?;
    row.insert("request_data".to_string(), latest);
    if let Some(observed) = row.shift_remove("observed_buildings_json")
        && !matches!(observed, PyValue::Null)
    {
        row.insert("observed_buildings".to_string(), loads(&observed)?);
    }
    Ok(row)
}

/// The result of [`AddressStore::save_address_snapshot`] (the original's dict, `to_py`).
#[derive(Clone, Debug, PartialEq)]
pub struct SavedSnapshot {
    pub source_id: String,
    pub subscription_id: i64,
    pub snapshot_id: i64,
    pub content_hash: String,
    pub changed: bool,
    pub replaced: bool,
    pub events_count: i64,
    pub previous_snapshot_id: Option<i64>,
}

impl SavedSnapshot {
    pub fn to_py(&self) -> PyValue {
        let previous = self.previous_snapshot_id.map_or(PyValue::Null, int);
        let items = [
            ("source_id", s(&self.source_id)),
            ("subscription_id", int(self.subscription_id)),
            ("snapshot_id", int(self.snapshot_id)),
            ("content_hash", s(&self.content_hash)),
            ("changed", PyValue::Bool(self.changed)),
            ("replaced", PyValue::Bool(self.replaced)),
            ("events_count", int(self.events_count)),
            ("previous_snapshot_id", previous),
        ];
        PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }
}

/// The keyword arguments of [`AddressStore::save_address_snapshot`] after `state`.
#[derive(Clone, Copy, Debug)]
pub struct NewSnapshot<'a> {
    /// `fetched_at` (`None`: the clock).
    pub fetched_at: Option<ObservedAt<'a>>,
    pub regional_snapshot_id: Option<i64>,
    /// The normalizer's events (`events or []`): dicts with kind, message, line_id,
    /// old_value, new_value.
    pub events: &'a [PyValue],
    /// The normalizer found nothing meaningful: update the latest snapshot in place.
    pub replace_latest: bool,
    /// `False`: recomputed without asking the provider; the check time and error stay.
    pub checked: bool,
}

impl<'a> NewSnapshot<'a> {
    /// The original's defaults: no regional snapshot, no events, a new checked observation.
    pub fn at(fetched_at: Option<ObservedAt<'a>>) -> Self {
        NewSnapshot {
            fetched_at,
            regional_snapshot_id: None,
            events: &[],
            replace_latest: false,
            checked: true,
        }
    }
}

/// One house of the stored address inventory.
#[derive(Clone, Debug)]
pub struct InventoryBuilding {
    pub building: String,
    pub response_id: i64,
    pub last_checked_at: String,
    /// The house's entry of the provider response (always a dict).
    pub raw: PyValue,
}

/// One street of the stored address inventory: its houses sorted by key.
#[derive(Clone, Debug)]
pub struct InventoryStreet {
    pub settlement: String,
    pub street: String,
    pub buildings: Vec<InventoryBuilding>,
}

/// `stored_address_inventory`: the subscription counts and every stored house.
#[derive(Clone, Debug)]
pub struct Inventory {
    pub addresses_count: i64,
    pub active_addresses_count: i64,
    pub archived_addresses_count: i64,
    /// Sorted by (settlement, street).
    pub streets: Vec<InventoryStreet>,
}

impl Inventory {
    pub fn to_py(&self) -> PyValue {
        let dict = |items: Vec<(&str, PyValue)>| {
            PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
        };
        let house = |b: &InventoryBuilding| {
            dict(vec![
                ("building", s(&b.building)),
                ("response_id", int(b.response_id)),
                ("last_checked_at", s(&b.last_checked_at)),
                ("raw", b.raw.clone()),
            ])
        };
        let street = |st: &InventoryStreet| {
            dict(vec![
                ("settlement", s(&st.settlement)),
                ("street", s(&st.street)),
                (
                    "buildings",
                    PyValue::List(st.buildings.iter().map(house).collect()),
                ),
            ])
        };
        dict(vec![
            ("addresses_count", int(self.addresses_count)),
            ("active_addresses_count", int(self.active_addresses_count)),
            (
                "archived_addresses_count",
                int(self.archived_addresses_count),
            ),
            (
                "streets",
                PyValue::List(self.streets.iter().map(street).collect()),
            ),
        ])
    }
}

/// `json.loads(raw_json)` of the inventory: a dict, or `{}` for anything unreadable or not a
/// dict (`parsed`).
fn parsed(raw_json: &PyValue) -> Result<PyValue, PyError> {
    const CAUGHT: [&str; 4] = [
        "TypeError",
        "ValueError",
        "JSONDecodeError",
        "UnicodeDecodeError",
    ];
    match loads(raw_json) {
        Ok(value @ PyValue::Dict(_)) => Ok(value),
        Ok(_) => Ok(PyValue::Dict(IndexMap::new())),
        Err(e) if CAUGHT.contains(&e.class) => Ok(PyValue::Dict(IndexMap::new())),
        Err(e) => Err(e),
    }
}

/// `AddressStore` (`address_db.py:144`): the address storage of one source, over the
/// connection, lock and transactions of a [`Database`]. Methods that take a subscription or
/// response id refuse foreign and missing rows with `KeyError`. The events of an observation
/// come from the normalizer; the store never derives them from raw data.
pub struct AddressStore {
    pub db: Arc<Database>,
    pub source_id: String,
    clock: Clock,
}

impl AddressStore {
    /// `AddressStore(db)`: the schema and its two column migrations, each statement on its own
    /// inside one database transaction. The time is read from the wall clock.
    pub fn new(db: Arc<Database>) -> Result<Self, PyError> {
        Self::with_clock(db, db::system_clock())
    }

    /// [`AddressStore::new`] with `utcnow()` read from `clock`.
    pub fn with_clock(db: Arc<Database>, clock: Clock) -> Result<Self, PyError> {
        db.transaction(|conn| {
            for statement in sql::SCHEMA {
                run(conn, statement, Vec::new())?;
            }
            let columns = |table: &str| -> Result<Vec<PyValue>, PyError> {
                let pragma = format!("PRAGMA table_info({table})");
                let rows = all(conn, &pragma, Vec::new())?;
                Ok(rows
                    .into_iter()
                    .filter_map(|r| r.get("name").cloned())
                    .collect())
            };
            let has = |names: &[PyValue], name: &str| {
                names
                    .iter()
                    .any(|n| matches!(n, PyValue::Str(t) if t == name))
            };
            if !has(&columns("address_subscriptions")?, "admin_managed") {
                run(conn, sql::ADD_ADMIN_MANAGED, Vec::new())?;
            }
            if !has(&columns("address_street_heads")?, "observed_buildings_json") {
                run(conn, sql::ADD_OBSERVED_BUILDINGS, Vec::new())?;
            }
            Ok(())
        })?;
        let source_id = db.source_id.clone();
        Ok(AddressStore {
            db,
            source_id,
            clock,
        })
    }

    /// A reader's store over `db` (a [`Database::open_read_only`] database): no schema and no
    /// migrations, which the writer ran when it built its own store. Reads such as
    /// [`AddressStore::stored_address_inventory`] work as on [`AddressStore::new`].
    pub fn open_read_only(db: Arc<Database>) -> Self {
        let source_id = db.source_id.clone();
        AddressStore {
            db,
            source_id,
            clock: db::system_clock(),
        }
    }

    fn src(&self) -> PyValue {
        s(&self.source_id)
    }

    fn time(&self, value: Option<ObservedAt<'_>>) -> Result<String, PyError> {
        time(value, &self.clock)
    }

    /// `_subscription`: the row of this source, or `KeyError(subscription_id)`.
    fn subscription_row(&self, conn: &Connection, id: &PyValue) -> Result<Record, PyError> {
        let sql = "SELECT * FROM address_subscriptions WHERE source_id = ? AND id = ?";
        one(conn, sql, vec![self.src(), id.clone()])?.ok_or_else(|| key_error(id))
    }

    /// `_street_response`: the row of this source, or `KeyError(response_id)`.
    fn street_response_row(&self, conn: &Connection, id: &PyValue) -> Result<Record, PyError> {
        let sql = "SELECT * FROM address_street_responses WHERE source_id = ? AND id = ?";
        one(conn, sql, vec![self.src(), id.clone()])?.ok_or_else(|| key_error(id))
    }

    fn subscription_now(&self, conn: &Connection, id: &PyValue) -> Result<Record, PyError> {
        subscription_dict(self.subscription_row(conn, id)?)
    }

    /// `upsert_subscription`: creates the exact address, or restores it with its id and
    /// history. An empty label keeps the stored one.
    pub fn upsert_subscription(
        &self,
        settlement: &str,
        street: &str,
        building: &str,
        label: &str,
        enabled: bool,
    ) -> Result<Record, PyError> {
        check_street(street, settlement)?;
        check_text(building, "building", false)?;
        let now = self.time(None)?;
        self.db.transaction(|conn| {
            let sql = "SELECT * FROM address_subscriptions
                    WHERE source_id = ? AND settlement = ? AND street = ? AND building = ?";
            let key = vec![self.src(), s(settlement), s(street), s(building)];
            let id = match one(conn, sql, key)? {
                None => {
                    let sql = "INSERT INTO address_subscriptions
                        (source_id, settlement, street, building, label, enabled, created_at, updated_at)
                        VALUES (?,?,?,?,?,?,?,?)";
                    let values = vec![
                        self.src(),
                        s(settlement),
                        s(street),
                        s(building),
                        s(label),
                        int(i64::from(enabled)),
                        s(&now),
                        s(&now),
                    ];
                    run(conn, sql, values)?;
                    int(conn.last_insert_rowid())
                }
                Some(row) => {
                    let id = at(&row, "id")?.clone();
                    let stored = at(&row, "label")?;
                    let label = if label.is_empty() { stored.clone() } else { s(label) };
                    let changed = !py_ops::py_eq(stored, &label)
                        || at(&row, "enabled")?.truthy() != enabled
                        || at(&row, "archived")?.truthy()
                        || !at(&row, "admin_managed")?.truthy();
                    if changed {
                        let sql = "UPDATE address_subscriptions SET label = ?, enabled = ?,
                            archived = 0, admin_managed = 1, updated_at = ? WHERE source_id = ? AND id = ?";
                        let values = vec![label, int(i64::from(enabled)), s(&now), self.src(), id.clone()];
                        run(conn, sql, values)?;
                    }
                    id
                }
            };
            self.subscription_now(conn, &id)
        })
    }

    /// `subscription(subscription_id)`.
    pub fn subscription(&self, subscription_id: i64) -> Result<Record, PyError> {
        self.db
            .read(|conn| self.subscription_now(conn, &int(subscription_id)))
    }

    /// `subscriptions(include_archived)`, by id.
    pub fn subscriptions(&self, include_archived: bool) -> Result<Vec<Record>, PyError> {
        let mut sql = "SELECT * FROM address_subscriptions WHERE source_id = ?".to_string();
        if !include_archived {
            sql.push_str(" AND archived = 0");
        }
        sql.push_str(" ORDER BY id");
        let rows = self.db.read(|conn| all(conn, &sql, vec![self.src()]))?;
        rows.into_iter().map(subscription_dict).collect()
    }

    /// `update_subscription(subscription_id, **changes)`: label, enabled and archived; the
    /// history always stays.
    pub fn update_subscription(
        &self,
        subscription_id: i64,
        changes: &IndexMap<String, PyValue>,
    ) -> Result<Record, PyError> {
        let mut unknown: Vec<&str> = changes
            .keys()
            .map(String::as_str)
            .filter(|k| !SUBSCRIPTION_FIELDS.contains(k))
            .collect();
        if !unknown.is_empty() {
            unknown.sort_unstable();
            let message = format!("Невідомі поля підписки: {}", unknown.join(", "));
            return Err(error("ValueError", message));
        }
        let mut values = changes.clone();
        if let Some(label) = values.get("label") {
            text(label, "label", true)?;
        }
        for field in ["enabled", "archived"] {
            if let Some(value) = values.get_mut(field) {
                *value = int(i64::from(boolean(value, field)?));
            }
        }
        let id = int(subscription_id);
        self.db.transaction(|conn| {
            self.subscription_row(conn, &id)?;
            if !values.is_empty() {
                values.insert("admin_managed".to_string(), int(1));
                values.insert("updated_at".to_string(), s(&self.time(None)?));
                let assignments: Vec<String> = values.keys().map(|f| format!("{f} = ?")).collect();
                let sql = format!(
                    "UPDATE address_subscriptions SET {} WHERE source_id = ? AND id = ?",
                    assignments.join(", ")
                );
                let mut params: Vec<PyValue> = values.values().cloned().collect();
                params.extend([self.src(), id.clone()]);
                run(conn, &sql, params)?;
            }
            self.subscription_now(conn, &id)
        })
    }

    /// `save_street_response`: stores the whole JSON; the same content (apart from the page's
    /// update time) reuses its row, which keeps the latest raw response. With
    /// `observed_buildings`, the houses validated in this response get heads; a response whose
    /// raw JSON is unchanged but whose page context changed while other houses still point at
    /// it is stored apart.
    pub fn save_street_response(
        &self,
        settlement: &str,
        street: &str,
        raw: &PyValue,
        fetched_at: Option<ObservedAt<'_>>,
        request_data: &PyValue,
        observed_buildings: Option<&[String]>,
    ) -> Result<Record, PyError> {
        check_street(street, settlement)?;
        let now = self.time(fetched_at)?;
        let (raw_json, request_json) = (json(raw), json(request_data));
        let mut digest = raw_digest(raw);
        let place = || vec![self.src(), s(settlement), s(street)];
        self.db.transaction(|conn| {
            let sql = "SELECT id,latest_request_json FROM address_street_responses WHERE source_id = ?
                    AND settlement = ? AND street = ? AND content_hash = ?";
            let mut key = place();
            key.push(s(&digest));
            let mut row = one(conn, sql, key)?;
            if let (Some(found), Some(observed)) = (&row, observed_buildings) {
                let previous = loads(at(found, "latest_request_json")?)?;
                let old_context = dict_get(&previous, "context");
                let new_context = dict_get(request_data, "context");
                let sql = "SELECT building FROM address_building_heads WHERE source_id=?
                       AND settlement=? AND street=? AND response_id=?";
                let mut key = place();
                key.push(at(found, "id")?.clone());
                let mut retained = false;
                each(conn, sql, key, |head| {
                    let seen = matches!(head.get("building"), Some(PyValue::Str(b)) if observed.contains(b));
                    retained = !seen;
                    Ok(seen)
                })?;
                if retained && json(&old_context) != json(&new_context) {
                    let pair = [("raw_hash", s(&digest)), ("context", new_context)];
                    let pair = pair.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
                    digest = db::content_hash(&PyValue::Dict(pair));
                    let sql = "SELECT id FROM address_street_responses WHERE source_id=?
                        AND settlement=? AND street=? AND content_hash=?";
                    let mut key = place();
                    key.push(s(&digest));
                    row = one(conn, sql, key)?;
                }
            }
            let response_id = match row {
                None => {
                    let sql = "INSERT INTO address_street_responses
                        (source_id, settlement, street, content_hash, raw_json, fetched_at,
                         last_checked_at, first_request_json, latest_request_json)
                        VALUES (?,?,?,?,?,?,?,?,?)";
                    let mut values = place();
                    values.extend([s(&digest), s(&raw_json), s(&now), s(&now)]);
                    values.extend([s(&request_json), s(&request_json)]);
                    run(conn, sql, values)?;
                    int(conn.last_insert_rowid())
                }
                Some(found) => {
                    let id = at(&found, "id")?.clone();
                    let sql = "UPDATE address_street_responses SET raw_json = ?, last_checked_at = ?,
                        latest_request_json = ?, checks_count = checks_count + 1
                        WHERE source_id = ? AND id = ?";
                    let values = vec![s(&raw_json), s(&now), s(&request_json), self.src(), id.clone()];
                    run(conn, sql, values)?;
                    id
                }
            };
            let observed_json = match observed_buildings {
                Some(list) => s(&json(&PyValue::List(list.iter().map(|b| s(b)).collect()))),
                None => PyValue::Null,
            };
            let sql = "INSERT INTO address_street_heads (source_id, settlement, street, response_id,observed_buildings_json)
                    VALUES (?,?,?,?,?) ON CONFLICT (source_id, settlement, street)
                    DO UPDATE SET response_id = excluded.response_id,observed_buildings_json=excluded.observed_buildings_json";
            let mut values = place();
            values.extend([response_id.clone(), observed_json]);
            run(conn, sql, values)?;
            for building in observed_buildings.unwrap_or_default() {
                check_text(building, "building", false)?;
                if !belongs(raw, building) {
                    return Err(error("ValueError", OBSERVED_FOREIGN));
                }
                let sql = "INSERT INTO address_building_heads
                    (source_id,settlement,street,building,response_id,last_checked_at) VALUES(?,?,?,?,?,?)
                    ON CONFLICT(source_id,settlement,street,building) DO UPDATE SET
                    response_id=excluded.response_id,last_checked_at=excluded.last_checked_at";
                let mut values = place();
                values.extend([s(building), response_id.clone(), s(&now)]);
                run(conn, sql, values)?;
            }
            let mut result = street_response_dict(self.street_response_row(conn, &response_id)?)?;
            if let Some(list) = observed_buildings {
                let list = PyValue::List(list.iter().map(|b| s(b)).collect());
                result.insert("observed_buildings".to_string(), list);
            }
            Ok(result)
        })
    }

    /// `seed_building_heads`: lazily adopts validated old cached houses without replacing
    /// newer provenance (`INSERT OR IGNORE`). `checked_at` empty or `None`: the response's.
    pub fn seed_building_heads(
        &self,
        response_id: i64,
        buildings: &[String],
        checked_at: Option<&str>,
    ) -> Result<(), PyError> {
        let id = int(response_id);
        self.db.transaction(|conn| {
            let response = self.street_response_row(conn, &id)?;
            let raw = loads(at(&response, "raw_json")?)?;
            for building in buildings {
                check_text(building, "building", false)?;
                if !belongs(&raw, building) {
                    return Err(error("ValueError", CACHED_FOREIGN));
                }
                let checked = match checked_at {
                    Some(t) if !t.is_empty() => s(t),
                    _ => at(&response, "last_checked_at")?.clone(),
                };
                let sql = "INSERT OR IGNORE INTO address_building_heads
                    (source_id,settlement,street,building,response_id,last_checked_at) VALUES(?,?,?,?,?,?)";
                let settlement = at(&response, "settlement")?.clone();
                let street = at(&response, "street")?.clone();
                let values = vec![self.src(), settlement, street, s(building), id.clone(), checked];
                run(conn, sql, values)?;
            }
            Ok(())
        })
    }

    /// `street_response(response_id)`.
    pub fn street_response(&self, response_id: i64) -> Result<Record, PyError> {
        let row = self
            .db
            .read(|conn| self.street_response_row(conn, &int(response_id)))?;
        street_response_dict(row)
    }

    /// `building_responses`: each house with a head, by key, with its own last good response
    /// and `building_checked_at`, all from one snapshot. Responses are decoded after the read.
    pub fn building_responses(
        &self,
        settlement: &str,
        street: &str,
    ) -> Result<IndexMap<String, Record>, PyError> {
        let (heads, originals) = self.db.snapshot_read(|conn| {
            let sql = "SELECT building,response_id,last_checked_at FROM address_building_heads
                WHERE source_id=? AND settlement=? AND street=? ORDER BY building";
            let heads = all(conn, sql, vec![self.src(), s(settlement), s(street)])?;
            let mut ids: Vec<i64> = Vec::new();
            for head in &heads {
                let id = id_of(at(head, "response_id")?)?;
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            // The original iterates a set of ids: only which error comes first can differ.
            ids.sort_unstable();
            let mut originals = HashMap::new();
            for id in ids {
                originals.insert(id, self.street_response_row(conn, &int(id))?);
            }
            Ok((heads, originals))
        })?;
        let mut ids: Vec<i64> = originals.keys().copied().collect();
        ids.sort_unstable();
        let mut responses = HashMap::new();
        for id in ids {
            let row = originals.get(&id).cloned().unwrap_or_default();
            responses.insert(id, street_response_dict(row)?);
        }
        let mut out = IndexMap::new();
        for head in heads {
            let id = id_of(at(&head, "response_id")?)?;
            let mut house = responses.get(&id).cloned().unwrap_or_default();
            house.insert(
                "building_checked_at".to_string(),
                at(&head, "last_checked_at")?.clone(),
            );
            out.insert(at(&head, "building")?.py_str(), house);
        }
        Ok(out)
    }

    /// `cached_building_keys`: the houses with heads, else the house keys of the street's
    /// latest successful response.
    pub fn cached_building_keys(
        &self,
        settlement: &str,
        street: &str,
    ) -> Result<Vec<String>, PyError> {
        let houses = self.db.read(|conn| {
            let sql = "SELECT building FROM address_building_heads
                WHERE source_id=? AND settlement=? AND street=? ORDER BY building";
            let rows = all(conn, sql, vec![self.src(), s(settlement), s(street)])?;
            rows.iter()
                .map(|r| text_of(at(r, "building")?))
                .collect::<Result<Vec<_>, _>>()
        })?;
        if !houses.is_empty() {
            return Ok(houses);
        }
        let raw = self
            .latest_street_response(settlement, street)?
            .and_then(|mut old| old.shift_remove("raw"));
        Ok(match &raw {
            Some(PyValue::Dict(raw)) if matches!(raw.get("result"), Some(PyValue::Bool(true))) => {
                match raw.get("data") {
                    Some(PyValue::Dict(data)) => data.keys().cloned().collect(),
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        })
    }

    /// `stored_address_inventory`: the full stored list without asking the provider or
    /// writing. Each house with a head uses its own last good response, even when a later
    /// street response left it out; houses without a head come from the street's successful
    /// responses (the explicit street head first, then the newest), unknown groups included.
    pub fn stored_address_inventory(&self) -> Result<Inventory, PyError> {
        type Houses = BTreeMap<String, InventoryBuilding>;
        let mut streets: BTreeMap<(String, String), Houses> = BTreeMap::new();
        let mut add = |settlement: &PyValue,
                       street: &PyValue,
                       building: &str,
                       response_id: i64,
                       checked_at: &PyValue,
                       raw: Option<&PyValue>|
         -> Result<(), PyError> {
            if let Some(raw @ PyValue::Dict(_)) = raw {
                let key = (text_of(settlement)?, text_of(street)?);
                let houses = streets.entry(key).or_default();
                if !houses.contains_key(building) {
                    let house = InventoryBuilding {
                        building: building.to_string(),
                        response_id,
                        last_checked_at: text_of(checked_at)?,
                        raw: raw.clone(),
                    };
                    houses.insert(building.to_string(), house);
                }
            }
            Ok(())
        };
        let src = || vec![self.src()];
        let counts = self.db.snapshot_read(|conn| {
            let sql = "SELECT COUNT(*) AS addresses_count,
                COALESCE(SUM(enabled=1 AND archived=0),0) AS active_addresses_count,
                COALESCE(SUM(archived=1),0) AS archived_addresses_count
                FROM address_subscriptions WHERE source_id=?";
            let counts = one(conn, sql, src())?.unwrap_or_default();
            let sql = "SELECT id,raw_json FROM address_street_responses WHERE source_id=?
                    AND id IN (SELECT response_id FROM address_building_heads WHERE source_id=?)";
            let mut responses: HashMap<i64, PyValue> = HashMap::new();
            each(conn, sql, vec![self.src(), self.src()], |row| {
                responses.insert(id_of(at(&row, "id")?)?, parsed(at(&row, "raw_json")?)?);
                Ok(true)
            })?;
            let sql = "SELECT h.settlement,h.street,h.building,h.response_id,h.last_checked_at
                FROM address_building_heads AS h JOIN address_street_responses AS r
                    ON r.id=h.response_id AND r.source_id=h.source_id
                    AND r.settlement=h.settlement AND r.street=h.street
                WHERE h.source_id=?";
            for head in all(conn, sql, src())? {
                let id = id_of(at(&head, "response_id")?)?;
                let raw = responses.get(&id).ok_or_else(|| key_error(&int(id)))?;
                if let Some(data @ PyValue::Dict(_)) = raw.get("data") {
                    let building = text_of(at(&head, "building")?)?;
                    let (place, street) = (at(&head, "settlement")?, at(&head, "street")?);
                    let checked = at(&head, "last_checked_at")?;
                    add(place, street, &building, id, checked, data.get(&building))?;
                }
            }
            let sql = "SELECT r.id,r.settlement,r.street,r.raw_json,r.last_checked_at
                FROM address_street_heads AS h JOIN address_street_responses AS r
                    ON r.source_id=h.source_id AND r.settlement=h.settlement AND r.street=h.street
                WHERE h.source_id=?
                ORDER BY r.settlement,r.street,(r.id=h.response_id) DESC,r.last_checked_at DESC,r.id DESC";
            for row in all(conn, sql, src())? {
                let id = id_of(at(&row, "id")?)?;
                let raw = match responses.get(&id) {
                    Some(raw) => raw.clone(),
                    None => parsed(at(&row, "raw_json")?)?,
                };
                let ok = matches!(raw.get("result"), Some(PyValue::Bool(true)));
                let Some(PyValue::Dict(data)) = raw.get("data").filter(|_| ok) else {
                    continue;
                };
                let (place, street) = (at(&row, "settlement")?, at(&row, "street")?);
                let checked = at(&row, "last_checked_at")?;
                for (building, entry) in data {
                    add(place, street, building, id, checked, Some(entry))?;
                }
            }
            Ok(counts)
        })?;
        let count = |name: &str| -> Result<i64, PyError> { id_of(at(&counts, name)?) };
        Ok(Inventory {
            addresses_count: count("addresses_count")?,
            active_addresses_count: count("active_addresses_count")?,
            archived_addresses_count: count("archived_addresses_count")?,
            streets: streets
                .into_iter()
                .map(|((settlement, street), houses)| InventoryStreet {
                    settlement,
                    street,
                    buildings: houses.into_values().collect(),
                })
                .collect(),
        })
    }

    /// `record_street_attempt`: the time and error of the last request of a street.
    pub fn record_street_attempt(
        &self,
        settlement: &str,
        street: &str,
        error: Option<&str>,
        attempted_at: Option<ObservedAt<'_>>,
    ) -> Result<(), PyError> {
        self.db.transaction(|conn| {
            let sql = "INSERT INTO address_street_checks(source_id,settlement,street,last_attempted_at,last_error)
                VALUES(?,?,?,?,?) ON CONFLICT(source_id,settlement,street) DO UPDATE SET
                last_attempted_at=excluded.last_attempted_at,last_error=excluded.last_error";
            let attempted = s(&self.time(attempted_at)?);
            let error = error.map_or(PyValue::Null, s);
            run(conn, sql, vec![self.src(), s(settlement), s(street), attempted, error])
        })
    }

    /// `street_attempted_at`.
    pub fn street_attempted_at(
        &self,
        settlement: &str,
        street: &str,
    ) -> Result<Option<PyValue>, PyError> {
        self.db.read(|conn| {
            let sql = "SELECT last_attempted_at FROM address_street_checks
                WHERE source_id=? AND settlement=? AND street=?";
            let row = one(conn, sql, vec![self.src(), s(settlement), s(street)])?;
            row.map(|r| at(&r, "last_attempted_at").cloned())
                .transpose()
        })
    }

    /// `street_checked_at`: the time of the street's latest received response.
    pub fn street_checked_at(
        &self,
        settlement: &str,
        street: &str,
    ) -> Result<Option<PyValue>, PyError> {
        self.db.read(|conn| {
            let sql = "SELECT r.last_checked_at FROM address_street_heads AS h
                    JOIN address_street_responses AS r ON r.id = h.response_id
                    WHERE h.source_id = ? AND r.source_id = ?
                        AND h.settlement = ? AND h.street = ?";
            let values = vec![self.src(), self.src(), s(settlement), s(street)];
            let row = one(conn, sql, values)?;
            row.map(|r| at(&r, "last_checked_at").cloned()).transpose()
        })
    }

    /// `latest_street_response`: the street head's response with its observed houses.
    pub fn latest_street_response(
        &self,
        settlement: &str,
        street: &str,
    ) -> Result<Option<Record>, PyError> {
        let row = self.db.read(|conn| {
            let sql = "SELECT r.*,h.observed_buildings_json FROM address_street_heads AS h
                    JOIN address_street_responses AS r ON r.id = h.response_id
                    WHERE h.source_id = ? AND r.source_id = ?
                        AND h.settlement = ? AND h.street = ?";
            one(
                conn,
                sql,
                vec![self.src(), self.src(), s(settlement), s(street)],
            )
        })?;
        row.map(street_response_dict).transpose()
    }

    /// `save_address_snapshot`: stores the state and the normalizer's events atomically. An
    /// identical observation stores nothing new; a new raw response or regional snapshot is a
    /// new link even with the same state; `replace_latest` updates the latest snapshot in place.
    pub fn save_address_snapshot(
        &self,
        subscription_id: i64,
        street_response_id: i64,
        state: &PyValue,
        new: &NewSnapshot<'_>,
    ) -> Result<SavedSnapshot, PyError> {
        if !matches!(state, PyValue::Dict(_)) {
            return Err(error("ValueError", STATE_NOT_DICT));
        }
        if new.replace_latest && !new.events.is_empty() {
            return Err(error("ValueError", REPLACE_WITH_EVENTS));
        }
        let now = self.time(new.fetched_at)?;
        let (state_json, digest) = (json(state), db::content_hash(state));
        let mut prepared = Vec::new();
        for event in new.events {
            let kind = text(py_ops::item(event, "kind")?, "kind", false)?;
            let message = text(py_ops::item(event, "message")?, "message", false)?;
            let line_id = match py_ops::get(event, "line_id")? {
                None | Some(PyValue::Null) => PyValue::Null,
                Some(line) => s(text(line, "line_id", false)?),
            };
            let value =
                |name| Ok::<_, PyError>(json(py_ops::get(event, name)?.unwrap_or(&PyValue::Null)));
            let (old, new_value) = (value("old_value")?, value("new_value")?);
            prepared.push([s(kind), line_id, s(message), s(&old), s(&new_value)]);
        }
        let (sid, rid) = (int(subscription_id), int(street_response_id));
        let regional = new.regional_snapshot_id.map_or(PyValue::Null, int);
        self.db.transaction(|conn| {
            let subscription = self.subscription_row(conn, &sid)?;
            let response = self.street_response_row(conn, &rid)?;
            for name in ["settlement", "street"] {
                if !py_ops::py_eq(at(&response, name)?, at(&subscription, name)?) {
                    return Err(key_error(&rid));
                }
            }
            if let Some(regional_id) = new.regional_snapshot_id {
                let sql = "SELECT id FROM snapshots WHERE source_id = ? AND id = ?";
                if one(conn, sql, vec![self.src(), int(regional_id)])?.is_none() {
                    return Err(key_error(&int(regional_id)));
                }
            }
            let sql = "SELECT * FROM address_snapshots WHERE source_id = ?
                    AND subscription_id = ? ORDER BY id DESC LIMIT 1";
            let previous = one(conn, sql, vec![self.src(), sid.clone()])?;
            let previous_id = match &previous {
                Some(row) => Some(at(row, "id")?.clone()),
                None => None,
            };
            let changed = match &previous {
                None => true,
                Some(row) => !py_ops::py_eq(at(row, "content_hash")?, &s(&digest)),
            };
            let identical = match &previous {
                Some(row) if !changed => {
                    py_ops::py_eq(at(row, "street_response_id")?, &rid)
                        && py_ops::py_eq(at(row, "regional_snapshot_id")?, &regional)
                }
                _ => false,
            };
            let (mut replaced, mut event_count) = (false, 0);
            let snapshot_id = match previous_id.clone() {
                Some(id) if identical => id,
                Some(id) if new.replace_latest => {
                    replaced = true;
                    let sql = "UPDATE address_snapshots SET street_response_id = ?, regional_snapshot_id = ?,
                        content_hash = ?, state_json = ? WHERE source_id = ? AND id = ?";
                    let values = vec![rid.clone(), regional.clone(), s(&digest), s(&state_json), self.src(), id.clone()];
                    run(conn, sql, values)?;
                    id
                }
                _ => {
                    let sql = "INSERT INTO address_snapshots
                        (source_id, subscription_id, street_response_id, regional_snapshot_id,
                         observed_at, content_hash, state_json) VALUES (?,?,?,?,?,?,?)";
                    let values = vec![self.src(), sid.clone(), rid.clone(), regional.clone()];
                    let values = [values, vec![s(&now), s(&digest), s(&state_json)]].concat();
                    run(conn, sql, values)?;
                    let snapshot_id = int(conn.last_insert_rowid());
                    for event in &prepared {
                        let sql = "INSERT INTO address_events
                            (source_id, subscription_id, snapshot_id, previous_snapshot_id,
                             observed_at, kind, line_id, message, old_value_json, new_value_json)
                            VALUES (?,?,?,?,?,?,?,?,?,?)";
                        let head = [self.src(), sid.clone(), snapshot_id.clone()];
                        let mut values = head.to_vec();
                        values.extend([previous_id.clone().unwrap_or(PyValue::Null), s(&now)]);
                        values.extend(event.iter().cloned());
                        run(conn, sql, values)?;
                    }
                    event_count = prepared.len() as i64;
                    snapshot_id
                }
            };
            if new.checked {
                let sql = "UPDATE address_subscriptions SET last_checked_at = ?, last_error = NULL
                        WHERE source_id = ? AND id = ?";
                run(conn, sql, vec![s(&now), self.src(), sid.clone()])?;
            }
            Ok(SavedSnapshot {
                source_id: self.source_id.clone(),
                subscription_id,
                snapshot_id: id_of(&snapshot_id)?,
                content_hash: digest.clone(),
                changed,
                replaced,
                events_count: event_count,
                previous_snapshot_id: previous_id.as_ref().map(id_of).transpose()?,
            })
        })
    }

    /// `_snapshot_dict`: the stored state, the raw response and the response's metadata
    /// without the page context.
    fn snapshot_dict(&self, conn: &Connection, mut row: Record) -> Result<Record, PyError> {
        let id = at(&row, "id")?.clone();
        row.insert("snapshot_id".to_string(), id);
        let state = loads(&pop(&mut row, "state_json")?)?;
        row.insert("state".to_string(), state);
        let response_id = at(&row, "street_response_id")?.clone();
        let mut response = street_response_dict(self.street_response_row(conn, &response_id)?)?;
        row.insert("raw".to_string(), pop(&mut response, "raw")?);
        let request = pop(&mut response, "request_data")?;
        pop(&mut response, "first_request_data")?;
        let fields = match &request {
            PyValue::Dict(map) => map.get("fields").cloned().unwrap_or(PyValue::Null),
            other => other.clone(),
        };
        response.insert("request_fields".to_string(), fields);
        row.insert("street_response".to_string(), PyValue::Dict(response));
        Ok(row)
    }

    /// `latest_address_snapshot(subscription_id)`.
    pub fn latest_address_snapshot(&self, subscription_id: i64) -> Result<Option<Record>, PyError> {
        let sid = int(subscription_id);
        self.db.read(|conn| {
            self.subscription_row(conn, &sid)?;
            let sql = "SELECT * FROM address_snapshots WHERE source_id = ?
                    AND subscription_id = ? ORDER BY id DESC LIMIT 1";
            match one(conn, sql, vec![self.src(), sid.clone()])? {
                Some(row) => self.snapshot_dict(conn, row).map(Some),
                None => Ok(None),
            }
        })
    }

    fn page_rows(
        &self,
        table: &str,
        subscription_id: i64,
        limit: i64,
        offset: i64,
    ) -> impl FnOnce(&Connection) -> Result<Vec<Record>, PyError> {
        let (sid, src) = (int(subscription_id), self.src());
        let sql = format!(
            "SELECT * FROM {table} WHERE source_id = ?
                    AND subscription_id = ? ORDER BY id DESC LIMIT ? OFFSET ?"
        );
        move |conn| {
            self.subscription_row(conn, &sid)?;
            all(conn, &sql, vec![src, sid.clone(), int(limit), int(offset)])
        }
    }

    /// `address_snapshots(subscription_id, limit, offset)`, newest first.
    pub fn address_snapshots(
        &self,
        subscription_id: i64,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Record>, PyError> {
        check_page(limit, offset)?;
        let rows = self.page_rows("address_snapshots", subscription_id, limit, offset);
        self.db.read(|conn| {
            let rows = rows(conn)?;
            rows.into_iter()
                .map(|row| self.snapshot_dict(conn, row))
                .collect()
        })
    }

    /// `events(subscription_id, limit, offset)`, newest first, with `detected_at` and the
    /// decoded old and new values.
    pub fn events(
        &self,
        subscription_id: i64,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Record>, PyError> {
        check_page(limit, offset)?;
        let rows = self.page_rows("address_events", subscription_id, limit, offset);
        let rows = self.db.read(rows)?;
        let mut result = Vec::new();
        for mut item in rows {
            let observed = at(&item, "observed_at")?.clone();
            item.insert("detected_at".to_string(), observed);
            for name in ["old_value", "new_value"] {
                let value = pop(&mut item, &format!("{name}_json"))?;
                let value = match value {
                    PyValue::Null => PyValue::Null,
                    text => loads(&text)?,
                };
                item.insert(name.to_string(), value);
            }
            result.push(item);
        }
        Ok(result)
    }

    /// `record_check`: the result of a check, without touching the last good state.
    /// `checked=False`: the check did not run (deferred); only the error changes.
    pub fn record_check(
        &self,
        subscription_id: i64,
        error: Option<&str>,
        checked_at: Option<ObservedAt<'_>>,
        checked: bool,
    ) -> Result<Record, PyError> {
        let (sid, error) = (int(subscription_id), error.map_or(PyValue::Null, s));
        self.db.transaction(|conn| {
            self.subscription_row(conn, &sid)?;
            if checked {
                let sql = "UPDATE address_subscriptions SET last_checked_at = ?, last_error = ?
                        WHERE source_id = ? AND id = ?";
                let checked_at = s(&self.time(checked_at)?);
                run(conn, sql, vec![checked_at, error.clone(), self.src(), sid.clone()])?;
            } else {
                let sql = "UPDATE address_subscriptions SET last_error = ? WHERE source_id = ? AND id = ?";
                run(conn, sql, vec![error.clone(), self.src(), sid.clone()])?;
            }
            self.subscription_now(conn, &sid)
        })
    }
}
