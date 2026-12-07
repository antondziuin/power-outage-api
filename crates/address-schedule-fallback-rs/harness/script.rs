//! The Rust twin of `script(steps)` (record-env/address_schedule_fallback_twin.py documents the
//! steps): one in-memory SQLite connection, the memos by name, one result per step.

use std::collections::HashMap;

use crate::port::api::{self, Key, ReferenceSettings, RegionalMemo, Tz, When};
use py_datetime::Naive;
use py_value::bridge::{from_bridge, to_bridge, truthy};
use py_value::{PyError, PyValue};
use rusqlite::Connection;
use rusqlite::types::Value as Cell;
use serde_json::{Value, json};

struct Malformed;

fn check(condition: bool) -> Result<(), Malformed> {
    condition.then_some(()).ok_or(Malformed)
}

fn text(value: &Value) -> Result<String, Malformed> {
    value.as_str().map(str::to_string).ok_or(Malformed)
}

fn error(e: PyError) -> Value {
    json!({"error": format!("{}: {}", e.class, e.message)})
}

fn param(value: &Value) -> Result<Cell, Malformed> {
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
        Value::Bool(b) => Cell::Integer(i64::from(*b)),
        Value::Number(n) if n.is_i64() => Cell::Integer(n.as_i64().unwrap_or_default()),
        Value::Number(n) => Cell::Real(n.as_f64().ok_or(Malformed)?),
        Value::String(s) => Cell::Text(s.clone()),
        Value::Array(_) => return Err(Malformed),
    })
}

fn settings(value: &Value) -> Result<ReferenceSettings, Malformed> {
    let mut out = ReferenceSettings::default();
    if value.is_null() {
        return Ok(out);
    }
    let map = value.as_object().ok_or(Malformed)?;
    for (name, value) in map {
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

/// `utcoffset()` of a Kyiv local time with fold 1: in a gap or a fold, the offset after the
/// transition.
fn later_offset(local: Naive) -> i64 {
    let ((y, mo, d), (h, mi, s, _)) = (local.ymd(), local.time());
    let narrow = |v: i64| i8::try_from(v).unwrap_or(0);
    let civil = jiff::civil::DateTime::new(
        y as i16,
        narrow(mo),
        narrow(d),
        narrow(h),
        narrow(mi),
        narrow(s),
        0,
    );
    let offset = civil.map(|dt| {
        match scraper_rs::port::api::source_tz()
            .to_ambiguous_timestamp(dt)
            .offset()
        {
            jiff::tz::AmbiguousOffset::Unambiguous { offset } => offset,
            jiff::tz::AmbiguousOffset::Gap { after, .. }
            | jiff::tz::AmbiguousOffset::Fold { after, .. } => after,
        }
    });
    offset.map_or(0, |o| i64::from(o.seconds()) * 1_000_000)
}

fn now_of(value: &Value, now_secs: f64) -> Result<Result<When, PyError>, Malformed> {
    if value.is_null() {
        return Ok(When::from_timestamp(now_secs));
    }
    let map = value.as_object().ok_or(Malformed)?;
    if let (1, Some(iso)) = (map.len(), map.get("iso")) {
        let (local, offset) = py_datetime::fromisoformat(&text(iso)?).ok_or(Malformed)?;
        let offset = offset.ok_or(Malformed)?;
        let tz = if offset == 0 { Tz::Utc } else { Tz::Fixed };
        return Ok(Ok(When::at(local, offset, tz)));
    }
    check(map.len() == 2)?;
    let (Some(kyiv), Some(fold)) = (map.get("kyiv"), map.get("fold").and_then(Value::as_i64))
    else {
        return Err(Malformed);
    };
    let (local, offset) = py_datetime::fromisoformat(&text(kyiv)?).ok_or(Malformed)?;
    check(offset.is_none())?;
    Ok(Ok(match fold {
        0 => When::kyiv(local),
        1 => When::at(local, later_offset(local), Tz::Kyiv),
        _ => return Err(Malformed),
    }))
}

fn execute(conn: &Connection, sql: &str, params: &[Cell]) -> Result<(), PyError> {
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
        return Ok(());
    }
    let mut rows = prepared.stmt.raw_query();
    rows.next().map_err(|e| py_sqlite::error(&e))?;
    Ok(())
}

struct Run {
    conn: Connection,
    memos: HashMap<String, RegionalMemo>,
    now_secs: f64,
}

impl Run {
    fn step(&mut self, step: &Value) -> Result<Value, Malformed> {
        let step = step.as_array().filter(|s| !s.is_empty()).ok_or(Malformed)?;
        let op = step[0].as_str().ok_or(Malformed)?;
        let args = &step[1..];
        let done = |result: Result<Value, PyError>| match result {
            Ok(value) => json!({ "ok": value }),
            Err(e) => error(e),
        };
        match op {
            "sql" => {
                check(args.len() == 2)?;
                let params = args[1].as_array().ok_or(Malformed)?;
                let params = params.iter().map(param).collect::<Result<Vec<_>, _>>()?;
                let sql = text(&args[0])?;
                Ok(done(
                    execute(&self.conn, &sql, &params).map(|()| Value::Null),
                ))
            }
            "buildings" => {
                check(args.len() == 4)?;
                let [source_id, settlement, street] =
                    [text(&args[0])?, text(&args[1])?, text(&args[2])?];
                let settings = settings(&args[3])?;
                let now = jiff::Timestamp::from_microsecond((self.now_secs * 1e6).round() as i64)
                    .unwrap_or(jiff::Timestamp::UNIX_EPOCH);
                let out = api::reference_buildings(
                    &self.conn,
                    &source_id,
                    &settlement,
                    &street,
                    &settings,
                    now,
                );
                Ok(done(out.map(|b| json!(b))))
            }
            "schedule" => {
                check(args.len() == 5)?;
                let key = args[0]
                    .as_array()
                    .filter(|k| k.len() == 4)
                    .ok_or(Malformed)?;
                let key: Key = [
                    text(&key[0])?,
                    text(&key[1])?,
                    text(&key[2])?,
                    text(&key[3])?,
                ];
                let state = from_bridge(&args[1]).map_err(|_| Malformed)?;
                let settings = settings(&args[2])?;
                let now = now_of(&args[3], self.now_secs)?;
                let memo = match &args[4] {
                    Value::Null => None,
                    name => Some(self.memos.entry(text(name)?).or_default()),
                };
                let state = (!matches!(state, PyValue::Null)).then_some(&state);
                let out = now.and_then(|now| {
                    api::reference_schedule(&self.conn, &key, state, &settings, &now, memo)
                });
                Ok(done(out.map(|r| r.map_or(Value::Null, |r| to_bridge(&r)))))
            }
            _ => Err(Malformed),
        }
    }
}

/// Runs `steps` as the Python twin does; `now_secs` is the clock (`utcnow()`).
pub fn run(steps: &Value, now_secs: f64) -> Result<Value, String> {
    let Value::Array(steps) = steps else {
        return Err("TypeError: steps must be a list".into());
    };
    let conn = Connection::open_in_memory().map_err(|e| format!("OSError: {e}"))?;
    let mut run = Run {
        conn,
        memos: HashMap::new(),
        now_secs,
    };
    let mut results = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        match run.step(step) {
            Ok(result) => results.push(result),
            Err(Malformed) => return Err(format!("TypeError: malformed step {index}")),
        }
    }
    Ok(Value::Array(results))
}
