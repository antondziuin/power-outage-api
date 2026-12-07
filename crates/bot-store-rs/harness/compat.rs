//! `compat_case(case)`: `telegram_compat` on the rows one call of the original saw.
//!
//! `case` is `{"building_heads": bool, "rows": {table: [row, ...]}, "key": [4 values],
//! "projection": dict | null, "snapshot": dict | null}`, as original/bot_store_seam.py builds it:
//! a fresh in-memory database gets address_db's `address_street_responses` and
//! `address_street_heads` tables (and `address_building_heads` when `building_heads`), the rows
//! in the given order, and `telegram_compat` runs with the key and the projection and snapshot
//! rows. The result is the original's dict, or `Class: message`.

use super::{Malformed, error_text, sql_value};
use crate::port::api::{self, Row};
use rusqlite::Connection;
use rusqlite::types::Value as Cell;
use serde_json::{Map, Value};

const TABLES: [&str; 3] = [
    "address_street_responses",
    "address_street_heads",
    "address_building_heads",
];

/// address_db's `CREATE TABLE` statement of `table`.
pub fn schema(table: &str) -> Result<&'static str, Malformed> {
    let head = format!("CREATE TABLE IF NOT EXISTS {table} (");
    address_db_rs::port::api::sql::SCHEMA
        .iter()
        .find(|s| s.starts_with(&head))
        .copied()
        .ok_or(Malformed)
}

/// A row given as a dict, in its key order.
pub fn row(value: &Value) -> Result<Option<Row>, Malformed> {
    match value {
        Value::Null => Ok(None),
        Value::Object(map) => Ok(Some(Row(map
            .iter()
            .map(|(k, v)| Ok((k.clone(), sql_value(v)?)))
            .collect::<Result<_, Malformed>>()?))),
        _ => Err(Malformed),
    }
}

/// Inserts `rows` (dicts of one table) in their order.
pub fn insert(conn: &Connection, table: &str, rows: &[Value]) -> Result<(), Malformed> {
    for item in rows {
        let map: &Map<String, Value> = item
            .as_object()
            .filter(|m| !m.is_empty())
            .ok_or(Malformed)?;
        if !map
            .keys()
            .all(|k| k.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
        {
            return Err(Malformed);
        }
        let names: Vec<&str> = map.keys().map(String::as_str).collect();
        let marks = vec!["?"; names.len()].join(",");
        let sql = format!("INSERT INTO {table} ({}) VALUES ({marks})", names.join(","));
        let values = map.values().map(sql_value).collect::<Result<Vec<_>, _>>()?;
        conn.execute(&sql, rusqlite::params_from_iter(values))
            .map_err(|_| Malformed)?;
    }
    Ok(())
}

/// The database, the key and the projection and snapshot rows of a case.
type Built = (Connection, [Cell; 4], Option<Row>, Option<Row>);

fn build(case: &Value) -> Result<Built, Malformed> {
    let map = case.as_object().ok_or(Malformed)?;
    let expected = ["building_heads", "key", "projection", "rows", "snapshot"];
    if map.len() != expected.len() || !expected.iter().all(|k| map.contains_key(*k)) {
        return Err(Malformed);
    }
    let building_heads = map["building_heads"].as_bool().ok_or(Malformed)?;
    let rows = map["rows"].as_object().ok_or(Malformed)?;
    let conn = Connection::open_in_memory().map_err(|_| Malformed)?;
    // CPython's sqlite3 leaves foreign keys off; the rows are inserted in the given order.
    conn.execute_batch("PRAGMA foreign_keys=OFF")
        .map_err(|_| Malformed)?;
    for table in TABLES {
        if table == TABLES[2] && !building_heads {
            if rows.contains_key(table) {
                return Err(Malformed);
            }
            continue;
        }
        conn.execute(schema(table)?, []).map_err(|_| Malformed)?;
        if let Some(items) = rows.get(table) {
            insert(&conn, table, items.as_array().ok_or(Malformed)?)?;
        }
    }
    if rows.keys().any(|k| !TABLES.contains(&k.as_str())) {
        return Err(Malformed);
    }
    let key = map["key"]
        .as_array()
        .filter(|k| k.len() == 4)
        .ok_or(Malformed)?;
    let key = [
        sql_value(&key[0])?,
        sql_value(&key[1])?,
        sql_value(&key[2])?,
        sql_value(&key[3])?,
    ];
    Ok((conn, key, row(&map["projection"])?, row(&map["snapshot"])?))
}

/// The harness export `compat_case(case)`.
pub fn run(case: &Value) -> Result<Value, String> {
    let (conn, key, projection, snapshot) =
        build(case).map_err(|_| "TypeError: malformed case".to_string())?;
    let compat = api::telegram_compat(&conn, &key, projection.as_ref(), snapshot.as_ref());
    let compat = compat.map_err(|e| error_text(&e))?;
    Ok(py_value::bridge::to_bridge(&compat.to_py()))
}
