//! `script(case)`: `BotStore` over a real address service on a fresh database. The Python twin
//! is `script` in original/bot_store_seam.py, which documents the case and the steps.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use super::{Malformed, catalog_json, cell_json, compat, error_text, sql_value};
use crate::port::api::{
    self, Authorize, BotError, BotStore, CatalogCache, Catalogs, Dict, NewSubscription, PyError,
    PyValue, Row,
};
use address_service_rs::port::api::{
    AddressClient, AddressService, BoxFuture, ClientFactory, Env, Error as ServiceError,
    GroupResolver, Parent, Parts, RefsFn,
};
use config_rs::port::api::Settings;
use py_value::bridge::{from_bridge, to_bridge};
use rusqlite::Connection;
use rusqlite::types::Value as Cell;
use serde_json::{Value, json};
use sources_rs::port::api::Source;

/// The twins' stand-in for `ServiceAuth.authorize_mutation`: records `["authorize", client,
/// scope]` and raises `PermissionError("Service permissions changed")` unless the client's row
/// is enabled, its `token_hash` equals the token and its scopes (JSON) hold the scope.
#[derive(Default)]
struct Auth {
    calls: Mutex<Vec<Value>>,
}

#[derive(Clone)]
struct Shared(Arc<Auth>);

fn denied() -> PyError {
    PyError::new("PermissionError", "Service permissions changed")
}

impl Authorize for Shared {
    fn authorize_mutation(
        &self,
        conn: &Connection,
        client: &str,
        token: &str,
        scope: &str,
    ) -> Result<(), PyError> {
        let call = json!(["authorize", client, scope]);
        self.0
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
        let query = "SELECT enabled,token_hash,scopes FROM integration_clients WHERE id=?";
        let Some(row) = api::fetch_one(conn, query, &[Cell::Text(client.into())])? else {
            return Err(denied());
        };
        let enabled = api::truthy(row.get("enabled")?);
        if !enabled || *row.get("token_hash")? != Cell::Text(token.into()) {
            return Err(denied());
        }
        let Cell::Text(scopes) = row.get("scopes")? else {
            return Err(PyError::new(
                "TypeError",
                "the JSON object must be str, bytes or bytearray",
            ));
        };
        let scopes = py_value::loads(scopes).map_err(|e| match e {
            py_value::DecodeError::Json(message) => PyError::new("JSONDecodeError", message),
            py_value::DecodeError::Other(e) => e,
        })?;
        let found = match &scopes {
            PyValue::List(items) => items.iter().any(|item| *item == PyValue::Str(scope.into())),
            PyValue::Dict(map) => map.contains_key(scope),
            PyValue::Str(s) => s.contains(scope),
            other => {
                let message = format!("argument of type '{}' is not iterable", other.type_name());
                return Err(PyError::new("TypeError", message));
            }
        };
        if found { Ok(()) } else { Err(denied()) }
    }
}

struct NoClients;

impl ClientFactory for NoClients {
    fn create(
        &self,
        _: &Source,
        _: &Settings,
        _: RefsFn,
    ) -> Result<Arc<dyn AddressClient>, ServiceError> {
        Err(ServiceError::new(
            "AssertionError",
            "Delegated API cannot use a supplier",
        ))
    }
}

struct NoLookup;

impl GroupResolver for NoLookup {
    fn resolve<'a>(&'a self, _: &'a [String; 4]) -> BoxFuture<'a, Result<(), ServiceError>> {
        Box::pin(async {
            Err(ServiceError::new(
                "AssertionError",
                "Delegated API cannot use a supplier",
            ))
        })
    }
}

fn settings(values: &Value) -> Result<Settings, Malformed> {
    let empty: HashMap<String, String> = HashMap::new();
    let mut out = Settings::from_vars(&empty, std::path::Path::new(".")).map_err(|_| Malformed)?;
    for (key, value) in values.as_object().ok_or(Malformed)? {
        let number = || {
            value
                .as_f64()
                .filter(|_| value.is_number())
                .ok_or(Malformed)
        };
        let flag = || value.as_bool().ok_or(Malformed);
        match key.as_str() {
            "integration_state_max_age_seconds" => {
                out.integration_state_max_age_seconds = number()?
            }
            "schedule_fallback_max_age_seconds" => {
                out.schedule_fallback_max_age_seconds = number()?
            }
            "address_refresh_interval" => out.address_refresh_interval = number()?,
            "group_lookup_enabled" => out.group_lookup_enabled = flag()?,
            "address_subscriptions_only" => out.address_subscriptions_only = flag()?,
            _ => return Err(Malformed),
        }
    }
    Ok(out)
}

fn source(value: &Value) -> Result<Source, Malformed> {
    let map = value
        .as_object()
        .filter(|m| m.len() == 7)
        .ok_or(Malformed)?;
    let text = |name: &str| {
        map.get(name)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or(Malformed)
    };
    Ok(Source {
        id: text("id")?,
        name: text("name")?,
        provider: text("provider")?,
        region: text("region")?,
        url: text("url")?,
        adapter: text("adapter")?,
        enabled: map
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or(Malformed)?,
        poll_interval: None,
        fetcher: None,
    })
}

struct Script {
    manager: Arc<AddressService>,
    db: Arc<db_rs::port::api::Database>,
    auth: Arc<Auth>,
    store: Option<BotStore<Shared>>,
    cache: Arc<CatalogCache>,
    now: jiff::Timestamp,
}

fn setup(
    case: &serde_json::Map<String, Value>,
    folder: &std::path::Path,
    now: jiff::Timestamp,
) -> Result<Script, Malformed> {
    let settings = settings(&case["settings"])?;
    let mut sources = indexmap::IndexMap::new();
    for item in case["sources"].as_array().ok_or(Malformed)? {
        let source = source(item)?;
        sources.insert(source.id.clone(), source);
    }
    let wall: db_rs::port::api::Clock = Arc::new(move || now);
    let path = folder.join("power.db");
    let db = db_rs::port::api::Database::open_with(&path, "dtek-kyiv", Arc::clone(&wall))
        .map_err(|_| Malformed)?;
    let db = Arc::new(db);
    let parent = Arc::new(Parent::new(Arc::clone(&db), sources, "dtek-kyiv"));
    let env = Env {
        clock: Arc::new(|| 1000.0),
        monotonic: Arc::new(|| 1000.0),
        now: Arc::clone(&wall),
        log: Arc::new(|_, _| {}),
        ..Env::default()
    };
    let integration_env = integration_db_rs::port::api::Env {
        clock: Arc::clone(&wall),
        log: Arc::new(|_, _| {}),
        ..integration_db_rs::port::api::Env::default()
    };
    let parts = Parts {
        clients: indexmap::IndexMap::new(),
        factory: Arc::new(NoClients),
        group_lookup: Arc::new(NoLookup),
        env,
        integration_env,
    };
    let manager = AddressService::new(parent, settings, parts).map_err(|_| Malformed)?;
    // `KyivGroupLookup(parent.db, settings)` of the original's constructor: its tables.
    db.transaction(|conn| {
        let lookup = group_lookup_rs::port::api::SCHEMA;
        for sql in [
            manual_group_override_rs::port::api::MANUAL_OVERRIDE_SCHEMA,
            lookup[0],
            lookup[1],
        ] {
            conn.execute(sql, []).map_err(|e| py_sqlite::error(&e))?;
        }
        Ok(())
    })
    .map_err(|_| Malformed)?;
    Ok(Script {
        manager,
        db,
        auth: Arc::default(),
        store: None,
        cache: Arc::default(),
        now,
    })
}

fn row_json(row: &Row) -> Value {
    let mut out = serde_json::Map::new();
    for (name, value) in &row.0 {
        if !out.contains_key(name) {
            out.insert(name.clone(), cell_json(value));
        }
    }
    Value::Object(out)
}

fn dict_json(dict: &Dict) -> Value {
    to_bridge(&PyValue::Dict(dict.clone()))
}

fn text(value: &Value) -> Result<&str, Malformed> {
    value.as_str().ok_or(Malformed)
}

fn py(value: &Value) -> Result<PyValue, Malformed> {
    from_bridge(value).map_err(|_| Malformed)
}

/// `[sql, params]` statements in one transaction; the rows of each.
fn exec(
    db: &db_rs::port::api::Database,
    statements: &Value,
) -> Result<Result<Value, PyError>, Malformed> {
    let mut parsed = Vec::new();
    for item in statements.as_array().ok_or(Malformed)? {
        let [sql, params] = item.as_array().map(Vec::as_slice).ok_or(Malformed)? else {
            return Err(Malformed);
        };
        let params = params
            .as_array()
            .ok_or(Malformed)?
            .iter()
            .map(sql_value)
            .collect::<Result<Vec<_>, _>>()?;
        parsed.push((text(sql)?.to_string(), params));
    }
    Ok(db.transaction(|conn| {
        let mut out = Vec::new();
        for (sql, params) in &parsed {
            let error = |e| py_sqlite::error(&e);
            let mut statement = conn.prepare(sql).map_err(error)?;
            let names: Vec<String> = statement
                .column_names()
                .iter()
                .map(|n| n.to_string())
                .collect();
            let mut rows = statement
                .query(rusqlite::params_from_iter(params))
                .map_err(error)?;
            let mut found = Vec::new();
            while let Some(row) = rows.next().map_err(error)? {
                let mut cells = Vec::new();
                for (i, name) in names.iter().enumerate() {
                    cells.push((name.clone(), row.get::<_, Cell>(i).map_err(error)?));
                }
                found.push(row_json(&Row(cells)));
            }
            out.push(Value::Array(found));
        }
        Ok(Value::Array(out))
    }))
}

fn dump(
    db: &db_rs::port::api::Database,
    tables: &Value,
) -> Result<Result<Value, PyError>, Malformed> {
    let mut queries = Vec::new();
    for table in tables.as_array().ok_or(Malformed)? {
        let table = text(table)?;
        if table.is_empty() || !table.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
            return Err(Malformed);
        }
        let order = if table == "integration_telegram_interests" {
            "client_id,subscription_id"
        } else {
            "rowid"
        };
        queries.push((
            table.to_string(),
            format!("SELECT * FROM {table} ORDER BY {order}"),
        ));
    }
    let statements: Vec<Value> = queries.iter().map(|(_, q)| json!([q, []])).collect();
    Ok(exec(db, &Value::Array(statements))?.map(|rows| {
        let rows = rows.as_array().cloned().unwrap_or_default();
        Value::Object(queries.into_iter().map(|(t, _)| t).zip(rows).collect())
    }))
}

fn body(value: &Value) -> Result<NewSubscription, Malformed> {
    let map = value
        .as_object()
        .filter(|m| m.len() == 6)
        .ok_or(Malformed)?;
    let text = |name: &str| {
        map.get(name)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or(Malformed)
    };
    Ok(NewSubscription {
        source_id: text("source_id")?,
        settlement: text("settlement")?,
        street: text("street")?,
        building: text("building")?,
        label: text("label")?,
        enabled: map
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or(Malformed)?,
    })
}

type Outcome = Result<Value, BotError>;

impl Script {
    fn store(&self) -> Result<&BotStore<Shared>, Malformed> {
        self.store.as_ref().ok_or(Malformed)
    }

    /// A step that reads in `context(client, token, scope, write=..., schedules=...)`.
    fn within(
        &self,
        args: &[Value],
        scope: &str,
        write: bool,
        body: impl FnOnce(&BotStore<Shared>, &Connection, &api::Sources) -> Outcome,
    ) -> Result<Outcome, Malformed> {
        let store = self.store()?;
        let (client, token) = (text(&args[0])?, text(&args[1])?);
        Ok(
            store.context(client, token, scope, write, false, |conn, sources| {
                body(store, conn, sources)
            }),
        )
    }

    fn step(&mut self, op: &str, args: &[Value]) -> Result<Outcome, Malformed> {
        let arity = |n: usize| {
            if args.len() == n {
                Ok(())
            } else {
                Err(Malformed)
            }
        };
        match op {
            "exec" => {
                arity(1)?;
                Ok(exec(&self.db, &args[0])?.map_err(BotError::Py))
            }
            "dump" => {
                arity(1)?;
                Ok(dump(&self.db, &args[0])?.map_err(BotError::Py))
            }
            "store" => {
                arity(0)?;
                let env = notifications_rs::port::api::Env {
                    clock: Arc::new({
                        let secs = self.now.as_microsecond() as f64 / 1e6;
                        move || secs
                    }),
                    utcnow: {
                        let now = self.now;
                        Arc::new(move || now)
                    },
                    tokens: Arc::new(|_| {
                        Err(PyError::new("AssertionError", "no tokens in this harness"))
                    }),
                };
                let auth = Shared(Arc::clone(&self.auth));
                match BotStore::new(
                    Arc::clone(&self.manager),
                    auth,
                    env,
                    Arc::clone(&self.cache),
                ) {
                    Ok(store) => {
                        self.store = Some(store);
                        Ok(Ok(Value::Null))
                    }
                    Err(e) => Ok(Err(BotError::Py(e))),
                }
            }
            "context" => {
                arity(5)?;
                let store = self.store()?;
                let (scope, write) = (text(&args[2])?, args[3].as_bool().ok_or(Malformed)?);
                let schedules = args[4].as_bool().ok_or(Malformed)?;
                let (client, token) = (text(&args[0])?, text(&args[1])?);
                Ok(
                    store.context(client, token, scope, write, schedules, |_, sources| {
                        Ok(Value::from(sources.iter().cloned().collect::<Vec<_>>()))
                    }),
                )
            }
            "user" => {
                arity(3)?;
                let telegram_id = py(&args[2])?;
                self.within(args, "users:read", false, |store, conn, _| {
                    let user = store.user(conn, &telegram_id)?;
                    Ok(dict_json(&BotStore::<Shared>::public_user(&user)?))
                })
            }
            "link" | "view" => {
                arity(4)?;
                let (telegram_id, link) = (py(&args[2])?, py(&args[3])?);
                self.within(args, "users:read", false, |store, conn, sources| {
                    let user = store.user(conn, &telegram_id)?;
                    let row = store.link(conn, &user, &link, sources)?;
                    if op == "link" {
                        return Ok(row_json(&row));
                    }
                    Ok(dict_json(&store.view(
                        conn,
                        &user,
                        &row,
                        &mut Catalogs::new(),
                    )?))
                })
            }
            "list" => {
                arity(5)?;
                let telegram_id = py(&args[2])?;
                let offset = args[3].as_u64().ok_or(Malformed)? as usize;
                let limit = args[4].as_u64().ok_or(Malformed)? as usize;
                self.within(args, "users:read", false, |store, conn, sources| {
                    let user = store.user(conn, &telegram_id)?;
                    let id = user.get("id").cloned().unwrap_or(PyValue::Null);
                    let links: Vec<_> = client_db_rs::port::api::ClientStore::links_in(conn, &id)?
                        .into_iter()
                        .filter(|link| matches!(link.get("source_id"), Some(PyValue::Str(s)) if sources.contains(s)))
                        .collect();
                    let mut catalogs = Catalogs::new();
                    let mut views = Vec::new();
                    for link in links.iter().skip(offset).take(limit) {
                        let link_id = link.get("id").cloned().unwrap_or(PyValue::Null);
                        let row = store.link(conn, &user, &link_id, sources)?;
                        views.push(dict_json(&store.view(conn, &user, &row, &mut catalogs)?));
                    }
                    let next = (offset + limit < links.len()).then_some(offset + limit);
                    Ok(json!({
                        "user": dict_json(&BotStore::<Shared>::public_user(&user)?),
                        "subscriptions": views,
                        "total": links.len(),
                        "next_offset": next,
                    }))
                })
            }
            "create" => {
                arity(4)?;
                let (telegram_id, body) = (py(&args[2])?, body(&args[3])?);
                self.within(args, "users:write", true, |store, conn, sources| {
                    let user = store.user(conn, &telegram_id)?;
                    let (status, result) = store.create(conn, &user, &body, sources)?;
                    Ok(json!([status, dict_json(&result)]))
                })
            }
            "read_catalog" => {
                arity(1)?;
                let source = self
                    .manager
                    .parent
                    .sources()
                    .get(text(&args[0])?)
                    .cloned()
                    .ok_or(Malformed)?;
                let cache = Arc::clone(&self.cache);
                let read = self
                    .db
                    .snapshot_read(|conn| api::read_catalog(&cache, conn, &source));
                Ok(read
                    .map(|c| c.map_or(Value::Null, |c| catalog_json(&c)))
                    .map_err(BotError::Py))
            }
            "cache" => {
                arity(0)?;
                let keys = self
                    .cache
                    .keys()
                    .into_iter()
                    .map(|((id, kyiv), revision, hash)| {
                        json!([
                            id,
                            kyiv,
                            cell_json(&revision.to_value_cell()),
                            cell_json(&hash.to_value_cell())
                        ])
                    });
                Ok(Ok(Value::Array(keys.collect())))
            }
            "compat" => {
                arity(3)?;
                let key = args[0]
                    .as_array()
                    .filter(|k| k.len() == 4)
                    .ok_or(Malformed)?;
                let key = [
                    sql_value(&key[0])?,
                    sql_value(&key[1])?,
                    sql_value(&key[2])?,
                    sql_value(&key[3])?,
                ];
                let (projection, snapshot) = (compat::row(&args[1])?, compat::row(&args[2])?);
                let read = self.db.snapshot_read(|conn| {
                    api::telegram_compat(conn, &key, projection.as_ref(), snapshot.as_ref())
                });
                Ok(read.map(|c| to_bridge(&c.to_py())).map_err(BotError::Py))
            }
            "guard_admin" => {
                arity(1)?;
                let flags = match &args[0] {
                    Value::Null => None,
                    Value::Array(items) if items.len() == 3 => {
                        Some(items.iter().map(sql_value).collect::<Result<Vec<_>, _>>()?)
                    }
                    _ => return Err(Malformed),
                };
                let flags = flags.as_ref().map(|f| [&f[0], &f[1], &f[2]]);
                Ok(BotStore::<Shared>::guard_admin(flags).map(|()| Value::Null))
            }
            "errors" => {
                arity(2)?;
                let wanted = text(&args[0])?;
                let class = *ERROR_CLASSES
                    .iter()
                    .find(|c| **c == wanted)
                    .ok_or(Malformed)?;
                let message = text(&args[1])?;
                let message = if class == "KeyError" {
                    py_text::repr(message)
                } else {
                    message.to_string()
                };
                Ok(Err(api::bot_errors(BotError::Py(PyError::new(
                    class, message,
                )))))
            }
            _ => Err(Malformed),
        }
    }
}

/// The classes an `errors` step may raise (the twin's table).
const ERROR_CLASSES: [&str; 13] = [
    "KeyError",
    "ValueError",
    "PermissionError",
    "TypeError",
    "RuntimeError",
    "IndexError",
    "ClientDisabled",
    "AddressLimitReached",
    "UnknownBuilding",
    "CursorExpired",
    "GroupLookupError",
    "UndecodableValue",
    "OperationalError",
];

trait ToValueCell {
    fn to_value_cell(&self) -> Cell;
}

impl ToValueCell for py_sqlite_rows::Cell {
    fn to_value_cell(&self) -> Cell {
        match self {
            py_sqlite_rows::Cell::Null => Cell::Null,
            py_sqlite_rows::Cell::Int(i) => Cell::Integer(*i),
            py_sqlite_rows::Cell::Real(x) => Cell::Real(*x),
            py_sqlite_rows::Cell::Text(t) => Cell::Text(t.clone()),
            py_sqlite_rows::Cell::Blob(b) => Cell::Blob(b.clone()),
        }
    }
}

fn outcome_json(outcome: Outcome) -> Value {
    match outcome {
        Ok(value) => json!({ "ok": value }),
        Err(BotError::Py(e)) => json!({ "error": error_text(&e) }),
        Err(http) => json!({ "error": http.to_string() }),
    }
}

fn run_in(case: &Value, now: jiff::Timestamp, folder: &std::path::Path) -> Result<Value, String> {
    let malformed_case = || "TypeError: malformed case".to_string();
    let map = case.as_object().ok_or_else(malformed_case)?;
    let expected = ["settings", "sources", "steps"];
    if map.len() != 3 || !expected.iter().all(|k| map.contains_key(*k)) {
        return Err(malformed_case());
    }
    let steps = map["steps"].as_array().ok_or_else(malformed_case)?;
    let mut script = setup(map, folder, now).map_err(|_| malformed_case())?;
    let mut results = Vec::new();
    for (n, step) in steps.iter().enumerate() {
        let malformed = || format!("TypeError: malformed step {n}");
        let items = step
            .as_array()
            .filter(|s| !s.is_empty())
            .ok_or_else(malformed)?;
        let op = items[0].as_str().ok_or_else(malformed)?;
        let outcome = script.step(op, &items[1..]).map_err(|_| malformed())?;
        results.push(outcome_json(outcome));
    }
    let calls = script
        .auth
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    script.db.close();
    Ok(json!({ "steps": results, "calls": calls }))
}

/// The harness export `script(case)` in a fresh temporary folder.
pub fn run(case: &Value, now: jiff::Timestamp) -> Result<Value, String> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let folder = std::env::temp_dir().join(format!("bot-store-script-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&folder).map_err(|e| format!("OSError: {e}"))?;
    let result = run_in(case, now, &folder);
    let _ = std::fs::remove_dir_all(&folder);
    let shown = folder.display().to_string();
    result
        .map(|v| scrub(v, &shown))
        .map_err(|e| e.replace(&shown, "<tmp>"))
}

fn scrub(value: Value, folder: &str) -> Value {
    match value {
        Value::String(s) => Value::String(s.replace(folder, "<tmp>")),
        Value::Array(items) => Value::Array(items.into_iter().map(|v| scrub(v, folder)).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, scrub(v, folder)))
                .collect(),
        ),
        other => other,
    }
}
