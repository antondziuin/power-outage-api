//! The Rust twin of `record-env/mcp_gateway_twin.py` (its docstring describes the case and the
//! steps): the power database with an [`McpStore`] on the fixed clocks and tokens in a fresh
//! temporary folder, the kd and yasno files, a [`Gateway`] in place of `McpGateway` and the admin
//! endpoints of [`super::api::admin`] in place of the router's.

use super::api::admin::{self, Refusal};
use super::api::{Body, Env, Gateway, Head, MAX_BODY_BYTES, render};
use db_rs::port::api::{DEFAULT_SOURCE, Database};
use mcp_data_rs::port::api::{QuerySlot, query_slot};
use mcp_store_rs::port::api::{McpEnv, McpStore, py};
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyValue};
use pydantic_compat::{Loc, Model};
use request_models::mcp_auth::{McpAccountCreate, McpAccountUpdate, McpSettingsUpdate};
use serde_json::{Value as Json, json};
use sources_rs::port::api::{Source, builtin_sources};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

const START: &str = "2026-11-20T08:00:00+00:00";
const MONOTONIC: f64 = 1000.0;
const CASE_KEYS: [&str; 6] = ["power", "kd", "yasno", "host", "sources", "steps"];

struct Malformed;

fn check(condition: bool) -> Result<(), Malformed> {
    condition.then_some(()).ok_or(Malformed)
}

fn text(value: Option<&Json>) -> Result<String, Malformed> {
    value
        .and_then(Json::as_str)
        .map(str::to_string)
        .ok_or(Malformed)
}

fn py_of(value: &Json) -> PyValue {
    from_bridge(value).unwrap_or(PyValue::Null)
}

fn error(e: PyError) -> Json {
    json!({"error": format!("{}: {}", e.class, e.message)})
}

/// A chunk of a body: UTF-8 text or the recorder's `{"$bytes": [...]}`.
fn bytes(value: &Json) -> Result<Vec<u8>, Malformed> {
    match value {
        Json::String(text) => Ok(text.as_bytes().to_vec()),
        other => match from_bridge(other).ok().and_then(|v| v.into_str().ok()) {
            Some(text) => Ok(text.into_bytes()),
            None => match other.get("$bytes").and_then(Json::as_array) {
                Some(items) => items
                    .iter()
                    .map(|b| {
                        b.as_u64()
                            .and_then(|b| u8::try_from(b).ok())
                            .ok_or(Malformed)
                    })
                    .collect(),
                None => Err(Malformed),
            },
        },
    }
}

/// `sqlite3.connect(path).executescript(text)` (rusqlite's own foreign keys off, as CPython's).
fn execute(path: &Path, text: &str) -> Result<(), String> {
    let conn = rusqlite::Connection::open(path).map_err(|e| e.to_string())?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA foreign_keys=OFF")
        .map_err(|e| e.to_string())?;
    conn.execute_batch(text).map_err(|e| e.to_string())
}

/// The twin's tokens: `tok{k}x{n}` padded with `_` to `token_urlsafe(n)`'s length.
fn tokens() -> notifications_rs::port::api::Tokens {
    let counter = Arc::new(AtomicU64::new(0));
    Arc::new(move |n: usize| {
        let k = counter.fetch_add(1, Ordering::SeqCst);
        let token = format!("tok{k}x{n}");
        let fill = (4 * n).div_ceil(3).saturating_sub(token.len());
        Ok(token + &"_".repeat(fill))
    })
}

/// A fresh folder under the temporary directory, removed when dropped.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Result<Folder, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "mcp-gateway-case-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        );
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).map_err(|e| e.to_string())?;
        Ok(Folder(path))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The case's clocks: the wall clock (nanoseconds) and the monotonic clock.
#[derive(Clone)]
struct Clocks {
    wall: Arc<Mutex<i128>>,
    mono: Arc<Mutex<f64>>,
}

impl Clocks {
    fn now(&self) -> jiff::Timestamp {
        let ns = *self.wall.lock().unwrap_or_else(PoisonError::into_inner);
        jiff::Timestamp::from_nanosecond(ns).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
    }

    fn set(&self, iso: &str) -> Result<(), Malformed> {
        let instant: jiff::Timestamp = iso.parse().map_err(|_| Malformed)?;
        *self.wall.lock().unwrap_or_else(PoisonError::into_inner) = instant.as_nanosecond();
        Ok(())
    }

    fn seconds(&self) -> f64 {
        let ns = *self.wall.lock().unwrap_or_else(PoisonError::into_inner);
        ns as f64 / 1e9
    }

    fn monotonic(&self) -> Arc<dyn Fn() -> f64 + Send + Sync> {
        let mono = Arc::clone(&self.mono);
        Arc::new(move || *mono.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

struct Case {
    store: McpStore,
    gateway: Gateway,
    host: String,
    databases: Vec<(String, PathBuf)>,
    sources: Option<Vec<Source>>,
    clocks: Clocks,
}

impl Case {
    fn env(&self) -> Env<'_> {
        Env {
            store: &self.store,
            host: &self.host,
            databases: self.databases.clone(),
            sources: self.sources.clone(),
            now: self.clocks.seconds(),
            today: self.clocks.now(),
            monotonic: Some(self.clocks.monotonic()),
        }
    }

    /// `["mcp", request]`: `__call__` on the dedicated host and `/mcp`.
    fn request(&self, request: &Json) -> Result<Json, Malformed> {
        let keys = ["method", "headers", "client", "chunks", "gone"];
        let map = request.as_object().ok_or(Malformed)?;
        check(map.keys().all(|k| keys.contains(&k.as_str())))?;
        let mut headers = vec![(b"host".to_vec(), latin1(&self.host)?)];
        for field in map
            .get("headers")
            .and_then(Json::as_array)
            .unwrap_or(&Vec::new())
        {
            let pair = field.as_array().ok_or(Malformed)?;
            check(pair.len() == 2)?;
            let name = text(pair.first())?.to_ascii_lowercase();
            headers.push((latin1(&name)?, latin1(&text(pair.get(1))?)?));
        }
        let client = match map.get("client") {
            None | Some(Json::Null) => None,
            value => Some(text(value)?),
        };
        let chunks: Vec<Vec<u8>> = match map.get("chunks") {
            None => vec![Vec::new()],
            Some(Json::Array(items)) => items.iter().map(bytes).collect::<Result<_, _>>()?,
            Some(_) => return Err(Malformed),
        };
        let gone = match map.get("gone") {
            None => false,
            Some(Json::Bool(gone)) => *gone,
            Some(_) => return Err(Malformed),
        };
        check(!chunks.is_empty())?;
        let method = match map.get("method") {
            None => "POST".to_string(),
            value => text(value)?,
        };
        let head = Head {
            method: &method,
            headers: &headers,
            client: client.as_deref(),
        };
        let env = self.env();
        let reply = match self.gateway.admit(&env, &head) {
            Err(reply) => reply,
            Ok(admitted) => {
                let total: usize = chunks.iter().map(Vec::len).sum();
                let body = if total > MAX_BODY_BYTES {
                    Body::TooLarge
                } else if gone {
                    Body::Gone
                } else {
                    Body::Read(chunks.concat())
                };
                self.gateway.respond(&env, &admitted, body)
            }
        };
        Ok(match render(&reply) {
            Ok(response) => {
                let fields = response.headers.fields().iter().map(|(name, value)| {
                    let (name, value) = (
                        String::from_utf8_lossy(name),
                        String::from_utf8_lossy(value),
                    );
                    json!([name, value])
                });
                json!({
                    "status": response.status,
                    "headers": fields.collect::<Vec<_>>(),
                    "body": String::from_utf8_lossy(&response.body),
                })
            }
            Err(line) => json!({"error": line}),
        })
    }

    /// `["admin", route, method, account_id, body]`.
    fn admin(&self, step: &[Json]) -> Result<Json, Malformed> {
        check(step.len() == 4)?;
        let route = text(step.first())?;
        let method = text(step.get(1))?;
        let account_id = match step.get(2) {
            Some(Json::Null) => None,
            value => Some(text(value)?),
        };
        let body = step.get(3).map(py_of).unwrap_or(PyValue::Null);
        let routes = ["status", "settings", "create", "update", "rotate", "delete"];
        check(routes.contains(&route.as_str()))?;
        if let Err(refusal) = admin::require(&method) {
            return Ok(refused(refusal));
        }
        let id = || account_id.clone().ok_or(Malformed);
        let store = &self.store;
        let answer = match route.as_str() {
            "status" => admin::status(store),
            "settings" => match validated::<McpSettingsUpdate>(&body) {
                Ok(body) => admin::settings(store, &body),
                Err(invalid) => return Ok(invalid),
            },
            "create" => match validated::<McpAccountCreate>(&body) {
                Ok(body) => admin::create(store, &body),
                Err(invalid) => return Ok(invalid),
            },
            "update" => match validated::<McpAccountUpdate>(&body) {
                Ok(body) => admin::update(store, &id()?, &body),
                Err(invalid) => return Ok(invalid),
            },
            "rotate" => admin::rotate(store, &id()?),
            _ => admin::delete(store, &id()?),
        };
        Ok(match answer {
            Ok((status, value)) => {
                let body = fastapi_compat::json::render(&value)
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
                    .unwrap_or_default();
                json!({"ok": to_bridge(&value), "status": status, "body": body})
            }
            Err(refusal) => refused(refusal),
        })
    }

    /// `["store", method, args...]`.
    fn store_call(&self, step: &[Json]) -> Result<Json, Malformed> {
        let method = text(step.first())?;
        let arity = match method.as_str() {
            "update" => 2,
            "set_enabled" | "revoke" | "delete" => 1,
            _ => return Err(Malformed),
        };
        check(step.len() == arity + 1)?;
        let arg = py_of(&step[1]);
        let store = &self.store;
        let found = match method.as_str() {
            "set_enabled" => py::switch(&arg).and_then(|flag| store.set_enabled(flag)),
            "update" => {
                let Some(changes) = step.get(2).map(py_of).and_then(|v| v.into_dict().ok()) else {
                    return Err(Malformed);
                };
                store.update(&arg, &changes).map(PyValue::Dict)
            }
            "revoke" => store.revoke(&arg).map(PyValue::Dict),
            _ => store.delete(&arg).map(|()| PyValue::Null),
        };
        Ok(found.map_or_else(error, |value| json!({"ok": to_bridge(&value)})))
    }
}

fn latin1(text: &str) -> Result<Vec<u8>, Malformed> {
    starlette_compat::headers::latin1(text).map_err(|_| Malformed)
}

fn refused(refusal: Refusal) -> Json {
    match refusal {
        Refusal::Http { status, detail } => json!({"http": [status, detail, []]}),
        Refusal::Unhandled(line) => json!({"error": line}),
    }
}

/// The body validated by the route's model; `Err` is the `invalid` outcome.
fn validated<M: Model>(body: &PyValue) -> Result<M, Json> {
    M::validate_body(body, &[Loc::Key("body".into())]).map_err(|errors| {
        let errors: Vec<Json> = errors
            .iter()
            .map(|e| {
                let loc: Vec<Json> = e
                    .loc
                    .iter()
                    .map(|part| match part {
                        Loc::Key(key) => json!(key),
                        Loc::Index(i) => json!(i),
                    })
                    .collect();
                json!([e.kind, loc])
            })
            .collect();
        json!({"invalid": errors})
    })
}

fn setup(case: &Json, folder: &Path) -> Result<Result<Case, String>, Malformed> {
    let map = case.as_object().ok_or(Malformed)?;
    check(map.keys().all(|k| CASE_KEYS.contains(&k.as_str())))?;
    let host = text(map.get("host"))?;
    let clocks = Clocks {
        wall: Arc::new(Mutex::new(0)),
        mono: Arc::new(Mutex::new(MONOTONIC)),
    };
    clocks.set(START)?;
    let sources = match map.get("sources") {
        None | Some(Json::Null) => None,
        Some(Json::Array(ids)) => {
            let catalogue = builtin_sources();
            let mut chosen = Vec::new();
            for id in ids {
                let id = id.as_str().ok_or(Malformed)?;
                let found = catalogue.iter().find(|s| s.id == id).ok_or(Malformed)?;
                chosen.push(found.clone());
            }
            Some(chosen)
        }
        Some(_) => return Err(Malformed),
    };
    let databases: Vec<(String, PathBuf)> = ["power", "kd", "yasno"]
        .iter()
        .map(|name| (name.to_string(), folder.join(format!("{name}.db"))))
        .collect();
    let wall = clocks.clone();
    let clock: db_rs::port::api::Clock = Arc::new(move || wall.now());
    let db = match Database::open_with(&databases[0].1, DEFAULT_SOURCE, clock) {
        Ok(db) => Arc::new(db),
        Err(e) => return Ok(Err(format!("{}: {}", e.class, e.message))),
    };
    let wall = clocks.clone();
    let env = McpEnv {
        clock: Arc::new(move || wall.seconds()),
        tokens: tokens(),
    };
    let store = match McpStore::with_env(db, env, Some(format!("https://{host}/mcp"))) {
        Ok(store) => store,
        Err(e) => return Ok(Err(format!("{}: {}", e.class, e.message))),
    };
    let power = match map.get("power") {
        None => Vec::new(),
        Some(Json::Array(items)) => items.clone(),
        Some(_) => return Err(Malformed),
    };
    for statement in &power {
        let statement = statement.as_str().ok_or(Malformed)?;
        if let Err(e) = execute(&databases[0].1, statement) {
            return Ok(Err(e));
        }
    }
    for (name, path) in &databases[1..] {
        match map.get(name.as_str()) {
            None | Some(Json::Null) => {}
            Some(Json::String(text)) => {
                if let Err(e) = execute(path, text) {
                    return Ok(Err(e));
                }
            }
            Some(_) => return Err(Malformed),
        }
    }
    let gateway = Gateway::new(clocks.monotonic());
    Ok(Ok(Case {
        store,
        gateway,
        host,
        databases,
        sources,
        clocks,
    }))
}

fn steps(case: &Case, steps: &[Json]) -> Result<Vec<Json>, Malformed> {
    let mut outcomes = Vec::new();
    // The query slots another reader holds; dropping them gives them back.
    let mut held: Vec<QuerySlot> = Vec::new();
    for step in steps {
        let step = step.as_array().ok_or(Malformed)?;
        let op = text(step.first())?;
        let rest = &step[1..];
        let outcome = match op.as_str() {
            "account" => {
                check(rest.len() == 2)?;
                let created = case.store.create(&py_of(&rest[0]), &py_of(&rest[1]));
                created.map_or_else(error, |value| json!({"ok": to_bridge(&value)}))
            }
            "store" => case.store_call(rest)?,
            "admin" => case.admin(rest)?,
            "mcp" => {
                check(rest.len() == 1)?;
                case.request(&rest[0])?
            }
            "sql" => {
                check(rest.len() == 2)?;
                let name = text(rest.first())?;
                let path = case
                    .databases
                    .iter()
                    .find(|(n, _)| *n == name)
                    .ok_or(Malformed)?;
                match execute(&path.1, &text(rest.get(1))?) {
                    Ok(()) => json!({"ok": null}),
                    Err(e) => json!({"error": e}),
                }
            }
            "tick" => {
                check(rest.len() == 1 && !rest[0].is_boolean())?;
                let seconds = rest[0].as_f64().ok_or(Malformed)?;
                *case
                    .clocks
                    .mono
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) += seconds;
                json!({"ok": null})
            }
            "wall" => {
                check(rest.len() == 1)?;
                case.clocks.set(&text(rest.first())?)?;
                json!({"ok": null})
            }
            "slot" => {
                check(rest.len() == 1)?;
                match text(rest.first())?.as_str() {
                    "hold" => match query_slot() {
                        Ok(slot) => {
                            held.push(slot);
                            json!({"ok": true})
                        }
                        Err(_) => json!({"ok": false}),
                    },
                    "release" => {
                        check(held.pop().is_some())?;
                        json!({"ok": null})
                    }
                    _ => return Err(Malformed),
                }
            }
            _ => return Err(Malformed),
        };
        outcomes.push(outcome);
    }
    Ok(outcomes)
}

/// Runs a case; `Err` is the twin's `TypeError: malformed case` (or a failed setup).
pub fn run(case: &Json) -> Result<Json, String> {
    let malformed = || "TypeError: malformed case".to_string();
    let folder = Folder::new()?;
    let built = setup(case, &folder.0).map_err(|_| malformed())?;
    let built = built?;
    let list = case
        .get("steps")
        .and_then(Json::as_array)
        .ok_or_else(malformed)?;
    let outcomes = steps(&built, list).map_err(|_| malformed())?;
    drop(built);
    Ok(json!({"steps": outcomes}))
}
