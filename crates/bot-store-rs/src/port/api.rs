//! The Rust API of `bot_api.py:94-321`: the bot's store over the shared personal address list
//! (GLOSSARY: bot store, catalogue presence, Telegram compatibility metadata).
//!
//! The routes of bot_api.py (`create_bot_router`) are not here: they are rust/app's (slice R7).
//! `BotStore` reads the address service (address-service-rs) and the client store (client-db-rs)
//! and authorizes each scope through [`Authorize`] (service_auth's `ServiceAuth`). The clock is
//! the address service's (`AddressService::now`), as the original reads `utcnow()` everywhere.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use address_service_rs::port::api::{AddressService, Health, reference_settings};
pub use address_state_view_rs::port::api::{Row, truthy};
use address_state_view_rs::port::api::{SavedState, saved_address_state};
use change_signal_rs::port::api::ChangeSignal;
use client_db_rs::port::api::{ClientStore, Record, reconcile};
use db_rs::port::api::{Database, iso, unpack_json};
use indexmap::IndexMap;
use py_json::PyJson;
use py_sqlite_rows::Cell;
pub use py_value::{PyError, PyInt, PyValue};
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, params_from_iter};
use sources_rs::port::api::Source;
pub use telegram_changes_rs::port::api::Sources;
use telegram_changes_rs::port::api::{ChangeStore, INTEREST_SCHEMA};

pub mod surrogates;
use surrogates::Masked;

/// `USER_FIELDS`: the account fields the bot sees.
pub const USER_FIELDS: [&str; 10] = [
    "id",
    "telegram_id",
    "first_name",
    "last_name",
    "username",
    "language_code",
    "address_limit",
    "address_count",
    "enabled",
    "telegram_blocked_at",
];
/// `LIVE_BUILDINGS_WAIT` (seconds): the `catalog/buildings` route's wait for the provider.
pub const LIVE_BUILDINGS_WAIT: f64 = 10.0;
/// The message of `telegram_compat`'s `invalid_constant`.
pub const NOT_A_NUMBER: &str = "Not a JSON number";
/// The error class of `telegram_compat` when the selected house's outage type holds a lone
/// surrogate, a class of the port only: the original returns that `str`, and encoding the
/// response then fails (a 500), which no `String` can reproduce. It is not a `ValueError`, so
/// [`bot_errors`] passes it unchanged.
pub const LONE_SURROGATE: &str = "LoneSurrogate";
const BUILDING_TABLE_SQL: &str =
    "SELECT 1 FROM sqlite_master WHERE type='table' AND name='address_building_heads'";
const BUILDING_SQL: &str = "SELECT r.raw_json,h.last_checked_at FROM address_building_heads h
                JOIN address_street_responses r ON r.id=h.response_id AND r.source_id=h.source_id
                    AND r.settlement=h.settlement AND r.street=h.street
                WHERE h.source_id=? AND h.settlement=? AND h.street=? AND h.building=?";
const STREET_SQL: &str = "SELECT r.raw_json,r.last_checked_at FROM address_street_heads h
                JOIN address_street_responses r ON r.id=h.response_id AND r.source_id=h.source_id
                    AND r.settlement=h.settlement AND r.street=h.street
                WHERE h.source_id=? AND h.settlement=? AND h.street=?";
const RESPONSE_SQL: &str = "SELECT raw_json FROM address_street_responses WHERE id=?
            AND source_id=? AND settlement=? AND street=?";
const LINK_SQL: &str = "SELECT s.*,a.source_id,a.settlement,a.street,a.building,
            a.enabled AS physical_enabled,a.archived AS physical_archived,a.admin_managed,
            a.last_checked_at,a.last_error FROM client_subscriptions s
            JOIN address_subscriptions a ON a.id=s.address_subscription_id WHERE s.id=? AND s.user_id=?";
const EXISTING_SQL: &str = "SELECT s.id FROM client_subscriptions s JOIN address_subscriptions a
            ON a.id=s.address_subscription_id WHERE s.user_id=? AND a.source_id=? AND a.settlement=?
            AND a.street=? AND a.building=?";
const PROJECTION_SQL: &str = "SELECT state_json,availability FROM integration_addresses WHERE
            source_id=? AND settlement=? AND street=? AND building=?";
const KNOWN_STREET_SQL: &str =
    "SELECT 1 FROM integration_addresses WHERE source_id=? AND settlement=? AND street=? LIMIT 1";
const PHYSICAL_SQL: &str = "SELECT * FROM address_subscriptions WHERE
            source_id=? AND settlement=? AND street=? AND building=?";
const PHYSICAL_ACTIVE_SQL: &str = "SELECT enabled,archived FROM address_subscriptions WHERE id=?";
const INSERT_PHYSICAL_SQL: &str = "INSERT INTO address_subscriptions
                (source_id,settlement,street,building,admin_managed,created_at,updated_at)
                VALUES (?,?,?,?,0,?,?)";
const INSERT_LINK_SQL: &str = "INSERT INTO client_subscriptions
            (user_id,address_subscription_id,label,enabled,created_at,updated_at) VALUES (?,?,?,?,?,?)";
/// `ValueError` and its subclasses (`bot_errors` maps them to 422): the stdlib's and pydantic's
/// that a route body can raise, and every one app/ defines (tests/api.rs checks the list against
/// app/*.py). `ClientDisabled` and `AddressLimitReached` are matched before.
pub const VALUE_ERRORS: &str = "ValueError UnicodeError UnicodeDecodeError UnicodeEncodeError UnicodeTranslateError \
    JSONDecodeError ValidationError AddressLookupUnavailable AddressPollQueueFull \
    AddressPollingDisabled AddressUnavailable BootstrapConflict BuildingStatsUnavailable \
    CatalogMismatch CursorExpired FeedCursorAhead GroupLookupError \
    GroupedJournalRequired ImportConflict InvalidCursor KdDisabled KdNotAuthorized \
    ParseError ProxyImportError ScheduleFallbackError SuspiciousData SweepStopping \
    SweepUnavailable TelegramAuthError TelegramNotConfigured TemporaryAddressUnavailable \
    UnknownBuilding WatchLimitReached _LookupAborted _NoExactMatch _ResultLimit";

/// A decoded catalogue: `{settlement: frozenset(streets)}`, `""` for a flat street list.
pub type Catalog = BTreeMap<String, BTreeSet<String>>;
/// A view or another dict the store returns, in the original's key order.
pub type Dict = IndexMap<String, PyValue>;

/// Outcome of [`BotStore::create_step`] for `POST /telegram/users/{telegram_id}/subscriptions`.
pub enum CreateStep {
    /// Completed inside this transaction (`201` view or `202` `collection_pending`).
    Done(u16, Dict),
    /// Unprojected building under `address_subscriptions_only`: release the transaction and run
    /// live street discovery; holds the `collection_pending` payload to return on timeout.
    NeedsLive(Dict),
    /// Active physical subscription committed after live confirmation; persist its initial
    /// discovery observation outside the transaction and then read the `201` view.
    NeedsPersist { physical_id: i64, personal_id: i64 },
}

/// What the store raises: an `HTTPException(status, {"code": code})` or a Python exception.
#[derive(Clone, Debug, PartialEq)]
pub enum BotError {
    Http { status: u16, code: &'static str },
    Py(PyError),
}

impl From<PyError> for BotError {
    fn from(e: PyError) -> Self {
        BotError::Py(e)
    }
}

impl std::fmt::Display for BotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BotError::Http { status, code } => write!(f, "HTTPException: {status} {code}"),
            BotError::Py(e) => write!(f, "{}: {}", e.class, e.message),
        }
    }
}

fn http(status: u16, code: &'static str) -> BotError {
    BotError::Http { status, code }
}

/// `bot_errors()`: the HTTP answer of an exception raised inside the context manager (a
/// `KeyError` is 404, `ClientDisabled` 403, `AddressLimitReached` 409, `PermissionError` 403,
/// another `ValueError` 422); everything else, `HTTPException` included, passes unchanged.
pub fn bot_errors(error: BotError) -> BotError {
    let BotError::Py(e) = &error else {
        return error;
    };
    match e.class {
        "KeyError" => http(404, "not_found"),
        "ClientDisabled" => http(403, "user_disabled"),
        "AddressLimitReached" => http(409, "address_limit_reached"),
        "PermissionError" => http(403, "service_access_changed"),
        class if VALUE_ERRORS.split_whitespace().any(|c| c == class) => {
            http(422, "invalid_request")
        }
        _ => error,
    }
}

fn sql(e: rusqlite::Error) -> PyError {
    py_sqlite::error(&e)
}

fn key_error(key: &PyValue) -> PyError {
    PyError::new("KeyError", key.repr())
}

/// A value `sqlite3` read, as a Python value (`bytes` cannot be carried).
pub fn cell(value: &Value) -> Result<PyValue, PyError> {
    Ok(match value {
        Value::Null => PyValue::Null,
        Value::Integer(i) => PyValue::Int(PyInt::Small(*i)),
        Value::Real(x) => PyValue::Float(*x),
        Value::Text(t) => PyValue::Str(t.clone()),
        Value::Blob(_) => return Err(PyError::new("TypeError", "a BLOB cell is not carried")),
    })
}

/// A Python value bound as an SQL parameter.
fn param(value: &PyValue) -> Result<Value, PyError> {
    Ok(match value {
        PyValue::Null => Value::Null,
        PyValue::Bool(b) => Value::Integer(i64::from(*b)),
        PyValue::Int(i) => Value::Integer(i.saturating_i64()),
        PyValue::Float(x) => Value::Real(*x),
        PyValue::Str(s) => Value::Text(s.clone()),
        other => {
            let class = other.type_name();
            let message = format!("Error binding parameter 1: type '{class}' is not supported");
            return Err(PyError::new("ProgrammingError", message));
        }
    })
}

/// `conn.execute(sql, params).fetchone()` as a `sqlite3.Row`.
pub fn fetch_one(conn: &Connection, query: &str, params: &[Value]) -> Result<Option<Row>, PyError> {
    let mut statement = conn.prepare_cached(query).map_err(sql)?;
    let names: Vec<String> = statement
        .column_names()
        .iter()
        .map(|n| n.to_string())
        .collect();
    let mut rows = statement.query(params_from_iter(params)).map_err(sql)?;
    let Some(row) = rows.next().map_err(sql)? else {
        return Ok(None);
    };
    let cells = (0..names.len()).map(|i| row.get::<_, Value>(i).map_err(sql));
    Ok(Some(Row(names
        .into_iter()
        .zip(cells.collect::<Result<Vec<_>, _>>()?)
        .collect())))
}

fn text(value: &Value) -> Result<&str, PyError> {
    match value {
        Value::Text(t) => Ok(t),
        _ => Err(PyError::new(
            "TypeError",
            "an address key that is not text is not carried",
        )),
    }
}

/// `_decode_catalog(data, kyiv)`: the stored catalogue's native settlements (`address_catalog`),
/// or for Kyiv its flat `streets`, when every name is a `str`; `None` for any other shape.
/// Errors of `unpack_json` (zlib, UTF-8, JSON) are raised.
pub fn decode_catalog(data: ValueRef<'_>, kyiv: bool) -> Result<Option<Catalog>, PyError> {
    let saved = unpack_json(data)?;
    let PyValue::Dict(saved) = &saved else {
        return Ok(None);
    };
    let native = match saved.get("address_catalog") {
        Some(native) => Some(native),
        None if kyiv => saved.get("streets"),
        None => None,
    };
    let names = |value: &PyValue| -> Option<BTreeSet<String>> {
        let PyValue::List(items) = value else {
            return None;
        };
        items
            .iter()
            .map(|item| match item {
                PyValue::Str(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    };
    Ok(match native {
        Some(list @ PyValue::List(_)) => {
            names(list).map(|set| Catalog::from([(String::new(), set)]))
        }
        Some(PyValue::Dict(map)) => map
            .iter()
            .map(|(city, list)| Some((city.clone(), names(list)?)))
            .collect(),
        _ => None,
    })
}

/// `_CATALOG_CACHE`: the latest decoded catalogue of each (source, Kyiv layout) with the
/// revision and content hash it was decoded from.
#[derive(Default)]
pub struct CatalogCache(Mutex<HashMap<CacheKey, CacheEntry>>);

/// `(source.id, kyiv)`.
type CacheKey = (String, bool);
/// `(revision, content_hash, catalogue)`.
type CacheEntry = (Cell, Cell, Arc<Catalog>);

static GLOBAL: LazyLock<Arc<CatalogCache>> = LazyLock::new(Arc::default);

impl CatalogCache {
    /// The process-wide cache (the original's module global).
    pub fn global() -> Arc<CatalogCache> {
        Arc::clone(&GLOBAL)
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<CacheKey, CacheEntry>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The cached keys with their revision and content hash, for the harness.
    pub fn keys(&self) -> Vec<((String, bool), Cell, Cell)> {
        let mut out: Vec<_> = self
            .entries()
            .iter()
            .map(|(k, v)| (k.clone(), v.0.clone(), v.1.clone()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
}

fn cells(row: &Row, names: &[&str]) -> Result<Vec<Cell>, PyError> {
    names
        .iter()
        .map(|name| {
            let value = row.get(name)?;
            Cell::of(ValueRef::from(value))
                .ok_or_else(|| PyError::new("OperationalError", "Could not decode to UTF-8"))
        })
        .collect()
}

/// `read_catalog(conn, source)`: the source's current decoded catalogue on the caller's
/// connection, from `cache` while the stored revision and content hash are unchanged.
pub fn read_catalog(
    cache: &CatalogCache,
    conn: &Connection,
    source: &Source,
) -> Result<Option<Arc<Catalog>>, PyError> {
    let kyiv = source.region == "kyiv";
    let id = [Value::Text(source.id.clone())];
    let query = "SELECT revision,content_hash FROM source_catalogs WHERE source_id=?";
    let Some(row) = fetch_one(conn, query, &id)? else {
        return Ok(None);
    };
    let key = (source.id.clone(), kyiv);
    let current = cells(&row, &["revision", "content_hash"])?;
    if let Some((revision, hash, catalog)) = cache.entries().get(&key)
        && [revision, hash] == [&current[0], &current[1]]
    {
        return Ok(Some(Arc::clone(catalog)));
    }
    let query = "SELECT revision,content_hash,data FROM source_catalogs WHERE source_id=?";
    let Some(row) = fetch_one(conn, query, &id)? else {
        return Ok(None);
    };
    let Some(catalog) = decode_catalog(ValueRef::from(row.get("data")?), kyiv)? else {
        return Ok(None);
    };
    let catalog = Arc::new(catalog);
    let [revision, hash]: [Cell; 2] = cells(&row, &["revision", "content_hash"])?
        .try_into()
        .unwrap_or([Cell::Null, Cell::Null]); // INFALLIBLE: two names give two cells
    cache
        .entries()
        .insert(key, (revision, hash, Arc::clone(&catalog)));
    Ok(Some(catalog))
}

/// `telegram_compat`'s result: `{"version": 1, "verified": ..., "outage_type": ...}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compat {
    pub verified: bool,
    pub outage_type: Option<String>,
}

impl Compat {
    /// `{"version": 1, "verified": False, "outage_type": None}`.
    pub const UNKNOWN: Compat = Compat {
        verified: false,
        outage_type: None,
    };

    pub fn to_py(&self) -> PyValue {
        let outage = self.outage_type.clone().map_or(PyValue::Null, PyValue::Str);
        PyValue::Dict(IndexMap::from([
            ("version".into(), PyValue::Int(PyInt::Small(1))),
            ("verified".into(), PyValue::Bool(self.verified)),
            ("outage_type".into(), outage),
        ]))
    }
}

fn lone_surrogate() -> PyError {
    let message = "a lone surrogate in the outage type is not supported by the port";
    PyError::new(LONE_SURROGATE, message)
}

/// `json.loads(raw, parse_int=str, parse_float=str, parse_constant=invalid_constant)`; `None`
/// for the errors the original catches (`ValueError`, `TypeError`, `UnicodeError`). Lone
/// surrogates are masked with a window `building` does not use ([`surrogates`]).
fn raw_payload(raw: &Value, building: &str) -> Result<Option<(PyJson, Option<Masked>)>, PyError> {
    // Fast path: normal UTF-8 JSON without `\uXXXX` escapes cannot hold lone surrogates,
    // avoiding a full `Vec<u32>` allocation and surrogate-window scan on 50-300 KiB responses.
    if let Value::Text(t) = raw
        && !t.contains("\\u")
        && !t.contains("\\U")
    {
        return match py_json::loads_numbers_as_text(t, NOT_A_NUMBER) {
            Ok(payload) => Ok(Some((payload, None))),
            Err(e) if e.class == "RecursionError" => {
                Err(PyError::new("RecursionError", e.message))
            }
            Err(_) => Ok(None),
        };
    }
    let points: Vec<u32> = match raw {
        Value::Text(t) => t.chars().map(u32::from).collect(),
        Value::Blob(b) => {
            let encoding = py_codecs::detect_encoding(b);
            match py_codecs::decode(b, encoding) {
                Ok(_) => surrogates::code_points(b, encoding),
                Err(_) => return Ok(None),
            }
        }
        _ => return Ok(None),
    };
    // Every mask window taken (542 of them) by a text that holds a lone surrogate.
    let masked = surrogates::mask(&points, building).ok_or_else(lone_surrogate)?;
    match py_json::loads_numbers_as_text(&masked.text, NOT_A_NUMBER) {
        Ok(payload) => Ok(Some((payload, Some(masked)))),
        Err(e) if e.class == "RecursionError" => Err(PyError::new("RecursionError", e.message)),
        Err(_) => Ok(None),
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct StreetCompatKey {
    len: usize,
    hash_a: u64,
    hash_b: u64,
    head: [u8; 32],
    tail: [u8; 32],
}

impl StreetCompatKey {
    fn of(text: &str) -> Self {
        use std::hash::{Hash, Hasher};
        let bytes = text.as_bytes();
        let mut h1 = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut h1);
        let mut h2 = std::collections::hash_map::DefaultHasher::new();
        bytes.len().hash(&mut h2);
        for chunk in bytes.chunks(1024) {
            chunk.hash(&mut h2);
        }
        let mut head = [0u8; 32];
        let mut tail = [0u8; 32];
        let n = bytes.len().min(32);
        head[..n].copy_from_slice(&bytes[..n]);
        tail[..n].copy_from_slice(&bytes[bytes.len() - n..]);
        Self {
            len: bytes.len(),
            hash_a: h1.finish(),
            hash_b: h2.finish(),
            head,
            tail,
        }
    }
}

type StreetCompatMap = Option<HashMap<String, Option<String>>>;

static STREET_COMPAT_CACHE: std::sync::LazyLock<Mutex<HashMap<StreetCompatKey, StreetCompatMap>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// `telegram_compat(conn, key, projection, snapshot)`: the selected house's legacy outage type
/// from the exact supplier response its state came from (the projection's house or street
/// head with the same check time, else the snapshot's own response), number tokens with the
/// supplier's spelling and booleans as `"true"`/`"false"`.
pub fn telegram_compat(
    conn: &Connection,
    key: &[Value; 4],
    projection: Option<&Row>,
    snapshot: Option<&Row>,
) -> Result<Compat, PyError> {
    let raw = match (projection, snapshot) {
        (Some(p), _) if *p.get("state_json")? != Value::Null => {
            let mut raw = None;
            if fetch_one(conn, BUILDING_TABLE_SQL, &[])?.is_some() {
                raw = fetch_one(conn, BUILDING_SQL, key)?;
            }
            if raw.is_none() {
                raw = fetch_one(conn, STREET_SQL, &key[..3])?;
            }
            let Some(raw) = raw else {
                return Ok(Compat::UNKNOWN);
            };
            let checked = p.get("last_checked_at")?;
            let same = Cell::of(ValueRef::from(raw.get("last_checked_at")?))
                == Cell::of(ValueRef::from(checked));
            if !truthy(checked) || !same {
                return Ok(Compat::UNKNOWN);
            }
            raw
        }
        (_, Some(s)) => {
            let mut params = vec![s.get("street_response_id")?.clone()];
            params.extend_from_slice(&key[..3]);
            match fetch_one(conn, RESPONSE_SQL, &params)? {
                Some(raw) => raw,
                None => return Ok(Compat::UNKNOWN),
            }
        }
        _ => return Ok(Compat::UNKNOWN),
    };
    let building = match &key[3] {
        Value::Text(building) => building.as_str(),
        _ => "",
    };
    let raw_json = raw.get("raw_json")?;
    if let Value::Text(t) = raw_json
        && !t.contains("\\u")
        && !t.contains("\\U")
    {
        let cache_key = StreetCompatKey::of(t);
        if let Some(cached) = STREET_COMPAT_CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&cache_key)
        {
            return Ok(match cached {
                Some(map) => match map.get(building) {
                    Some(outage_type) => Compat {
                        verified: true,
                        outage_type: outage_type.clone(),
                    },
                    None => Compat::UNKNOWN,
                },
                None => Compat::UNKNOWN,
            });
        }
        let parsed = match py_json::loads_numbers_as_text(t, NOT_A_NUMBER) {
            Ok(PyJson::Dict(ref payload)) => match (payload.get("result"), payload.get("data")) {
                (Some(PyJson::Bool(true)), Some(PyJson::Dict(data))) => {
                    let mut map = HashMap::with_capacity(data.len());
                    for (bldg, val) in data {
                        if let PyJson::Dict(house) = val {
                            let outage_type = match house.get("type") {
                                Some(PyJson::Bool(b)) => Some(b.to_string()),
                                Some(PyJson::Str(s)) => Some(s.clone()),
                                _ => None,
                            };
                            map.insert(bldg.clone(), outage_type);
                        }
                    }
                    Some(map)
                }
                _ => None,
            },
            Ok(_) => None,
            Err(e) if e.class == "RecursionError" => {
                return Err(PyError::new("RecursionError", e.message));
            }
            Err(_) => None,
        };
        let result = match &parsed {
            Some(map) => match map.get(building) {
                Some(outage_type) => Compat {
                    verified: true,
                    outage_type: outage_type.clone(),
                },
                None => Compat::UNKNOWN,
            },
            None => Compat::UNKNOWN,
        };
        let mut guard = STREET_COMPAT_CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.len() >= 512 && !guard.contains_key(&cache_key) {
            guard.clear();
        }
        guard.insert(cache_key, parsed);
        return Ok(result);
    }
    let Some((payload, masked)) = raw_payload(raw_json, building)? else {
        return Ok(Compat::UNKNOWN);
    };
    let PyJson::Dict(payload) = &payload else {
        return Ok(Compat::UNKNOWN);
    };
    let (Some(PyJson::Bool(true)), Some(PyJson::Dict(data))) =
        (payload.get("result"), payload.get("data"))
    else {
        return Ok(Compat::UNKNOWN);
    };
    let house = match &key[3] {
        Value::Text(building) => data.get(building),
        _ => None,
    };
    let Some(PyJson::Dict(house)) = house else {
        return Ok(Compat::UNKNOWN);
    };
    let outage_type = match house.get("type") {
        Some(PyJson::Bool(b)) => Some(b.to_string()),
        Some(PyJson::Str(s)) if masked.as_ref().is_some_and(|m| m.holds(s)) => {
            return Err(lone_surrogate());
        }
        Some(PyJson::Str(s)) => Some(s.clone()),
        _ => None,
    };
    Ok(Compat {
        verified: true,
        outage_type,
    })
}

/// `self.auth.authorize_mutation(conn, client_id, token, scope)`: service_auth's `ServiceAuth`,
/// the trait subscription-import-rs declares, which service-auth-rs implements.
pub use subscription_import_rs::port::api::Authorize;

/// A new link as `BotSubscriptionCreate` carries it (validated by the route).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewSubscription {
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub building: String,
    pub label: String,
    pub enabled: bool,
}

/// `BotStore(manager, auth)`: the bot's view of the shared personal address list.
pub struct BotStore<A> {
    pub manager: Arc<AddressService>,
    pub auth: A,
    pub store: ClientStore,
    pub db: Arc<Database>,
    pub catalogs: Arc<CatalogCache>,
}

/// `catalogs` of one request: each source's catalogue read once.
pub type Catalogs = HashMap<String, Option<Arc<Catalog>>>;

fn guarded<R>(slot: &mut Option<BotError>, result: Result<R, BotError>) -> Result<R, PyError> {
    result.map_err(|e| match e {
        BotError::Py(e) => e,
        http => {
            *slot = Some(http);
            PyError::new("HTTPException", "")
        }
    })
}

impl<A: Authorize> BotStore<A> {
    /// Opens the client store (its schemas) on the manager's database and creates the interest
    /// table, as the original's constructor does.
    pub fn new(
        manager: Arc<AddressService>,
        auth: A,
        env: notifications_rs::port::api::Env,
        catalogs: Arc<CatalogCache>,
    ) -> Result<Self, PyError> {
        let store = ClientStore::with_env(Arc::clone(&manager.parent.db), env)?;
        let db = Arc::clone(&store.db);
        db.transaction(|conn| conn.execute(INTEREST_SCHEMA, []).map(drop).map_err(sql))?;
        Ok(BotStore {
            manager,
            auth,
            store,
            db,
            catalogs,
        })
    }

    /// `context(client_id, token, scope, write=..., schedules=...)`: `body` in a write
    /// transaction or on a read snapshot, after the scope is authorized again, with the client's
    /// allowed sources that are enabled and supported (DTEK addresses, or OE schedules).
    pub fn context<R>(
        &self,
        client: &str,
        token: &str,
        scope: &str,
        write: bool,
        schedules: bool,
        body: impl FnOnce(&Connection, &Sources) -> Result<R, BotError>,
    ) -> Result<R, BotError> {
        let mut http = None;
        let run = |conn: &Connection| {
            self.auth.authorize_mutation(conn, client, token, scope)?;
            let sources = self.sources(conn, client, schedules)?;
            guarded(&mut http, body(conn, &sources))
        };
        let result = if write {
            self.db.transaction(run)
        } else {
            self.db.snapshot_read(run)
        };
        result.map_err(|e| http.take().unwrap_or(BotError::Py(e)))
    }

    fn sources(
        &self,
        conn: &Connection,
        client: &str,
        schedules: bool,
    ) -> Result<Sources, PyError> {
        let query = "SELECT allowed_sources FROM integration_clients WHERE id=?";
        let row = fetch_one(conn, query, &[Value::Text(client.into())])?
            .ok_or_else(|| PyError::new("TypeError", "'NoneType' object is not subscriptable"))?;
        let allowed = match &row.0[0].1 {
            Value::Text(t) => py_value::loads(t).map_err(|e| match e {
                py_value::DecodeError::Json(message) => PyError::new("JSONDecodeError", message),
                py_value::DecodeError::Other(e) => e,
            })?,
            Value::Blob(b) => py_codecs::json::loads_bytes(b)?,
            other => {
                let message = format!(
                    "the JSON object must be str, bytes or bytearray, not {}",
                    cell(other)?.type_name()
                );
                return Err(PyError::new("TypeError", message));
            }
        };
        let known = self.manager.parent.sources();
        let mut out = Sources::new();
        for key in py_ops::iterate(&allowed)? {
            let key = key.as_ref();
            if matches!(key, PyValue::List(_) | PyValue::Dict(_)) {
                let message = format!("unhashable type: '{}'", key.type_name());
                return Err(PyError::new("TypeError", message));
            }
            let PyValue::Str(id) = key else { continue };
            let Some(source) = known.get(id).filter(|s| s.enabled) else {
                continue;
            };
            let dtek = source.adapter == "dtek"
                && self
                    .manager
                    .supported(id)
                    .map_err(|e| PyError::new(e.class, e.message))?;
            if dtek || schedules && source.adapter == "oe_outage" {
                out.insert(id.clone());
            }
        }
        Ok(out)
    }

    /// `source(source_id, sources)`: the source when the client may use it, else `KeyError`.
    pub fn source(&self, source_id: &str, sources: &Sources) -> Result<Source, PyError> {
        let missing = || key_error(&PyValue::Str(source_id.into()));
        if !sources.contains(source_id) {
            return Err(missing());
        }
        self.manager
            .parent
            .sources()
            .get(source_id)
            .cloned()
            .ok_or_else(missing)
    }

    /// `user(conn, telegram_id)`: the active account of a Telegram id (`KeyError`,
    /// `ClientDisabled`).
    pub fn user(&self, conn: &Connection, telegram_id: &PyValue) -> Result<Record, PyError> {
        let query = "SELECT id FROM client_users WHERE telegram_id=?";
        let row = fetch_one(conn, query, &[param(telegram_id)?])?
            .ok_or_else(|| key_error(telegram_id))?;
        ClientStore::active_in(conn, &cell(&row.0[0].1)?)
    }

    /// `public_user(user)`: the [`USER_FIELDS`] of an account.
    pub fn public_user(user: &Record) -> Result<Dict, PyError> {
        USER_FIELDS
            .iter()
            .map(|name| {
                let value = user
                    .get(*name)
                    .ok_or_else(|| key_error(&PyValue::Str((*name).into())))?;
                Ok(((*name).to_string(), value.clone()))
            })
            .collect()
    }

    fn user_id(user: &Record) -> Result<PyValue, PyError> {
        user.get("id")
            .cloned()
            .ok_or_else(|| key_error(&PyValue::Str("id".into())))
    }

    /// `link(conn, user, subscription_id, sources)`: the account's own link with its physical
    /// address, `KeyError` for another account's id or a source the client may not use.
    pub fn link(
        &self,
        conn: &Connection,
        user: &Record,
        subscription_id: &PyValue,
        sources: &Sources,
    ) -> Result<Row, PyError> {
        let params = [param(subscription_id)?, param(&Self::user_id(user)?)?];
        let row = fetch_one(conn, LINK_SQL, &params)?.ok_or_else(|| key_error(subscription_id))?;
        self.source(text(row.get("source_id")?)?, sources)?;
        Ok(row)
    }

    /// `view(conn, user, row, catalogs)`: the saved state of a link with its freshness, polling
    /// health, catalogue presence and Telegram compatibility metadata.
    pub fn view(
        &self,
        conn: &Connection,
        user: &Record,
        row: &Row,
        catalogs: &mut Catalogs,
    ) -> Result<Dict, PyError> {
        let names = ["source_id", "settlement", "street", "building"];
        let key = [
            row.get(names[0])?,
            row.get(names[1])?,
            row.get(names[2])?,
            row.get(names[3])?,
        ]
        .map(Clone::clone);
        let settings = self.manager.settings();
        let maximum = PyValue::Float(settings.integration_state_max_age_seconds);
        let reference = reference_settings(&settings);
        let (saved, projection, snapshot) =
            saved_address_state(conn, row, &maximum, &reference, self.manager.now())?;
        let source_id = text(&key[0])?.to_string();
        if !catalogs.contains_key(&source_id) {
            let source = self.manager.parent.sources().get(&source_id).cloned();
            let source = source.ok_or_else(|| key_error(&PyValue::Str(source_id.clone())))?;
            catalogs.insert(
                source_id.clone(),
                read_catalog(&self.catalogs, conn, &source)?,
            );
        }
        let catalog = catalogs.get(&source_id).cloned().flatten();
        let status = match (&catalog, &key[1], &key[2]) {
            (None, _, _) => "unknown",
            (Some(c), Value::Text(settlement), Value::Text(street))
                if c.get(settlement).is_some_and(|s| s.contains(street)) =>
            {
                "present"
            }
            _ => "missing",
        };
        let flag = |name: &str| row.get(name).map(truthy);
        let user_enabled = user.get("enabled").is_some_and(PyValue::truthy);
        let active = flag("enabled")?
            && flag("physical_enabled")?
            && !flag("physical_archived")?
            && user_enabled;
        let mut out = saved_dict(&saved)?;
        let last_error = match row.get("last_error")? {
            Value::Text(t) => Some(t.as_str()),
            Value::Null => None,
            _ if !active => None,
            other => {
                let message = format!(
                    "'{}' object has no attribute 'casefold'",
                    cell(other)?.type_name()
                );
                return Err(PyError::new("AttributeError", message));
            }
        };
        let health = Health {
            last_error,
            enabled: active,
            archived: false,
            connection: Some(conn),
        };
        if let Some(PyValue::Dict(data_status)) = out.get_mut("data_status") {
            let polled = self
                .manager
                .polling_health(
                    &source_id,
                    text(&key[1])?,
                    text(&key[2])?,
                    data_status,
                    &health,
                )
                .map_err(|e| PyError::new(e.class, e.message))?;
            data_status.extend(polled);
        }
        let id = cell(row.get("id")?)?;
        let mut view = Dict::from([
            ("id".into(), id.clone()),
            ("user_subscription_id".into(), id),
        ]);
        view.extend(out);
        for name in [
            "source_id",
            "settlement",
            "street",
            "building",
            "label",
            "created_at",
            "updated_at",
        ] {
            view.insert(name.into(), cell(row.get(name)?)?);
        }
        view.insert("enabled".into(), PyValue::Bool(flag("enabled")?));
        view.insert("monitoring_active".into(), PyValue::Bool(active));
        let presence = Dict::from([("status".into(), PyValue::Str(status.into()))]);
        view.insert("catalog_presence".into(), PyValue::Dict(presence));
        let compat = telegram_compat(conn, &key, projection.as_ref(), snapshot.as_ref())?;
        view.insert("telegram_compat".into(), compat.to_py());
        Ok(view)
    }

    /// `guard_admin(physical)`: 409 `admin_collection_paused` for an address an administrator
    /// manages and has paused or archived. `physical` is (`admin_managed`, `enabled`, `archived`).
    pub fn guard_admin(physical: Option<[&Value; 3]>) -> Result<(), BotError> {
        match physical {
            Some([managed, enabled, archived])
                if truthy(managed) && (!truthy(enabled) || truthy(archived)) =>
            {
                Err(http(409, "admin_collection_paused"))
            }
            _ => Ok(()),
        }
    }

    /// `create(conn, user, body, sources)`: link an exact cached address to the account. 201 and
    /// the view (also for an address it already links), or 202 and the `collection_pending`
    /// body while the catalogue or the house is not cached; 404 `street_not_found` or
    /// `building_not_found`, 409 from [`BotStore::guard_admin`], the quota's
    /// `AddressLimitReached`.
    pub fn create(
        &self,
        conn: &Connection,
        user: &Record,
        body: &NewSubscription,
        sources: &Sources,
    ) -> Result<(u16, Dict), BotError> {
        match self.create_step(conn, user, body, sources, false, false)? {
            CreateStep::Done(status, dict) => Ok((status, dict)),
            // INFALLIBLE: `defer_unprojected=false` and `live_confirmed=false` only produce `Done`.
            CreateStep::NeedsLive(pending) => Ok((202, pending)),
            CreateStep::NeedsPersist { .. } => Err(PyError::new(
                "RuntimeError",
                "unexpected persist step without live confirmation",
            )
            .into()),
        }
    }

    /// `create(conn, user, body, sources, defer_unprojected=..., live_confirmed=...)`:
    /// two-phase helper for `POST /telegram/users/{telegram_id}/subscriptions` so
    /// `address_subscriptions_only=True` never holds a SQLite transaction across live discovery.
    pub fn create_step(
        &self,
        conn: &Connection,
        user: &Record,
        body: &NewSubscription,
        sources: &Sources,
        defer_unprojected: bool,
        live_confirmed: bool,
    ) -> Result<CreateStep, BotError> {
        let source = self.source(&body.source_id, sources)?;
        let key = [
            &body.source_id,
            &body.settlement,
            &body.street,
            &body.building,
        ]
        .map(|s| Value::Text(s.clone()));
        let user_id = Self::user_id(user)?;
        let mut params = vec![param(&user_id)?];
        params.extend_from_slice(&key);
        let mut catalogs = Catalogs::new();
        if let Some(existing) = fetch_one(conn, EXISTING_SQL, &params)? {
            let row = self.link(conn, user, &cell(&existing.0[0].1)?, sources)?;
            return Ok(CreateStep::Done(
                201,
                self.view(conn, user, &row, &mut catalogs)?,
            ));
        }
        let PyValue::Int(id) = &user_id else {
            return Err(PyError::new(
                "TypeError",
                "an account id that is not an int is not carried",
            )
            .into());
        };
        let place = [
            body.source_id.as_str(),
            &body.settlement,
            &body.street,
            &body.building,
        ];
        ClientStore::check_quota_in(conn, id.saturating_i64(), place)?;
        let catalog = read_catalog(&self.catalogs, conn, &source)?;
        let mut pending = Dict::from([("code".into(), PyValue::Str("collection_pending".into()))]);
        for (name, value) in ["source_id", "settlement", "street", "building"]
            .iter()
            .zip(place)
        {
            pending.insert((*name).into(), PyValue::Str(value.into()));
        }
        pending.insert("reads_use_cache".into(), PyValue::Bool(true));
        let Some(catalog) = catalog else {
            return Ok(CreateStep::Done(202, pending));
        };
        if !catalog
            .get(&body.settlement)
            .is_some_and(|s| s.contains(&body.street))
        {
            return Err(http(404, "street_not_found"));
        }
        let projection = fetch_one(conn, PROJECTION_SQL, &key)?;
        let has_state = projection.as_ref().is_some_and(|p| p.0[0].1 != Value::Null);
        let blocked = user
            .get("telegram_blocked_at")
            .is_some_and(|v| *v != PyValue::Null);
        let enabled = body.enabled && !blocked;
        if !live_confirmed && !has_state {
            let mut hint = None;
            if self.manager.settings().group_lookup_enabled {
                let owned = [
                    &body.source_id,
                    &body.settlement,
                    &body.street,
                    &body.building,
                ]
                .map(Clone::clone);
                hint = group_lookup_rs::port::api::cached_group(
                    conn,
                    &owned,
                    Some(self.manager.now()),
                )?;
            }
            if hint.is_none() && defer_unprojected {
                let physical = fetch_one(conn, PHYSICAL_SQL, &key)?;
                if enabled {
                    let flags = match &physical {
                        Some(p) => Some([
                            p.get("admin_managed")?,
                            p.get("enabled")?,
                            p.get("archived")?,
                        ]),
                        None => None,
                    };
                    Self::guard_admin(flags)?;
                }
                return Ok(CreateStep::NeedsLive(pending));
            }
            let known_street = fetch_one(conn, KNOWN_STREET_SQL, &key[..3])?;
            if hint.is_none() && projection.is_none() && known_street.is_some() {
                return Err(http(404, "building_not_found"));
            }
            if hint.is_none() {
                return Ok(CreateStep::Done(202, pending));
            }
        }
        let physical = fetch_one(conn, PHYSICAL_SQL, &key)?;
        if enabled {
            let flags = match &physical {
                Some(p) => Some([
                    p.get("admin_managed")?,
                    p.get("enabled")?,
                    p.get("archived")?,
                ]),
                None => None,
            };
            Self::guard_admin(flags)?;
        }
        let at = Value::Text(iso(self.manager.now()));
        let physical_id = match &physical {
            None => {
                let mut values = key.to_vec();
                values.extend([at.clone(), at.clone()]);
                conn.execute(INSERT_PHYSICAL_SQL, params_from_iter(&values))
                    .map_err(sql)?;
                PyValue::Int(PyInt::Small(conn.last_insert_rowid()))
            }
            Some(p) => cell(p.get("id")?)?,
        };
        let values = [
            param(&user_id)?,
            param(&physical_id)?,
            Value::Text(body.label.clone()),
            Value::Integer(i64::from(enabled)),
            at.clone(),
            at,
        ];
        conn.execute(INSERT_LINK_SQL, params_from_iter(&values))
            .map_err(sql)?;
        let personal_id_num = conn.last_insert_rowid();
        let personal_id = PyValue::Int(PyInt::Small(personal_id_num));
        reconcile(conn, &physical_id, &self.store.env.utcnow)?;
        if live_confirmed
            && !has_state
            && let PyValue::Int(PyInt::Small(phys_num)) = &physical_id
            && let Some(active_physical) =
                fetch_one(conn, PHYSICAL_ACTIVE_SQL, &[Value::Integer(*phys_num)])?
            && truthy(active_physical.get("enabled")?)
            && !truthy(active_physical.get("archived")?)
        {
            return Ok(CreateStep::NeedsPersist {
                physical_id: *phys_num,
                personal_id: personal_id_num,
            });
        }
        let row = self.link(conn, user, &personal_id, sources)?;
        Ok(CreateStep::Done(
            201,
            self.view(conn, user, &row, &mut catalogs)?,
        ))
    }
}

/// The dict of a [`SavedState`] (`saved_address_state`'s first result), in its key order.
pub fn saved_dict(saved: &SavedState) -> Result<Dict, PyError> {
    let status = saved.freshness.data_status;
    let mut out = Dict::new();
    out.insert("address_id".into(), cell(&saved.address_id)?);
    out.insert("state".into(), saved.state.clone().unwrap_or(PyValue::Null));
    out.insert("observed_at".into(), cell(&saved.observed_at)?);
    out.insert("last_checked_at".into(), cell(&saved.last_checked_at)?);
    out.insert("is_stale".into(), PyValue::Bool(saved.freshness.is_stale));
    out.insert("availability".into(), cell(&saved.availability)?);
    let data_status = Dict::from([
        ("status".into(), PyValue::Str(status.as_str().into())),
        ("message".into(), PyValue::Str(status.message().into())),
    ]);
    out.insert("data_status".into(), PyValue::Dict(data_status));
    if let Some(reference) = &saved.schedule_fallback {
        out.insert("schedule_fallback".into(), reference.clone());
    }
    Ok(out)
}

impl<A: Authorize> ChangeStore for BotStore<A> {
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
        let run = |conn: &Connection, sources: &Sources| body(conn, sources).map_err(BotError::Py);
        BotStore::context(self, client, token, scope, false, schedules, run).map_err(|e| match e {
            BotError::Py(e) => e,
            // INFALLIBLE: `run` raises only Python errors.
            BotError::Http { .. } => PyError::new("HTTPException", e.to_string()),
        })
    }

    fn authorize_mutation(
        &self,
        conn: &Connection,
        client: &str,
        token: &str,
        scope: &str,
    ) -> Result<(), PyError> {
        self.auth.authorize_mutation(conn, client, token, scope)
    }

    fn change_signal(&self) -> &ChangeSignal {
        self.db.change_signal()
    }
}
