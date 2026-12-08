//! The Rust API of the Telegram bot routes, `create_bot_router` of app/bot_api.py:324-552, and of
//! the bootstrap routes, `create_bootstrap_router` of app/subscription_bootstrap.py:196-248, over
//! bot-store-rs's [`BotStore`] (with its catalogue cache), subscription-bootstrap-rs's
//! [`SubscriptionBootstrap`], telegram-changes-rs's long poll and address-service-rs's
//! [`AddressService`], after FastAPI has validated the request and solved `identity`
//! (`auth.require`; rust/app's core mode does both with request-models and fastapi-compat, routes
//! plan slice R7).
//!
//! An endpoint gives what the route returns ([`Written`]: a value FastAPI writes with
//! `jsonable_encoder` at the route's status, app/fast_json.py's `json_response` built in the `def`
//! endpoint, or a `JSONResponse` the endpoint rendered itself), an `HTTPException` it raises
//! ([`Refusal::Http`]; `bot_errors` turns the store's exceptions into 404, 403, 409 and 422 with a
//! `{"code": ...}` detail), or the exception line of an error the route does not catch
//! ([`Refusal::Unhandled`], main.py's 500).

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use address_service_rs::port::api::{AddressService, reference_settings};
use address_state_view_rs::port::api::expired_check;
use blocking_pool::BlockingPool;
use bot_store_rs::port::api::{
    self as bot, BotError, BotStore, CatalogCache, CreateStep, Dict, NewSubscription, Row, Sources,
    cell, fetch_one, truthy,
};
use change_signal_rs::port::api::ChangeSignal;
use client_db_rs::port::api::{ClientStore, reconcile};
use db_rs::port::api::{Database, iso, unpack_json};
use fastapi_compat::json::{ASYNC_LEVELS, SYNC_LEVELS, render_within};
use notifications_rs::port::api::{Env, NotificationStore, Record};
use py_datetime::{Aware, Zone};
use py_sqlite_rows::Cell;
use py_value::{PyError, PyInt, PyValue};
use request_models::bot_api::{BotProfile, BotSubscriptionCreate, BotSubscriptionUpdate};
use rusqlite::Connection;
use rusqlite::types::{Value, ValueRef};
use subscription_bootstrap_rs::port::api::{BootstrapRequest, SubscriptionBootstrap};
use subscription_import_rs::port::api::SubscriptionImporter;
use telegram_changes_rs::port::api::{
    ChangePage, ChangeStore, Disconnect, missing_interests, record_interests, wait_for_changes,
};

/// `LIVE_BUILDINGS_WAIT` (seconds): the picker's and the house state's wait for the provider.
pub use bot_store_rs::port::api::LIVE_BUILDINGS_WAIT;

/// What an endpoint raises.
#[derive(Clone, Debug, PartialEq)]
pub enum Refusal {
    /// `HTTPException(status, detail, headers=...)`; the detail is a dict or a str.
    Http {
        status: u16,
        detail: PyValue,
        headers: Vec<(String, String)>,
    },
    /// An exception the route does not catch: `Class: message`.
    Unhandled(String),
}

/// What an endpoint returns.
#[derive(Clone, Debug, PartialEq)]
pub enum Written {
    /// A value FastAPI writes (`jsonable_encoder`, then `JSONResponse`) at the route's status.
    Value(u16, PyValue),
    /// app/fast_json.py's `json_response(content)` built in the `def` endpoint after its reads:
    /// rendered with a worker thread's recursion budget, a failure being main.py's 500.
    Json(PyValue),
    /// A `JSONResponse(content, status_code=...)` the endpoint rendered itself.
    Rendered(u16, Vec<u8>),
}

/// What an endpoint gives back.
pub type Answer = Result<Written, Refusal>;

/// The scopes of the routes' `identity` dependencies.
pub const READ: &str = "users:read";
pub const WRITE: &str = "users:write";
pub const CATALOG: &str = "catalog:read";
pub const STATES: &str = "states:read";

const SNAPSHOT_META_SQL: &str =
    "SELECT id,fetched_at,source_update FROM snapshots WHERE source_id=? ORDER BY id DESC LIMIT 1";
const SNAPSHOT_BODIES_SQL: &str =
    "SELECT preset_json,fact_json,messages_json FROM snapshots WHERE id=?";
const SUCCESSFUL_SQL: &str = "SELECT finished_at FROM poll_runs WHERE source_id=? AND ok=1
                AND finished_at IS NOT NULL ORDER BY id DESC LIMIT 1";
const RECENT_SQL: &str = "SELECT ok,error FROM poll_runs WHERE source_id=? AND finished_at IS NOT NULL ORDER BY id DESC LIMIT 1";
const USER_ID_SQL: &str = "SELECT id FROM client_users WHERE telegram_id=?";
const INSERT_USER_SQL: &str = "INSERT INTO client_users
                    (telegram_id,first_name,last_name,username,language_code,created_at,updated_at,last_login_at)
                    VALUES (?,?,?,?,?,?,?,'')";
const BUILDINGS_SQL: &str =
    "SELECT building FROM integration_addresses WHERE source_id=? AND settlement=? AND street=?
                    AND state_json IS NOT NULL ORDER BY building";
const DELETE_SQL: &str = "DELETE FROM client_subscriptions WHERE id=? AND user_id=?";
/// The warning of the `catalog/buildings` live branch (`power.bot_api`), formatted in one pass
/// as logging's `%s` does: a `{}` in a name is kept as it is.
pub fn live_warning(source_id: &str, settlement: &str, street: &str, class: &str) -> String {
    format!(
        "Перелік будинків {source_id}, {settlement}, {street} від постачальника недоступний: {class}"
    )
}

fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_string())
}

fn int(value: i64) -> PyValue {
    PyValue::Int(PyInt::Small(value))
}

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn code(code: &str) -> PyValue {
    dict([("code", s(code))])
}

fn line(e: &PyError) -> String {
    format!("{}: {}", e.class, e.message)
}

/// The answer of an exception raised inside `with bot_errors()`.
pub fn fail(error: BotError) -> Refusal {
    match bot::bot_errors(error) {
        BotError::Http { status, code: name } => Refusal::Http {
            status,
            detail: code(name),
            headers: Vec::new(),
        },
        BotError::Py(e) => Refusal::Unhandled(line(&e)),
    }
}

fn unhandled(e: PyError) -> Refusal {
    Refusal::Unhandled(line(&e))
}

fn sql(e: rusqlite::Error) -> PyError {
    db_rs::port::api::sqlite_error(e)
}

/// `self.auth.authorize_mutation`: service_auth's static method.
#[derive(Clone, Copy, Debug, Default)]
pub struct Mutations;

impl subscription_import_rs::port::api::Authorize for Mutations {
    fn authorize_mutation(
        &self,
        conn: &Connection,
        client: &str,
        token: &str,
        scope: &str,
    ) -> Result<(), PyError> {
        service_auth_rs::port::api::authorize_mutation(conn, client, token, scope)
    }
}

/// The bot store of the routes.
pub type Store = BotStore<Mutations>;

/// `shared_store(manager, auth)` (`lru_cache(maxsize=1)`): the router's one bot store, made by
/// the first request that solves `get_store` (a failed construction is not kept).
#[derive(Default)]
pub struct Shared(Mutex<Option<Arc<Store>>>);

impl Shared {
    /// The store, made on first use as `BotStore(manager, auth)` makes it (the client store's
    /// schemas and the interest table) with the module's catalogue cache.
    pub fn get(&self, manager: &Arc<AddressService>, env: Env) -> Result<Arc<Store>, Refusal> {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(store) = &*slot {
            return Ok(Arc::clone(store));
        }
        let made = BotStore::new(Arc::clone(manager), Mutations, env, CatalogCache::global());
        let store = Arc::new(made.map_err(unhandled)?);
        *slot = Some(Arc::clone(&store));
        Ok(store)
    }
}

/// Who calls: the principal's id, the request's bearer token (`bearer_token(request) or ""`),
/// and whether `X-Telegram-Change-Interests` is `1` (`requested_interests`).
#[derive(Clone, PartialEq, Eq)]
pub struct Caller {
    pub client: String,
    pub token: String,
    pub interests: bool,
}

impl std::fmt::Debug for Caller {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Caller")
            .field("client", &self.client)
            .field("token", &"[REDACTED]")
            .field("interests", &self.interests)
            .finish()
    }
}

impl Caller {
    /// `principal["id"]` of `auth.require`'s record.
    pub fn of(principal: &Record, token: &str, interests: bool) -> Result<Caller, Refusal> {
        match principal.get("id") {
            Some(PyValue::Str(id)) => Ok(Caller {
                client: id.clone(),
                token: token.to_string(),
                interests,
            }),
            Some(other) => Err(Refusal::Unhandled(format!(
                "TypeError: the principal's id is a {}",
                other.type_name()
            ))),
            None => Err(Refusal::Unhandled("KeyError: 'id'".into())),
        }
    }
}

fn account_id(user: &Record) -> Result<i64, PyError> {
    match user.get("id") {
        Some(PyValue::Int(PyInt::Small(id))) => Ok(*id),
        _ => Err(PyError::new("KeyError", "'id'")),
    }
}

/// `requested_interests(request, conn, principal, ids)`.
fn requested(conn: &Connection, caller: &Caller, ids: &[i64]) -> Result<Vec<i64>, PyError> {
    match caller.interests {
        true => missing_interests(conn, &caller.client, ids),
        false => Ok(Vec::new()),
    }
}

/// `remember_read(store, request, principal, user_id, ids)`: the missing interests recorded in
/// a write transaction of their own, after the read.
fn remember(store: &Store, caller: &Caller, user: i64, ids: &[i64]) -> Result<(), Refusal> {
    if ids.is_empty() {
        return Ok(());
    }
    let (client, token) = (&caller.client, &caller.token);
    store
        .context(client, token, READ, true, false, |conn, _| {
            Ok(record_interests(conn, client, user, ids)?)
        })
        .map_err(fail)
}

/// `GET /telegram/bot`: the bot's id (the numeric prefix of the first configured token) and
/// name.
pub fn bot_metadata(store: &Store, caller: &Caller) -> Answer {
    let found = store.context(&caller.client, &caller.token, READ, false, false, |_, _| {
        let settings = store.manager.settings();
        let token =
            telegram_auth_rs::port::api::primary_bot_token([settings.telegram_bot_token.as_str()]);
        let bot_id = match token.split_once(':') {
            Some((prefix, _))
                if !prefix.is_empty() && prefix.bytes().all(|b| b.is_ascii_digit()) =>
            {
                // `int(prefix)`: past 4300 digits CPython raises ValueError.
                if prefix.len() > 4300 {
                    let message = "Exceeds the limit (4300 digits) for integer string conversion";
                    return Err(PyError::new("ValueError", message).into());
                }
                let digits = prefix.trim_start_matches('0');
                match digits.parse::<i64>() {
                    Ok(id) if digits.len() <= 16 && 0 < id && id < 1 << 52 => int(id),
                    _ => PyValue::Null,
                }
            }
            _ => PyValue::Null,
        };
        let username = s(&settings.telegram_bot_username);
        Ok(dict([
            ("bot_id", bot_id),
            ("username", username),
            ("shared_subscriptions", PyValue::Bool(true)),
        ]))
    });
    found.map(|value| Written::Value(200, value)).map_err(fail)
}

fn public(user: &Record) -> Result<PyValue, PyError> {
    Ok(PyValue::Dict(Store::public_user(user)?))
}

/// `GET /telegram/users/{telegram_id}`.
pub fn get_user(store: &Store, caller: &Caller, telegram_id: i64) -> Answer {
    let found = store.context(
        &caller.client,
        &caller.token,
        READ,
        false,
        false,
        |conn, _| {
            let user = store.user(conn, &int(telegram_id))?;
            Ok(dict([("user", public(&user)?)]))
        },
    );
    found.map(|value| Written::Value(200, value)).map_err(fail)
}

/// `name=?` for each field of `updates` (`model_dump(exclude_unset=True)`), with their values.
fn assignments(updates: &PyValue) -> (String, Vec<Value>) {
    let PyValue::Dict(map) = updates else {
        return (String::new(), Vec::new());
    };
    let names: Vec<String> = map.keys().map(|name| format!("{name}=?")).collect();
    let values = map.values().map(|value| match value {
        PyValue::Str(text) => Value::Text(text.clone()),
        PyValue::Bool(flag) => Value::Integer(i64::from(*flag)),
        PyValue::Int(n) => Value::Integer(n.saturating_i64()),
        _ => Value::Null,
    });
    (names.join(","), values.collect())
}

/// `PUT /telegram/users/{telegram_id}`: a new account with the profile, or the fields the body
/// sets written over an active account.
pub fn upsert_user(store: &Store, caller: &Caller, telegram_id: i64, body: &BotProfile) -> Answer {
    let found = store.context(
        &caller.client,
        &caller.token,
        WRITE,
        true,
        false,
        |conn, _| {
            let id = [Value::Integer(telegram_id)];
            let row = fetch_one(conn, USER_ID_SQL, &id)?;
            let at = iso(store.manager.now());
            match row {
                None => {
                    let mut values = vec![Value::Integer(telegram_id)];
                    let all = pydantic_compat::Model::dump(body).all();
                    values.extend(assignments(&all).1);
                    values.extend([Value::Text(at.clone()), Value::Text(at)]);
                    let params = rusqlite::params_from_iter(&values);
                    conn.execute(INSERT_USER_SQL, params).map_err(sql)?;
                }
                Some(_) => {
                    let user = store.user(conn, &int(telegram_id))?;
                    let updates = pydantic_compat::Model::dump(body).exclude_unset();
                    let (names, mut values) = assignments(&updates);
                    if !values.is_empty() {
                        let query =
                            format!("UPDATE client_users SET {names},updated_at=? WHERE id=?");
                        values.extend([Value::Text(at), Value::Integer(account_id(&user)?)]);
                        let params = rusqlite::params_from_iter(&values);
                        conn.execute(&query, params).map_err(sql)?;
                    }
                }
            }
            let user = store.user(conn, &int(telegram_id))?;
            Ok(dict([("user", public(&user)?)]))
        },
    );
    found.map(|value| Written::Value(200, value)).map_err(fail)
}

/// `GET /telegram/users/{telegram_id}/subscriptions`: one page of the account's links to sources
/// the integration may use, with their views; the interests of the page's links recorded after
/// the read when the request asks for them.
pub fn subscriptions(
    store: &Store,
    caller: &Caller,
    telegram_id: i64,
    limit: i64,
    offset: i64,
) -> Answer {
    let (client, token) = (&caller.client, &caller.token);
    let read = store.context(client, token, READ, false, false, |conn, sources| {
        let user = store.user(conn, &int(telegram_id))?;
        let user_id = account_id(&user)?;
        let links = ClientStore::links_in(conn, &int(user_id))?;
        let links: Vec<Record> = links
            .into_iter()
            .filter(|link| matches!(link.get("source_id"), Some(PyValue::Str(id)) if sources.contains(id)))
            .collect();
        let total = links.len() as i128;
        let end = (i128::from(offset) + i128::from(limit)).min(total);
        let start = i128::from(offset).min(total);
        let page = &links[start as usize..end.max(start) as usize];
        let mut catalogs = bot::Catalogs::new();
        let (mut views, mut ids) = (Vec::new(), Vec::new());
        for link in page {
            let id = link.get("id").cloned().unwrap_or(PyValue::Null);
            let row = store.link(conn, &user, &id, sources)?;
            views.push(PyValue::Dict(store.view(conn, &user, &row, &mut catalogs)?));
            if let PyValue::Int(PyInt::Small(id)) = id {
                ids.push(id);
            }
        }
        let next = i128::from(offset) + i128::from(limit);
        let next = match next < total {
            true => int(next as i64),
            false => PyValue::Null,
        };
        let result = dict([
            ("user", public(&user)?),
            ("subscriptions", PyValue::List(views)),
            ("total", int(total as i64)),
            ("next_offset", next),
        ]);
        let missing = requested(conn, caller, &ids)?;
        Ok((result, user_id, missing))
    });
    let (result, user, missing) = read.map_err(fail)?;
    remember(store, caller, user, &missing)?;
    Ok(Written::Json(result))
}

/// `GET /telegram/users/{telegram_id}/subscriptions/{subscription_id}`.
pub fn subscription(
    store: &Store,
    caller: &Caller,
    telegram_id: i64,
    subscription_id: i64,
) -> Answer {
    let (client, token) = (&caller.client, &caller.token);
    let read = store.context(client, token, READ, false, false, |conn, sources| {
        let user = store.user(conn, &int(telegram_id))?;
        let row = store.link(conn, &user, &int(subscription_id), sources)?;
        let result = store.view(conn, &user, &row, &mut bot::Catalogs::new())?;
        let missing = requested(conn, caller, &[subscription_id])?;
        Ok((PyValue::Dict(result), account_id(&user)?, missing))
    });
    let (result, user, missing) = read.map_err(fail)?;
    remember(store, caller, user, &missing)?;
    Ok(Written::Json(result))
}

enum CreateSavedOutcome {
    Done(Written),
    NeedsLive(Dict),
}

enum CommitLiveOutcome {
    Done(Written),
    Persist { physical_id: i64, personal_id: i64 },
}

fn create_saved_step(
    store: &Store,
    caller: &Caller,
    telegram_id: i64,
    body: &BotSubscriptionCreate,
    defer_unprojected: bool,
) -> Result<CreateSavedOutcome, Refusal> {
    let (client, token) = (&caller.client, &caller.token);
    let found = store.context(client, token, WRITE, true, false, |conn, sources| {
        let user = store.user(conn, &int(telegram_id))?;
        let new = NewSubscription {
            source_id: body.source_id.clone(),
            settlement: body.settlement.clone(),
            street: body.street.clone(),
            building: body.building.clone(),
            label: body.label.clone(),
            enabled: body.enabled,
        };
        match store.create_step(conn, &user, &new, sources, defer_unprojected, false)? {
            CreateStep::NeedsLive(pending) => Ok(CreateSavedOutcome::NeedsLive(pending)),
            CreateStep::Done(status, result) => {
                if status == 201 {
                    let id = match result.get("id") {
                        Some(PyValue::Int(PyInt::Small(id))) => vec![*id],
                        _ => Vec::new(),
                    };
                    let ids = requested(conn, caller, &id)?;
                    record_interests(conn, client, account_id(&user)?, &ids)?;
                }
                let rendered = render_within(&PyValue::Dict(result), SYNC_LEVELS);
                let rendered = rendered.map_err(|e| PyError::new(e.class(), e.message()))?;
                Ok(CreateSavedOutcome::Done(Written::Rendered(
                    status, rendered,
                )))
            }
            CreateStep::NeedsPersist { .. } => Err(PyError::new(
                "RuntimeError",
                "unexpected persist step without live confirmation",
            )
            .into()),
        }
    });
    found.map_err(fail)
}

fn commit_live_step(
    store: &Store,
    caller: &Caller,
    telegram_id: i64,
    body: &BotSubscriptionCreate,
) -> Result<CommitLiveOutcome, Refusal> {
    let (client, token) = (&caller.client, &caller.token);
    let found = store.context(client, token, WRITE, true, false, |conn, sources| {
        let user = store.user(conn, &int(telegram_id))?;
        let new = NewSubscription {
            source_id: body.source_id.clone(),
            settlement: body.settlement.clone(),
            street: body.street.clone(),
            building: body.building.clone(),
            label: body.label.clone(),
            enabled: body.enabled,
        };
        match store.create_step(conn, &user, &new, sources, false, true)? {
            CreateStep::NeedsPersist {
                physical_id,
                personal_id,
            } => {
                let ids = requested(conn, caller, &[personal_id])?;
                record_interests(conn, client, account_id(&user)?, &ids)?;
                Ok(CommitLiveOutcome::Persist {
                    physical_id,
                    personal_id,
                })
            }
            CreateStep::Done(status, result) => {
                if status == 201 {
                    let id = match result.get("id") {
                        Some(PyValue::Int(PyInt::Small(id))) => vec![*id],
                        _ => Vec::new(),
                    };
                    let ids = requested(conn, caller, &id)?;
                    record_interests(conn, client, account_id(&user)?, &ids)?;
                }
                let rendered = render_within(&PyValue::Dict(result), SYNC_LEVELS);
                let rendered = rendered.map_err(|e| PyError::new(e.class(), e.message()))?;
                Ok(CommitLiveOutcome::Done(Written::Rendered(status, rendered)))
            }
            CreateStep::NeedsLive(pending) => {
                let rendered = render_within(&PyValue::Dict(pending), SYNC_LEVELS);
                let rendered = rendered.map_err(|e| PyError::new(e.class(), e.message()))?;
                Ok(CommitLiveOutcome::Done(Written::Rendered(202, rendered)))
            }
        }
    });
    found.map_err(fail)
}

fn read_created_step(store: &Store, caller: &Caller, telegram_id: i64, personal_id: i64) -> Answer {
    let (client, token) = (&caller.client, &caller.token);
    let found = store.context(client, token, WRITE, false, false, |conn, sources| {
        let user = store.user(conn, &int(telegram_id))?;
        let row = store.link(conn, &user, &int(personal_id), sources)?;
        let result = store.view(conn, &user, &row, &mut bot::Catalogs::new())?;
        let rendered = render_within(&PyValue::Dict(result), SYNC_LEVELS);
        let rendered = rendered.map_err(|e| PyError::new(e.class(), e.message()))?;
        Ok(Written::Rendered(201, rendered))
    });
    found.map_err(fail)
}

/// `POST /telegram/users/{telegram_id}/subscriptions`: `BotStore.create`; a new link's interest
/// recorded in the same transaction, and the `JSONResponse` rendered inside it (a `ValueError`
/// of the rendering is `bot_errors`' 422). Under `address_subscriptions_only`, unprojected
/// buildings are validated live through `AddressService::discover_building_for_subscription`
/// without holding a SQLite transaction across `.await`, then persisted for that single house.
pub async fn create_subscription(
    store: &Arc<Store>,
    pool: &BlockingPool,
    caller: &Caller,
    telegram_id: i64,
    body: &BotSubscriptionCreate,
    wait: Duration,
    warn: impl Fn(String),
) -> Answer {
    let subscriptions_only = store.manager.settings().address_subscriptions_only;
    let job = {
        let (store, caller, body) = (Arc::clone(store), caller.clone(), body.clone());
        move || create_saved_step(&store, &caller, telegram_id, &body, subscriptions_only)
    };
    let pending = match pool
        .run(job)
        .await
        .map_err(|e| Refusal::Unhandled(format!("RuntimeError: {e}")))??
    {
        CreateSavedOutcome::Done(written) => return Ok(written),
        CreateSavedOutcome::NeedsLive(pending) => pending,
    };

    let state_query = BuildingStateQuery {
        source_id: body.source_id.clone(),
        settlement: body.settlement.clone(),
        street: body.street.clone(),
        building: body.building.clone(),
    };
    let found = store.manager.discover_building_for_subscription(
        &body.source_id,
        &body.settlement,
        &body.street,
        &body.building,
    );
    let discovered = match tokio::time::timeout(wait, found).await {
        Err(_) => return rendered(202, &PyValue::Dict(pending)),
        Ok(Err(e)) => {
            warn(state_warning(&state_query, e.class));
            return Err(Refusal::Http {
                status: 503,
                detail: code("provider_unavailable"),
                headers: vec![("Retry-After".into(), "30".into())],
            });
        }
        Ok(Ok(None)) => {
            return Err(Refusal::Http {
                status: 404,
                detail: code("building_not_found"),
                headers: Vec::new(),
            });
        }
        Ok(Ok(Some(record))) => record,
    };

    let commit_job = {
        let (store, caller, body) = (Arc::clone(store), caller.clone(), body.clone());
        move || commit_live_step(&store, &caller, telegram_id, &body)
    };
    let (physical_id, personal_id) = match pool
        .run(commit_job)
        .await
        .map_err(|e| Refusal::Unhandled(format!("RuntimeError: {e}")))??
    {
        CommitLiveOutcome::Done(written) => return Ok(written),
        CommitLiveOutcome::Persist {
            physical_id,
            personal_id,
        } => (physical_id, personal_id),
    };

    if let Err(e) = store
        .manager
        .persist_discovered_subscription(&body.source_id, physical_id, &discovered)
        .await
    {
        warn(state_warning(&state_query, e.class));
    }

    let read_job = {
        let (store, caller) = (Arc::clone(store), caller.clone());
        move || read_created_step(&store, &caller, telegram_id, personal_id)
    };
    pool.run(read_job)
        .await
        .map_err(|e| Refusal::Unhandled(format!("RuntimeError: {e}")))?
}

/// `PATCH /telegram/users/{telegram_id}/subscriptions/{subscription_id}`: the label or the
/// state of the account's link (409 when enabling an address an administrator paused).
pub fn update_subscription(
    store: &Store,
    caller: &Caller,
    telegram_id: i64,
    subscription_id: i64,
    body: &BotSubscriptionUpdate,
) -> Answer {
    let (client, token) = (&caller.client, &caller.token);
    let found = store.context(client, token, WRITE, true, false, |conn, sources| {
        let user = store.user(conn, &int(telegram_id))?;
        let link = store.link(conn, &user, &int(subscription_id), sources)?;
        if body.enabled == Some(true) {
            let flags = [
                link.get("admin_managed")?,
                link.get("physical_enabled")?,
                link.get("physical_archived")?,
            ];
            Store::guard_admin(Some(flags))?;
        }
        let updates = pydantic_compat::Model::dump(body).exclude_unset();
        let (names, mut values) = assignments(&updates);
        let query = format!(
            "UPDATE client_subscriptions SET {names},updated_at=? WHERE id=? AND user_id=?"
        );
        values.extend([
            Value::Text(iso(store.manager.now())),
            Value::Integer(subscription_id),
            Value::Integer(account_id(&user)?),
        ]);
        conn.execute(&query, rusqlite::params_from_iter(&values))
            .map_err(sql)?;
        let physical = cell(link.get("address_subscription_id")?)?;
        reconcile(conn, &physical, &store.store.env.utcnow)?;
        let row = store.link(conn, &user, &int(subscription_id), sources)?;
        Ok(PyValue::Dict(store.view(
            conn,
            &user,
            &row,
            &mut bot::Catalogs::new(),
        )?))
    });
    found.map(|value| Written::Value(200, value)).map_err(fail)
}

/// `DELETE /telegram/users/{telegram_id}/subscriptions/{subscription_id}`.
pub fn delete_subscription(
    store: &Store,
    caller: &Caller,
    telegram_id: i64,
    subscription_id: i64,
) -> Answer {
    let (client, token) = (&caller.client, &caller.token);
    let found = store.context(client, token, WRITE, true, false, |conn, sources| {
        let user = store.user(conn, &int(telegram_id))?;
        let link = store.link(conn, &user, &int(subscription_id), sources)?;
        let params = [
            Value::Integer(subscription_id),
            Value::Integer(account_id(&user)?),
        ];
        conn.execute(DELETE_SQL, rusqlite::params_from_iter(&params))
            .map_err(sql)?;
        let physical = cell(link.get("address_subscription_id")?)?;
        reconcile(conn, &physical, &store.store.env.utcnow)?;
        Ok(dict([("deleted", PyValue::Bool(true))]))
    });
    found.map(|value| Written::Value(200, value)).map_err(fail)
}

/// The query of `GET /catalog/buildings`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildingsQuery {
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub q: String,
    pub limit: i64,
    pub offset: i64,
}

/// What `saved()` read: the confirmed houses and the reference candidates, `None` without a
/// catalogue.
type Saved = Option<(BTreeSet<String>, BTreeSet<String>)>;

fn saved(store: &Store, caller: &Caller, query: &BuildingsQuery) -> Result<Saved, Refusal> {
    let (client, token) = (&caller.client, &caller.token);
    let found = store.context(client, token, CATALOG, false, false, |conn, sources| {
        let source = store.source(&query.source_id, sources)?;
        let Some(catalog) = bot::read_catalog(&store.catalogs, conn, &source)? else {
            return Ok(None);
        };
        let known = catalog.get(&query.settlement);
        if !known.is_some_and(|streets| streets.contains(&query.street)) {
            return Err(BotError::Http {
                status: 404,
                code: "street_not_found",
            });
        }
        let mut statement = conn.prepare(BUILDINGS_SQL).map_err(sql)?;
        let keys = [&query.source_id, &query.settlement, &query.street];
        let rows = statement
            .query_map(keys, |row| row.get::<_, Value>(0))
            .map_err(sql)?;
        let mut confirmed = BTreeSet::new();
        for row in rows {
            match row.map_err(sql)? {
                Value::Text(building) => {
                    confirmed.insert(building);
                }
                other => {
                    let message = format!(
                        "'<' not supported between instances of '{}' and 'str'",
                        cell(&other)?.type_name()
                    );
                    return Err(PyError::new("TypeError", message).into());
                }
            }
        }
        let settings = reference_settings(&store.manager.settings());
        let now = store.manager.now();
        let (source_id, settlement, street) = (&query.source_id, &query.settlement, &query.street);
        let candidates = address_schedule_fallback_rs::port::api::reference_buildings(
            conn, source_id, settlement, street, &settings, now,
        )?;
        Ok(Some((confirmed, candidates.into_iter().collect())))
    });
    found.map_err(fail)
}

/// The `collection_pending` answer (`JSONResponse(pending, status_code=202)`).
fn pending(query: &BuildingsQuery) -> Answer {
    let body = dict([
        ("code", s("collection_pending")),
        ("source_id", s(&query.source_id)),
        ("settlement", s(&query.settlement)),
        ("street", s(&query.street)),
        ("reads_use_cache", PyValue::Bool(true)),
    ]);
    let rendered = render_within(&body, SYNC_LEVELS);
    let rendered =
        rendered.map_err(|e| Refusal::Unhandled(format!("{}: {}", e.class(), e.message())))?;
    Ok(Written::Rendered(202, rendered))
}

/// `GET /catalog/buildings`: a page of a cached street's confirmed houses and reference
/// candidates, filtered by `q` (casefolded); `saved()` runs on `pool` (`run_in_threadpool`).
/// With `address_subscriptions_only` the provider's whole street joins them, waited for at most
/// [`bot::LIVE_BUILDINGS_WAIT`] seconds (202 after that; a failure is `warn`ed and the saved
/// houses answer).
pub async fn buildings(
    store: &Arc<Store>,
    pool: &BlockingPool,
    caller: &Caller,
    query: &BuildingsQuery,
    warn: impl Fn(String),
) -> Answer {
    let job = {
        let (store, caller, query) = (Arc::clone(store), caller.clone(), query.clone());
        move || saved(&store, &caller, &query)
    };
    let known = pool
        .run(job)
        .await
        .map_err(|e| Refusal::Unhandled(format!("RuntimeError: {e}")))??;
    let Some((mut confirmed, candidates)) = known else {
        return pending(query);
    };
    let mut live = false;
    if store.manager.settings().address_subscriptions_only {
        let wait = Duration::from_secs_f64(bot::LIVE_BUILDINGS_WAIT);
        let found =
            store
                .manager
                .street_buildings(&query.source_id, &query.settlement, &query.street);
        match tokio::time::timeout(wait, found).await {
            Err(_) => return pending(query),
            Ok(Err(e)) => warn(live_warning(
                &query.source_id,
                &query.settlement,
                &query.street,
                e.class,
            )),
            Ok(Ok(houses)) => {
                confirmed.extend(houses);
                live = true;
            }
        }
    }
    if confirmed.is_empty() && candidates.is_empty() {
        return pending(query);
    }
    let needle = py_case::casefold(&query.q);
    let all: BTreeSet<&String> = confirmed.iter().chain(candidates.iter()).collect();
    let values: Vec<&String> = all
        .into_iter()
        .filter(|b| py_case::casefold(b).contains(&needle))
        .collect();
    let total = values.len() as i128;
    let start = i128::from(query.offset).min(total);
    let end = (i128::from(query.offset) + i128::from(query.limit))
        .min(total)
        .max(start);
    let page = &values[start as usize..end as usize];
    let mut out = Dict::new();
    out.insert("source_id".into(), s(&query.source_id));
    out.insert("settlement".into(), s(&query.settlement));
    out.insert("street".into(), s(&query.street));
    if !candidates.is_empty() {
        let unconfirmed = page.iter().filter(|b| !confirmed.contains(**b));
        let unconfirmed = unconfirmed.map(|b| s(b)).collect();
        out.insert("unconfirmed_buildings".into(), PyValue::List(unconfirmed));
    }
    out.insert(
        "buildings".into(),
        PyValue::List(page.iter().map(|b| s(b)).collect()),
    );
    out.insert("total".into(), int(total as i64));
    let next = i128::from(query.offset) + i128::from(query.limit);
    let next = match next < total {
        true => int(next as i64),
        false => PyValue::Null,
    };
    out.insert("next_offset".into(), next);
    out.insert("reads_use_cache".into(), PyValue::Bool(!live));
    Ok(Written::Value(200, PyValue::Dict(out)))
}

/// The query of `GET /catalog/building-state`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildingStateQuery {
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub building: String,
}

/// The warning of `GET /catalog/building-state` (`power.bot_api`) when the provider gives no
/// state, formatted in one pass as logging's `%s` does.
pub fn state_warning(query: &BuildingStateQuery, class: &str) -> String {
    let BuildingStateQuery {
        source_id,
        settlement,
        street,
        building,
    } = query;
    format!(
        "Стан будинку {source_id}, {settlement}, {street}, {building} від постачальника недоступний: {class}"
    )
}

/// `street_known()`: whether the source has a catalogue (404 `street_not_found` when it has one
/// without the street), read in `store.context(..., "states:read")`.
fn street_known(
    store: &Store,
    caller: &Caller,
    query: &BuildingStateQuery,
) -> Result<bool, Refusal> {
    let (client, token) = (&caller.client, &caller.token);
    let found = store.context(client, token, STATES, false, false, |conn, sources| {
        let source = store.source(&query.source_id, sources)?;
        let catalog = bot::read_catalog(&store.catalogs, conn, &source)?;
        if let Some(catalog) = &catalog
            && !catalog
                .get(&query.settlement)
                .is_some_and(|streets| streets.contains(&query.street))
        {
            return Err(BotError::Http {
                status: 404,
                code: "street_not_found",
            });
        }
        Ok(catalog.is_some())
    });
    found.map_err(fail)
}

/// A `JSONResponse` the async endpoint renders on the event loop.
fn rendered(status: u16, body: &PyValue) -> Answer {
    let rendered = render_within(body, ASYNC_LEVELS);
    let rendered =
        rendered.map_err(|e| Refusal::Unhandled(format!("{}: {}", e.class(), e.message())))?;
    Ok(Written::Rendered(status, rendered))
}

/// `GET /catalog/building-state`: the lines and groups of a house without a subscription, from
/// the picker's shared street request (address-service-rs's `discovered_building_state`), never
/// persisted; only with `address_subscriptions_only` (409 `stored_states_only` otherwise).
/// `street_known()` runs on `pool`; the provider is waited for at most `wait`
/// ([`bot::LIVE_BUILDINGS_WAIT`] seconds in the route; 202 after that), a failure is `warn`ed and
/// answered 503 with `Retry-After: 30`, an unlisted house is 404 `building_not_found`.
pub async fn building_state(
    store: &Arc<Store>,
    pool: &BlockingPool,
    caller: &Caller,
    query: &BuildingStateQuery,
    wait: Duration,
    warn: impl Fn(String),
) -> Answer {
    if !store.manager.settings().address_subscriptions_only {
        return Err(Refusal::Http {
            status: 409,
            detail: code("stored_states_only"),
            headers: Vec::new(),
        });
    }
    let job = {
        let (store, caller, query) = (Arc::clone(store), caller.clone(), query.clone());
        move || street_known(&store, &caller, &query)
    };
    let known = pool
        .run(job)
        .await
        .map_err(|e| Refusal::Unhandled(format!("RuntimeError: {e}")))??;
    let pending = dict([
        ("code", s("collection_pending")),
        ("source_id", s(&query.source_id)),
        ("settlement", s(&query.settlement)),
        ("street", s(&query.street)),
        ("building", s(&query.building)),
        ("reads_use_cache", PyValue::Bool(true)),
    ]);
    if !known {
        return rendered(202, &pending);
    }
    let (source_id, settlement, street) = (&query.source_id, &query.settlement, &query.street);
    let found =
        store
            .manager
            .discovered_building_state(source_id, settlement, street, &query.building);
    let found = match tokio::time::timeout(wait, found).await {
        Err(_) => return rendered(202, &pending),
        Ok(Err(e)) => {
            warn(state_warning(query, e.class));
            return Err(Refusal::Http {
                status: 503,
                detail: code("provider_unavailable"),
                headers: vec![("Retry-After".into(), "30".into())],
            });
        }
        Ok(Ok(None)) => {
            return Err(Refusal::Http {
                status: 404,
                detail: code("building_not_found"),
                headers: Vec::new(),
            });
        }
        Ok(Ok(Some(found))) => found,
    };
    let mut out = Dict::new();
    out.insert("source_id".into(), s(source_id));
    out.insert("settlement".into(), s(settlement));
    out.insert("street".into(), s(street));
    out.insert("building".into(), s(&query.building));
    out.insert("persisted".into(), PyValue::Bool(false));
    out.insert("reads_use_cache".into(), PyValue::Bool(false));
    out.extend(found);
    rendered(200, &PyValue::Dict(out))
}

/// `datetime.fromisoformat(row["source_update"] or "")` written in Kyiv time as
/// `%d.%m.%Y %H:%M[:%S]` (the seconds when they are not 0); `None` where the original passes:
/// no aware time (`ValueError`, `TypeError`, a naive time) or `OverflowError`.
pub fn rebuilt_update(source_update: &Value) -> Option<String> {
    let Value::Text(text) = source_update else {
        return None;
    };
    let (local, offset) = py_datetime::fromisoformat(text)?;
    let aware = Aware {
        local,
        offset: offset?,
    };
    let kyiv = Zone(scraper_rs::port::api::source_tz()).astimezone(aware)?;
    let ((y, mo, d), (h, mi, sec, _)) = (kyiv.local.ymd(), kyiv.local.time());
    Some(match sec {
        0 => format!("{d:02}.{mo:02}.{y:04} {h:02}:{mi:02}"),
        _ => format!("{d:02}.{mo:02}.{y:04} {h:02}:{mi:02}:{sec:02}"),
    })
}

fn unpacked(row: &Row, name: &str) -> Result<PyValue, PyError> {
    unpack_json(ValueRef::from(row.get(name)?))
}

fn attribute_error(value: &PyValue, name: &str) -> PyError {
    let message = format!("'{}' object has no attribute '{name}'", value.type_name());
    PyError::new("AttributeError", message)
}

#[derive(Clone)]
struct CachedRegionalBody {
    snapshot_id: Value,
    source_update: Value,
    fact: PyValue,
    preset: PyValue,
    messages: PyValue,
    schedule_source: PyValue,
}

static REGIONAL_BODY_CACHE: std::sync::LazyLock<
    Mutex<std::collections::HashMap<(std::path::PathBuf, String), CachedRegionalBody>>,
> = std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// `GET /sources/{source_id}/schedule`: the latest regional snapshot of a source the integration
/// may use (DTEK addresses or OE schedules) with its freshness; for an OE source whose fact has
/// no `update`, the supplier's publication time rebuilt from `source_update`. 503 with
/// `Retry-After: 60` before the first snapshot. Written by `json_response` after the read.
pub fn regional_schedule(store: &Store, caller: &Caller, source_id: &str) -> Answer {
    let (client, token) = (&caller.client, &caller.token);
    let found = store.context(client, token, STATES, false, true, |conn, sources| {
        let source = store.source(source_id, sources)?;
        let id = [Value::Text(source_id.to_string())];
        let Some(row) = fetch_one(conn, SNAPSHOT_META_SQL, &id)? else {
            return Ok(None);
        };
        let successful = fetch_one(conn, SUCCESSFUL_SQL, &id)?;
        let recent = fetch_one(conn, RECENT_SQL, &id)?;
        let checked_at = match &successful {
            Some(found) => found.get("finished_at")?.clone(),
            None => row.get("fetched_at")?.clone(),
        };
        let settings = store.manager.settings();
        let maximum = PyValue::Float(settings.integration_state_max_age_seconds);
        let checked_text = match &checked_at {
            Value::Text(text) => Some(text.as_str()),
            _ => None,
        };
        let stale = expired_check(checked_text, &maximum, store.manager.now());
        let snapshot_id = row.get("id")?.clone();
        let source_update = row.get("source_update")?.clone();

        // Only cache for file-backed databases (never ":memory:") so independent in-memory test
        // databases cannot collide on the same snapshot_id.
        let cache_key = (store.db.path.as_os_str() != ":memory:")
            .then(|| (store.db.path.clone(), source_id.to_string()));
        let cached = cache_key.as_ref().and_then(|key| {
            let guard = REGIONAL_BODY_CACHE
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard
                .get(key)
                .filter(|c| c.snapshot_id == snapshot_id && c.source_update == source_update)
                .cloned()
        });

        let (fact, preset, messages, schedule_source) = if let Some(hit) = cached {
            (hit.fact, hit.preset, hit.messages, hit.schedule_source)
        } else {
            let Some(bodies) =
                fetch_one(conn, SNAPSHOT_BODIES_SQL, std::slice::from_ref(&snapshot_id))?
            else {
                return Ok(None);
            };
            let mut preset = unpacked(&bodies, "preset_json")?;
            if let PyValue::Dict(map) = &mut preset {
                map.shift_remove("address_catalog");
            }
            let mut fact = unpacked(&bodies, "fact_json")?;
            if source.adapter == "oe_outage"
                && let PyValue::Dict(map) = &mut fact
                && !map.get("update").is_some_and(PyValue::truthy)
                && let Some(update) = rebuilt_update(&source_update)
            {
                map.insert("update".into(), s(&update));
            }
            let schedule_source = match &preset {
                PyValue::Dict(map) => match map.get("schedule_source") {
                    Some(value) => value.clone(),
                    None => dict([("kind", s("primary")), ("name", s(&source.provider))]),
                },
                other => return Err(attribute_error(other, "get").into()),
            };
            let messages = unpacked(&bodies, "messages_json")?;
            if let Some(key) = cache_key {
                let mut guard = REGIONAL_BODY_CACHE
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if guard.len() >= 64 && !guard.contains_key(&key) {
                    guard.clear();
                }
                guard.insert(
                    key,
                    CachedRegionalBody {
                        snapshot_id: snapshot_id.clone(),
                        source_update,
                        fact: fact.clone(),
                        preset: preset.clone(),
                        messages: messages.clone(),
                        schedule_source: schedule_source.clone(),
                    },
                );
            }
            (fact, preset, messages, schedule_source)
        };

        let (ok, error) = match &recent {
            Some(r) => (Some(truthy(r.get("ok")?)), truthy(r.get("error")?)),
            None => (None, false),
        };
        let primary = ok == Some(true) && !error;
        let is_stale = stale || ok == Some(false);
        Ok(Some(dict([
            ("source_id", s(source_id)),
            ("region", s(&source.region)),
            ("affiliation", s(&source.name)),
            ("source_url", s(&source.url)),
            ("snapshot_id", cell(&snapshot_id)?),
            ("observed_at", cell(row.get("fetched_at")?)?),
            ("last_checked_at", cell(&checked_at)?),
            ("schedule_source", schedule_source),
            ("primary_available", PyValue::Bool(primary)),
            ("is_stale", PyValue::Bool(is_stale)),
            ("fact", fact),
            ("preset", preset),
            ("messages", messages),
        ])))
    });
    match found.map_err(fail)? {
        Some(result) => Ok(Written::Json(result)),
        None => Err(Refusal::Http {
            status: 503,
            detail: code("schedule_pending"),
            headers: vec![("Retry-After".into(), "60".into())],
        }),
    }
}

/// The query of `GET /telegram/changes`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChangesQuery {
    pub regional_after: Option<i64>,
    pub address_after: Option<i64>,
    pub epoch: Option<i64>,
    pub wait_seconds: i64,
}

/// The bot store as the long poll reads it: its page reads on `pool` (rust/app's tracked
/// blocking pool, routes plan 3.8).
pub struct Changes {
    pub store: Arc<Store>,
    pub pool: BlockingPool,
}

impl ChangeStore for Changes {
    fn context<R, F>(
        &self,
        client: &str,
        token: &str,
        scope: &str,
        schedules: bool,
        body: F,
    ) -> Result<R, PyError>
    where
        F: FnOnce(&Connection, &Sources) -> Result<R, PyError>,
    {
        ChangeStore::context(&*self.store, client, token, scope, schedules, body)
    }

    fn authorize_mutation(
        &self,
        conn: &Connection,
        client: &str,
        token: &str,
        scope: &str,
    ) -> Result<(), PyError> {
        ChangeStore::authorize_mutation(&*self.store, conn, client, token, scope)
    }

    fn change_signal(&self) -> &ChangeSignal {
        self.store.db.change_signal()
    }

    fn blocking(&self) -> BlockingPool {
        self.pool.clone()
    }
}

fn value_of(cell: &Cell) -> Result<PyValue, PyError> {
    match cell {
        Cell::Blob(bytes) => match String::from_utf8(bytes.clone()) {
            Ok(text) => Ok(PyValue::Str(text)),
            Err(_) => Err(PyError::new(
                "UnicodeDecodeError",
                "'utf-8' codec can't decode the bytes of a journal cell",
            )),
        },
        other => Ok(other.to_value().unwrap_or(PyValue::Null)),
    }
}

/// The dict `change_page` returns, as FastAPI writes it.
pub fn page_value(page: &ChangePage) -> Result<PyValue, PyError> {
    let mut regions = Vec::new();
    for region in &page.regions {
        regions.push(dict([
            ("source_id", value_of(&region.source_id)?),
            ("snapshot_id", int(region.snapshot_id)),
            ("committed_at", value_of(&region.committed_at)?),
        ]));
    }
    let mut addresses = Vec::new();
    for hint in &page.addresses {
        addresses.push(dict([
            ("cursor", int(hint.cursor)),
            ("event_id", value_of(&hint.event_id)?),
            ("address_id", value_of(&hint.address_id)?),
            ("source_id", value_of(&hint.source_id)?),
            ("kind", value_of(&hint.kind)?),
            ("revision", value_of(&hint.revision)?),
            ("committed_at", value_of(&hint.committed_at)?),
        ]));
    }
    Ok(dict([
        ("regional_cursor", value_of(&page.regional_cursor)?),
        ("address_cursor", int(page.address_cursor)),
        ("epoch", value_of(&page.epoch)?),
        ("reset", PyValue::Bool(page.reset)),
        ("regions", PyValue::List(regions)),
        ("addresses", PyValue::List(addresses)),
    ]))
}

/// `GET /telegram/changes`: the long poll (`wait_for_changes`) for region and address hints after
/// the checkpoint, inside `bot_errors`; 422 `incomplete_checkpoint` for half a checkpoint.
pub async fn changes<D: Disconnect + Sync>(
    store: &Arc<Store>,
    pool: BlockingPool,
    disconnect: &D,
    caller: &Caller,
    query: ChangesQuery,
) -> Answer {
    if query.regional_after.is_none() != query.address_after.is_none() {
        return Err(Refusal::Http {
            status: 422,
            detail: code("incomplete_checkpoint"),
            headers: Vec::new(),
        });
    }
    let changes = Arc::new(Changes {
        store: Arc::clone(store),
        pool,
    });
    let regional = query.regional_after.map_or(Cell::Null, Cell::Int);
    let page = wait_for_changes(
        disconnect,
        &changes,
        &caller.client,
        &caller.token,
        regional,
        query.address_after,
        query.epoch,
        query.wait_seconds,
    )
    .await
    .map_err(|e| fail(BotError::Py(e)))?;
    let value = page_value(&page).map_err(unhandled)?;
    Ok(Written::Value(200, value))
}

/// `manager.parent.sources` and `manager.supported` for the bootstrap's importer.
pub struct Manager(pub Arc<AddressService>);

impl subscription_import_rs::port::api::Manager for Manager {
    fn source(&self, source_id: &str) -> Option<sources_rs::port::api::Source> {
        self.0.parent.source(source_id).ok()
    }

    fn supported(&self, source_id: &str) -> bool {
        self.0.supported(source_id).unwrap_or(false)
    }
}

/// The bootstrap routes' store.
pub type Bootstrap = SubscriptionBootstrap<Manager, Mutations>;

/// Live `Database` handles whose bootstrap/importer/account schemas have already run.
static BOOTSTRAPPED_DBS: Mutex<Vec<Weak<Database>>> = Mutex::new(Vec::new());

fn bootstrap_schema_ready(db: &Arc<Database>) -> bool {
    let weak = Arc::downgrade(db);
    let mut seen = BOOTSTRAPPED_DBS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    seen.retain(|entry| entry.strong_count() > 0);
    seen.iter().any(|entry| entry.ptr_eq(&weak))
}

fn mark_bootstrap_schema_ready(db: &Arc<Database>) {
    let weak = Arc::downgrade(db);
    let mut seen = BOOTSTRAPPED_DBS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    seen.retain(|entry| entry.strong_count() > 0);
    if !seen.iter().any(|entry| entry.ptr_eq(&weak)) {
        seen.push(weak);
    }
}

/// The `store` dependency of the bootstrap router: `SubscriptionBootstrap(manager, auth)`, running
/// the account/importer/receipt DDL once per live `Database` instead of taking 5 `BEGIN IMMEDIATE`
/// write locks on every request.
pub fn bootstrap(manager: &Arc<AddressService>, env: Env) -> Result<Bootstrap, Refusal> {
    let db = Arc::clone(&manager.parent.db);
    if bootstrap_schema_ready(&db) {
        let notifications = Arc::new(NotificationStore {
            db: Arc::clone(&db),
            env: env.clone(),
        });
        let store = ClientStore {
            db: Arc::clone(&db),
            env,
            notifications,
        };
        let importer = SubscriptionImporter {
            manager: Manager(Arc::clone(manager)),
            auth: Mutations,
            store,
            db,
        };
        return Ok(SubscriptionBootstrap { importer });
    }
    let boot = SubscriptionBootstrap::with_env(
        Manager(Arc::clone(manager)),
        Mutations,
        Arc::clone(&db),
        env,
    )
    .map_err(unhandled)?;
    mark_bootstrap_schema_ready(&db);
    Ok(boot)
}

fn errors(found: Result<PyValue, subscription_bootstrap_rs::port::api::BootstrapError>) -> Answer {
    match found {
        Ok(value) => Ok(Written::Value(200, value)),
        Err(e) => match e.http() {
            Some((status, detail)) => Err(Refusal::Http {
                status,
                detail,
                headers: Vec::new(),
            }),
            None => match e {
                subscription_bootstrap_rs::port::api::BootstrapError::Py(e) => Err(unhandled(e)),
                // INFALLIBLE: a conflict always has its HTTP answer above.
                conflict => Err(Refusal::Unhandled(format!("{conflict:?}"))),
            },
        },
    }
}

/// `GET /telegram/bootstrap`: the stored receipt, or the pending answer.
pub fn bootstrap_status(boot: &Bootstrap, caller: &Caller) -> Answer {
    errors(
        boot.status(&caller.client, &caller.token)
            .map_err(Into::into),
    )
}

/// `POST /telegram/bootstrap`: the one-time adoption of the bot's personal addresses.
pub fn bootstrap_apply(boot: &Bootstrap, caller: &Caller, body: &BootstrapRequest) -> Answer {
    errors(boot.apply(body, &caller.client, &caller.token))
}

#[cfg(test)]
mod tests {
    use super::{Caller, live_warning};

    #[test]
    fn caller_debug_redacts_bearer_token() {
        let caller = Caller {
            client: "staging-bot".into(),
            token: "dtek_service_super_secret_token".into(),
            interests: true,
        };
        let rendered = format!("{caller:?}");
        assert!(!rendered.contains("dtek_service_super_secret_token"));
        assert!(rendered.contains("[REDACTED]"));
        assert!(rendered.contains("staging-bot"));
    }

    #[test]
    fn the_live_warning_keeps_braces_in_names_where_they_stand() {
        assert_eq!(
            live_warning("dtek-kyiv", "с. {}", "вул. А", "FetchError"),
            "Перелік будинків dtek-kyiv, с. {}, вул. А від постачальника недоступний: FetchError"
        );
        assert_eq!(
            live_warning("{}", "{}{}", "", "{}"),
            "Перелік будинків {}, {}{},  від постачальника недоступний: {}"
        );
    }
}
