//! Rust twin of record-env/grouped_schedules_twin.py: the harness exports `current_groups_in`
//! and `group_changes_in`. Not a function of the original, so it lives outside src/ (gate's size
//! check counts only the port). Each case builds an in-memory database from SQL statements, runs
//! the port and describes the result the same way: `{"result": value}` or `{"error": [class,
//! text]}`.

use super::api;
use py_value::bridge::{deeper_than, from_bridge, to_bridge};
use py_value::{PyError, PyValue};
use rusqlite::Connection;
use rusqlite::types::Value as Sql;
use serde_json::{Map, Value, json};

const CURRENT: [&str; 2] = ["setup", "source_id"];
const CHANGES: [&str; 4] = ["setup", "source_id", "after", "limit"];

fn fail(class: &str, text: &str) -> String {
    format!("{class}: harness: {text}")
}

/// The case dict (a one-key `$` object other than `$dict` is a marker of another type).
fn case<'a>(value: &'a Value, allowed: &[&str]) -> Result<&'a Map<String, Value>, String> {
    let marker = |map: &Map<String, Value>| {
        map.len() == 1 && map.keys().all(|k| k.starts_with('$') && k != "$dict")
    };
    let map = match value {
        Value::Object(map) if !marker(map) => map,
        _ => return Err(fail("TypeError", "case must be a dict")),
    };
    if map.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(fail("ValueError", "unknown key"));
    }
    Ok(map)
}

fn connect(map: &Map<String, Value>) -> Result<Connection, String> {
    let setup = match map.get("setup") {
        None => Vec::new(),
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => {
            items.iter().filter_map(Value::as_str).collect()
        }
        Some(_) => return Err(fail("TypeError", "setup must be a list of str")),
    };
    let conn = Connection::open_in_memory().map_err(|_| fail("ValueError", "setup failed"))?;
    let run = |sql: &str| -> rusqlite::Result<()> {
        let mut stmt = conn.prepare(sql)?;
        let mut rows = stmt.query([])?;
        while rows.next()?.is_some() {}
        Ok(())
    };
    // rusqlite's bundled SQLite turns foreign keys on; CPython's sqlite3 leaves them off.
    run("PRAGMA foreign_keys=OFF").map_err(|_| fail("ValueError", "setup failed"))?;
    for sql in setup {
        run(sql).map_err(|_| fail("ValueError", "setup failed"))?;
    }
    Ok(conn)
}

fn source_id(map: &Map<String, Value>) -> Result<&str, String> {
    map.get("source_id")
        .and_then(Value::as_str)
        .ok_or_else(|| fail("TypeError", "source_id must be a str"))
}

fn cell(value: &Sql) -> Value {
    match value {
        Sql::Null => Value::Null,
        Sql::Integer(i) => json!(i),
        Sql::Real(x) => to_bridge(&PyValue::Float(*x)),
        Sql::Text(text) => json!(text),
        Sql::Blob(bytes) => json!({ "$bytes": bytes }),
    }
}

fn reply(result: Result<Vec<Value>, PyError>) -> Value {
    match result {
        Err(e) => json!({ "error": [e.class, e.message] }),
        Ok(parts) => json!({ "result": { "$tuple": parts } }),
    }
}

/// The items' dicts; `None` when one is nested deeper than the bindings carry.
fn items(items: &[api::GroupVersion]) -> Option<Value> {
    let mut out = Vec::new();
    for item in items {
        let value = item.to_py();
        if deeper_than(&value, 1000) {
            return None;
        }
        let mut value = to_bridge(&value);
        if let (Some(at), Value::Object(map)) = (&item.occurred_at, &mut value) {
            map.insert("occurred_at".into(), cell(at));
        }
        out.push(value);
    }
    Some(Value::Array(out))
}

fn too_deep() -> Value {
    json!({ "error": ["RecursionError", "maximum recursion depth exceeded"] })
}

pub fn current_groups_in(value: &Value) -> Result<Value, String> {
    let map = case(value, &CURRENT)?;
    let conn = connect(map)?;
    let source_id = source_id(map)?;
    Ok(
        match api::current_groups(&conn, source_id, jiff::Timestamp::now()) {
            Err(e) => reply(Err(e)),
            Ok((cursor, groups)) => match items(&groups) {
                Some(groups) => reply(Ok(vec![json!(cursor), groups])),
                None => too_deep(),
            },
        },
    )
}

pub fn group_changes_in(value: &Value) -> Result<Value, String> {
    let map = case(value, &CHANGES)?;
    let conn = connect(map)?;
    let source_id = source_id(map)?;
    let after = match map.get("after") {
        Some(Value::Number(n)) if !n.is_f64() => n.as_i64(),
        _ => None,
    };
    let after = after.ok_or_else(|| fail("TypeError", "after must be an int of 64 bits"))?;
    let limit = map.get("limit").map_or(Ok(PyValue::Null), from_bridge);
    let now = jiff::Timestamp::now();
    let page = api::page_size(&limit.unwrap_or(PyValue::Null))
        .and_then(|limit| api::group_changes(&conn, source_id, after, limit, now));
    Ok(match page {
        Err(e) => reply(Err(e)),
        Ok((cursor, more, events)) => match items(&events) {
            Some(events) => reply(Ok(vec![json!(cursor), json!(more), events])),
            None => too_deep(),
        },
    })
}
