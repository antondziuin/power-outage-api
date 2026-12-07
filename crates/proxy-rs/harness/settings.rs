//! The Rust twin of `settings_script` (record-env/proxy_twin.py).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use config_rs::port::api::Settings;
use db_rs::port::api::{Database, sqlite_error};
use rusqlite::types::{Value as Sql, ValueRef};
use serde_json::{Map, Value, json};

use super::scripts::FIXED_NOW;
use super::{config_of, float_value, malformed};
use crate::port::api::{self, LogFn};

fn cell_json(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => float_value(f),
        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
        ValueRef::Blob(b) => json!({"$bytes": b}),
    }
}

fn sql_param(v: &Value) -> Result<Sql, String> {
    Ok(match v {
        Value::Null => Sql::Null,
        Value::Bool(b) => Sql::Integer(i64::from(*b)),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Sql::Integer(i),
            None => Sql::Real(n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) => Sql::Text(s.clone()),
        _ => return Err(malformed("sql parameters")),
    })
}

fn settings_json(s: &Settings) -> Value {
    json!({
        "provider_proxy_required": s.provider_proxy_required,
        "proxy_enabled": s.proxy_enabled,
        "proxy_host": s.proxy_host,
        "proxy_port": s.proxy_port,
        "proxy_type": s.proxy_type,
        "proxy_connect_timeout": float_value(s.proxy_connect_timeout),
        "proxy_read_timeout": float_value(s.proxy_read_timeout),
        "proxy_write_timeout": float_value(s.proxy_write_timeout),
        "proxy_healthcheck_url": s.proxy_healthcheck_url,
        "proxy_username": s.proxy_username,
        "proxy_password": s.proxy_password,
    })
}

fn temp_folder() -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    std::env::temp_dir().join(format!("proxy-rs-{}-{n}", std::process::id()))
}

struct Run<'a> {
    db: &'a Database,
    env: BTreeMap<String, String>,
    logs: Arc<Mutex<Vec<Value>>>,
}

impl Run<'_> {
    fn step(&mut self, op: &str, args: &[Value]) -> Result<Result<Value, String>, String> {
        let text = |e: api::ProxyError| e.to_text();
        Ok(match op {
            "env" => {
                let Some(Value::Object(m)) = args.first() else {
                    return Err(malformed("step"));
                };
                self.env = m
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string()))
                    .collect();
                Ok(Value::Null)
            }
            "sql" => {
                let Some(Value::String(sql)) = args.first() else {
                    return Err(malformed("step"));
                };
                let params: Vec<Sql> = match args.get(1) {
                    Some(Value::Array(p)) => p.iter().map(sql_param).collect::<Result<_, _>>()?,
                    _ => Vec::new(),
                };
                self.db
                    .transaction(|conn| {
                        conn.execute(sql, rusqlite::params_from_iter(params.iter()))
                            .map_err(sqlite_error)?;
                        Ok(())
                    })
                    .map(|()| Value::Null)
                    .map_err(|e| e.to_string())
            }
            "save" => {
                let fields = args.first().cloned().unwrap_or_else(|| json!({}));
                let now =
                    jiff::Timestamp::from_second(FIXED_NOW).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
                config_of(&fields)
                    .and_then(|c| api::save_proxy_settings(self.db, &c, now).map_err(text))
                    .map(|()| Value::Null)
            }
            "load" => {
                let root = std::env::current_dir().unwrap_or_default();
                match Settings::from_vars(&self.env, &root) {
                    Err(e) => Err(format!("ValueError: {}", e.0)),
                    Ok(base) => {
                        let logs = self.logs.clone();
                        let log: LogFn = Arc::new(move |level: &str, message: String| {
                            logs.lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push(json!([level, message]));
                        });
                        api::load_proxy_settings(self.db, &base, &root, &log)
                            .map_err(text)
                            .map(|loaded| {
                                json!({
                                    "same": loaded.is_none(),
                                    "settings": settings_json(loaded.as_ref().unwrap_or(&base)),
                                })
                            })
                    }
                }
            }
            "rows" | "columns" => {
                let sql = if op == "rows" {
                    "SELECT * FROM proxy_settings"
                } else {
                    "PRAGMA table_info(proxy_settings)"
                };
                self.db
                    .read(|conn| {
                        let mut stmt = conn.prepare(sql).map_err(sqlite_error)?;
                        let names: Vec<String> =
                            stmt.column_names().iter().map(|n| n.to_string()).collect();
                        let mut rows = stmt.query([]).map_err(sqlite_error)?;
                        let mut out = Vec::new();
                        while let Some(row) = rows.next().map_err(sqlite_error)? {
                            if op == "columns" {
                                out.push(cell_json(row.get_ref(1).map_err(sqlite_error)?));
                                continue;
                            }
                            let mut m = Map::new();
                            for (i, name) in names.iter().enumerate() {
                                m.insert(
                                    name.clone(),
                                    cell_json(row.get_ref(i).map_err(sqlite_error)?),
                                );
                            }
                            out.push(Value::Object(m));
                        }
                        Ok(Value::Array(out))
                    })
                    .map_err(|e| e.to_string())
            }
            _ => return Err(malformed("step")),
        })
    }
}

/// Harness export `settings_script(steps)`.
pub fn settings_script(steps: &Value) -> Result<Value, String> {
    let Value::Array(steps) = steps else {
        return Err(malformed("steps"));
    };
    let folder = temp_folder();
    let now = jiff::Timestamp::from_second(FIXED_NOW).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    let db = Database::open_with(folder.join("power.db"), "dtek-kyiv", Arc::new(move || now))
        .map_err(|e| e.to_string())?;
    let mut run = Run {
        db: &db,
        env: BTreeMap::new(),
        logs: Arc::default(),
    };
    let mut out = Vec::new();
    let mut failure = None;
    for (index, step) in steps.iter().enumerate() {
        let Some((Value::String(op), args)) = step.as_array().and_then(|s| s.split_first()) else {
            failure = Some(malformed(&format!("step {index}")));
            break;
        };
        match run.step(op, args) {
            Err(_) => {
                failure = Some(malformed(&format!("step {index}")));
                break;
            }
            Ok(result) => {
                let logs = std::mem::take(&mut *run.logs.lock().unwrap_or_else(|e| e.into_inner()));
                out.push(match result {
                    Ok(v) => json!({"ok": v, "logs": logs}),
                    Err(e) => json!({"error": e, "logs": logs}),
                });
            }
        }
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&folder);
    match failure {
        Some(e) => Err(e),
        None => Ok(Value::Array(out)),
    }
}
