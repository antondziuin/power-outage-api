//! The Rust twin of `script(steps)` (record-env/address_state_view_twin.py documents the steps):
//! one in-memory SQLite connection, one result per step.

use super::DictRow;
use crate::port::api::{self, Fields, PyError, PyInt, PyValue, ReferenceSettings, Row};
use py_value::bridge::{from_bridge, to_bridge, truthy};
use rusqlite::Connection;
use rusqlite::types::{Value as Cell, ValueRef};
use serde_json::{Map, Value, json};

struct Malformed;

fn check(condition: bool) -> Result<(), Malformed> {
    condition.then_some(()).ok_or(Malformed)
}

fn text(value: &Value) -> Result<String, Malformed> {
    value.as_str().map(str::to_string).ok_or(Malformed)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A parameter or a dict row value: null, (bool,) int, float, str, `{"hex": text}` (bytes) or
/// `{"pack": value}` (`db.pack_json(value)`).
fn param(value: &Value, bools: bool) -> Result<Cell, Malformed> {
    Ok(match value {
        Value::Object(map) => {
            check(map.len() == 1)?;
            if let Some(packed) = map.get("pack") {
                let packed = from_bridge(packed).map_err(|_| Malformed)?;
                return Ok(Cell::Blob(db_rs::port::api::pack_json(&packed)));
            }
            let hex = map.get("hex").and_then(Value::as_str).ok_or(Malformed)?;
            let byte = |i: usize| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok();
            check(hex.len() % 2 == 0)?;
            let bytes: Option<Vec<u8>> = (0..hex.len()).step_by(2).map(byte).collect();
            Cell::Blob(bytes.ok_or(Malformed)?)
        }
        Value::Null => Cell::Null,
        Value::Bool(b) if bools => Cell::Integer(i64::from(*b)),
        Value::Number(n) if n.is_i64() => Cell::Integer(n.as_i64().unwrap_or_default()),
        Value::Number(n) if n.is_f64() => Cell::Real(n.as_f64().ok_or(Malformed)?),
        Value::String(s) => Cell::Text(s.clone()),
        _ => return Err(Malformed),
    })
}

fn params(value: &Value) -> Result<Vec<Cell>, Malformed> {
    let items = value.as_array().ok_or(Malformed)?;
    items.iter().map(|p| param(p, true)).collect()
}

fn cell(value: &Cell) -> Value {
    match value {
        Cell::Null => Value::Null,
        Cell::Integer(i) => json!(i),
        Cell::Real(f) => json!(f),
        Cell::Text(s) => json!(s),
        // zlib output may differ from CPython's (ADR-012); the JSON it holds may not.
        Cell::Blob(b) => match db_rs::port::api::unpack_json(ValueRef::Blob(b)) {
            Ok(value) => json!({ "json": to_bridge(&value) }),
            Err(_) => json!({ "hex": hex(b) }),
        },
    }
}

fn row_json(row: &Row) -> Value {
    Value::Array(
        row.0
            .iter()
            .map(|(name, v)| json!([name, cell(v)]))
            .collect(),
    )
}

fn settings(value: &Value) -> Result<ReferenceSettings, Malformed> {
    let mut out = ReferenceSettings::default();
    if value.is_null() {
        return Ok(out);
    }
    for (name, value) in value.as_object().ok_or(Malformed)? {
        match name.as_str() {
            "group_lookup_enabled" => out.group_lookup_enabled = truthy(value),
            "schedule_fallback_max_age_seconds" => {
                out.max_age_seconds = value.as_f64().ok_or(Malformed)?;
            }
            _ => return Err(Malformed),
        }
    }
    Ok(out)
}

/// `conn.execute(sql, params)` with CPython's checks; the first row when `fetch`.
fn execute(
    conn: &Connection,
    sql: &str,
    params: &[Cell],
    fetch: bool,
) -> Result<Option<Row>, PyError> {
    let mut prepared = py_sqlite::prepare(conn, sql)?;
    let count = prepared.stmt.parameter_count();
    if params.len() != count {
        let message = format!(
            "Incorrect number of bindings supplied. The current statement uses {count}, and there are {} supplied.",
            params.len()
        );
        return Err(PyError::new("ProgrammingError", message));
    }
    for (i, value) in params.iter().enumerate() {
        let bound = prepared.stmt.raw_bind_parameter(i + 1, value);
        bound.map_err(|e| py_sqlite::error(&e))?;
    }
    if prepared.empty {
        return Ok(None);
    }
    let names: Vec<String> = prepared
        .stmt
        .column_names()
        .iter()
        .map(|n| n.to_string())
        .collect();
    let mut rows = prepared.stmt.raw_query();
    let row = rows.next().map_err(|e| py_sqlite::error(&e))?;
    let (Some(row), true) = (row, fetch) else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for (i, name) in names.into_iter().enumerate() {
        out.push((
            name,
            row.get::<_, Cell>(i).map_err(|e| py_sqlite::error(&e))?,
        ));
    }
    Ok(Some(Row(out)))
}

enum RowSpec {
    Query(String, Vec<Cell>),
    Dict(DictRow),
}

fn row_spec(value: &Value) -> Result<RowSpec, Malformed> {
    let map = value
        .as_object()
        .filter(|m| m.len() == 1)
        .ok_or(Malformed)?;
    if let Some(query) = map.get("query") {
        let query = query.as_array().filter(|q| q.len() == 2).ok_or(Malformed)?;
        return Ok(RowSpec::Query(text(&query[0])?, params(&query[1])?));
    }
    let pairs = map.get("dict").and_then(Value::as_array).ok_or(Malformed)?;
    let mut row = DictRow::default();
    for pair in pairs {
        let pair = pair.as_array().filter(|p| p.len() == 2).ok_or(Malformed)?;
        row.0.push((text(&pair[0])?, param(&pair[1], false)?));
    }
    Ok(RowSpec::Dict(row))
}

fn view_json(view: api::SavedState) -> Value {
    let mut out = Map::new();
    out.insert("address_id".into(), cell(&view.address_id));
    out.insert(
        "state".into(),
        view.state.as_ref().map_or(Value::Null, to_bridge),
    );
    out.insert("observed_at".into(), cell(&view.observed_at));
    out.insert("last_checked_at".into(), cell(&view.last_checked_at));
    if let Value::Object(fresh) = super::freshness_json(view.freshness, cell(&view.availability)) {
        out.extend(fresh);
    }
    if let Some(reference) = &view.schedule_fallback {
        out.insert("schedule_fallback".into(), to_bridge(reference));
    }
    Value::Object(out)
}

fn saved(
    conn: &Connection,
    args: &[Value],
    now: jiff::Timestamp,
) -> Result<Result<Value, PyError>, Malformed> {
    check(args.len() == 2 || args.len() == 3)?;
    let spec = row_spec(&args[0])?;
    let settings = settings(&args[1])?;
    let maximum_age = match args.get(2) {
        Some(value) => from_bridge(value).map_err(|_| Malformed)?,
        None => PyValue::Int(PyInt::Small(api::DEFAULT_MAX_AGE)),
    };
    let none = || PyError::new("TypeError", "'NoneType' object is not subscriptable");
    let run = || -> Result<Value, PyError> {
        let (view, projection, snapshot) = match &spec {
            RowSpec::Query(sql, params) => {
                let row = execute(conn, sql, params, true)?.ok_or_else(none)?;
                api::saved_address_state(conn, &row as &dyn Fields, &maximum_age, &settings, now)?
            }
            RowSpec::Dict(row) => {
                api::saved_address_state(conn, row, &maximum_age, &settings, now)?
            }
        };
        let rows = |r: Option<Row>| r.as_ref().map_or(Value::Null, row_json);
        Ok(
            json!({"view": view_json(view), "projection": rows(projection), "snapshot": rows(snapshot)}),
        )
    };
    Ok(run())
}

fn step(conn: &Connection, step: &Value, now: jiff::Timestamp) -> Result<Value, Malformed> {
    let step = step.as_array().filter(|s| !s.is_empty()).ok_or(Malformed)?;
    let (op, args) = (step[0].as_str().ok_or(Malformed)?, &step[1..]);
    let result = match op {
        "sql" => {
            check(args.len() == 2)?;
            let (sql, params) = (text(&args[0])?, params(&args[1])?);
            execute(conn, &sql, &params, false).map(|_| Value::Null)
        }
        "saved" => saved(conn, args, now)?,
        _ => return Err(Malformed),
    };
    Ok(match result {
        Ok(value) => json!({ "ok": value }),
        Err(e) => json!({"error": format!("{}: {}", e.class, e.message)}),
    })
}

/// Runs `steps` as the Python twin does; `now` is the clock.
pub fn run(steps: &Value, now: jiff::Timestamp) -> Result<Value, String> {
    let Value::Array(steps) = steps else {
        return Err("TypeError: steps must be a list".into());
    };
    let conn = Connection::open_in_memory().map_err(|e| format!("OSError: {e}"))?;
    // rusqlite's bundled SQLite enforces foreign keys by default; CPython's sqlite3 does not.
    conn.pragma_update(None, "foreign_keys", false)
        .map_err(|e| format!("OSError: {e}"))?;
    let mut results = Vec::new();
    for (index, item) in steps.iter().enumerate() {
        match step(&conn, item, now) {
            Ok(result) => results.push(result),
            Err(Malformed) => return Err(format!("TypeError: malformed step {index}")),
        }
    }
    Ok(Value::Array(results))
}
