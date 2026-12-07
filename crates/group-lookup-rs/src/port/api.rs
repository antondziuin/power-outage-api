//! Kyiv group hints from the third-party YASNO proxy (`app/group_lookup.py`, GLOSSARY: Kyiv group
//! lookup): the exact-address check, the cached hint and its read, the cross-process reservation
//! and request budget in SQLite, the proxy requests over the [`LookupHttp`] trait and the checks
//! of every response. Never an observation of house power.

use db_rs::port::api::Database;
use indexmap::IndexMap;
use logs_rs::port::api::{ProviderRequest, RequestError};
use manual_group_override_rs::port::api::{GroupOverride, Key, cached_manual_group, is_digit};
use py_datetime::{Aware, Naive};
use py_httpx::Headers;
use py_value::{PyError, PyInt, PyValue};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

pub const PROXY_BASE: &str = "https://getnubergroupproxy.onrender.com";
pub const MAX_RESPONSE_BYTES: usize = 512 * 1024;
pub const LOOKUP_TIMEOUT_SECONDS: f64 = 15.0;
pub const REQUEST_INTERVAL_SECONDS: f64 = 1.0;
pub const NEGATIVE_CACHE_SECONDS: f64 = 3600.0;
pub const AUTOCOMPLETE_LIMIT: usize = 20;
pub const DISCOVERY_TIMEOUT_SECONDS: f64 = 45.0;
pub const KYIV_NAMES: [&str; 4] = ["", "Київ", "м. Київ", "м.Київ"];
/// The headers of the proxy client (`_client()`: also `timeout=15`, `follow_redirects=False`,
/// `trust_env=False`, and the required provider proxy of `http_client`).
pub const CLIENT_HEADERS: [(&str, &str); 3] = [
    ("Accept", "application/json"),
    ("Accept-Encoding", "identity"),
    ("User-Agent", "DTEK-Data-API/1.0"),
];
const KEY_COLUMNS: &str = "source_id=? AND settlement=? AND street=? AND building=?";
const LOG: &str = "dtek.group_lookup";
/// `_SCHEMA` after `MANUAL_OVERRIDE_SCHEMA`, byte for byte.
pub const SCHEMA: [&str; 2] = [
    "CREATE TABLE IF NOT EXISTS address_group_lookup_cache (
        source_id TEXT NOT NULL, settlement TEXT NOT NULL, street TEXT NOT NULL,
        building TEXT NOT NULL, group_code TEXT, checked_at TEXT, expires_at TEXT,
        last_attempted_at TEXT NOT NULL, next_allowed_at TEXT NOT NULL,
        last_error TEXT, reservation_token TEXT,
        PRIMARY KEY (source_id,settlement,street,building)
    )",
    "CREATE TABLE IF NOT EXISTS address_group_lookup_budget (
        name TEXT PRIMARY KEY, next_request_at REAL NOT NULL
    )",
];

/// Why a lookup or discovery failed: the original's exception.
#[derive(Clone, Debug, PartialEq)]
pub enum LookupError {
    /// `GroupLookupError` or its private subclasses `_NoExactMatch` / `_LookupAborted`.
    Lookup(&'static str, &'static str),
    /// An `httpx.HTTPError` (the class name and `str()`), `HTTPStatusError` included.
    Http(String, String),
    /// `TimeoutError` of an `asyncio.timeout` block.
    Timeout,
    /// Any other exception (`ValueError`, `OverflowError`, `sqlite3` classes, ...).
    Py(PyError),
}

const GROUP_LOOKUP_ERROR: &str = "GroupLookupError";
const NO_EXACT_MATCH: &str = "_NoExactMatch";
const LOOKUP_ABORTED: &str = "_LookupAborted";

impl LookupError {
    pub fn class(&self) -> &str {
        match self {
            Self::Lookup(class, _) => class,
            Self::Http(class, _) => class,
            Self::Timeout => "TimeoutError",
            Self::Py(e) => e.class,
        }
    }

    /// `str(exc)`.
    pub fn message(&self) -> &str {
        match self {
            Self::Lookup(_, message) => message,
            Self::Http(_, message) => message,
            Self::Timeout => "",
            Self::Py(e) => &e.message,
        }
    }

    /// `"Class: message"`.
    pub fn to_text(&self) -> String {
        format!("{}: {}", self.class(), self.message())
    }

    /// A `GroupLookupError` (any of its classes).
    pub fn is_lookup(&self) -> bool {
        matches!(self, Self::Lookup(..))
    }
}

impl From<PyError> for LookupError {
    fn from(e: PyError) -> Self {
        Self::Py(e)
    }
}

fn lookup_error(message: &'static str) -> LookupError {
    LookupError::Lookup(GROUP_LOOKUP_ERROR, message)
}

fn no_match(message: &'static str) -> LookupError {
    LookupError::Lookup(NO_EXACT_MATCH, message)
}

fn sql(e: rusqlite::Error) -> PyError {
    db_rs::port::api::sqlite_error(e)
}

fn text(s: &str) -> PyValue {
    PyValue::Str(s.to_string())
}

// ---------- time ----------

/// An instant as the original's datetimes hold it: UTC microseconds.
pub fn naive(at: jiff::Timestamp) -> Naive {
    // INFALLIBLE: a jiff timestamp lies within years 1..=9999; the epoch stands in otherwise.
    Naive::from_unix_us(at.as_microsecond()).unwrap_or(Naive(0))
}

/// `iso(dt)` of a UTC time: whole seconds, `+00:00`.
pub fn iso_of(at: Naive) -> String {
    let ((y, mo, d), (h, mi, s, _)) = (at.ymd(), at.time());
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}+00:00")
}

fn overflow() -> PyError {
    PyError::new("OverflowError", py_datetime::OUT_OF_RANGE)
}

/// `_datetime(text)`: `datetime.fromisoformat(text.replace("Z", "+00:00"))`, a naive time taken
/// as UTC, in UTC (`ValueError` for the parser, `OverflowError` out of range).
pub fn parse_time(text: &str) -> Result<Naive, PyError> {
    let (local, offset) = py_datetime::fromisoformat_checked(&text.replace('Z', "+00:00"))
        .map_err(|e| PyError::new("ValueError", e))?;
    local.checked_add(-offset.unwrap_or(0)).ok_or_else(overflow)
}

/// `_datetime(cell)` of a stored time: text is parsed, anything else has no `tzinfo`
/// (`AttributeError`, which every caller catches since b61fd9b).
fn cell_time(cell: &Value) -> Result<Naive, PyError> {
    let kind = match cell {
        Value::Text(t) => return parse_time(t),
        Value::Integer(_) => "int",
        Value::Real(_) => "float",
        Value::Blob(_) => "bytes",
        Value::Null => "NoneType",
    };
    let message = format!("'{kind}' object has no attribute 'tzinfo'");
    Err(PyError::new("AttributeError", message))
}

/// Whether a stored value is truthy (`if row[1]`).
fn truthy(cell: &Value) -> bool {
    match cell {
        Value::Null => false,
        Value::Integer(i) => *i != 0,
        Value::Real(x) => *x != 0.0,
        Value::Text(t) => !t.is_empty(),
        Value::Blob(b) => !b.is_empty(),
    }
}

/// `timedelta(seconds=x)` in microseconds (`modf`, the fraction rounded half to even).
fn delta_us(seconds: f64) -> Result<i64, PyError> {
    let whole = seconds.trunc();
    let us = whole * 1e6 + ((seconds - whole) * 1e6).round_ties_even();
    if !us.is_finite() || us.abs() >= 86_400e6 * 1e9 {
        return Err(PyError::new(
            "OverflowError",
            "cannot convert float to timedelta",
        ));
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "checked to be within a timedelta's range"
    )]
    Ok(us as i64)
}

fn plus(at: Naive, seconds: f64) -> Result<Naive, PyError> {
    at.checked_add(delta_us(seconds)?).ok_or_else(overflow)
}

/// Python's `max(a, b)` of floats: `a` unless `b > a`.
fn py_max(a: f64, b: f64) -> f64 {
    if b > a { b } else { a }
}

// ---------- the exact address ----------

/// `_supported(key)`: an exact Kyiv DTEK address: the settlement one of [`KYIV_NAMES`], street
/// and building non-empty, stripped, without control characters, at most 256 / 64 characters,
/// and a building with a digit that is not a placeholder.
pub fn supported(key: &Key) -> bool {
    let [source_id, settlement, street, building] = key;
    if source_id != "dtek-kyiv" || !KYIV_NAMES.contains(&settlement.as_str()) {
        return false;
    }
    for (value, limit) in [(street, 256), (building, 64)] {
        let bad = |c: char| (c as u32) < 32 || c as u32 == 127;
        if value.is_empty()
            || py_text::strip(value) != value.as_str()
            || value.chars().count() > limit
            || value.chars().any(bad)
        {
            return false;
        }
    }
    !["-", "—", "–", "?", "0"].contains(&building.as_str()) && building.chars().any(is_digit)
}

/// A hint as `cached_group` returns it: a proxy hint, or the manual override that supersedes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupHint {
    Proxy { group: String, checked_at: String },
    Manual(GroupOverride),
}

impl GroupHint {
    pub fn group(&self) -> &str {
        match self {
            Self::Proxy { group, .. } => group,
            Self::Manual(o) => &o.group,
        }
    }

    pub fn checked_at(&self) -> &str {
        match self {
            Self::Proxy { checked_at, .. } => checked_at,
            Self::Manual(o) => &o.checked_at,
        }
    }

    /// The original's dict (`_result`, or the manual override's).
    pub fn to_py(&self) -> PyValue {
        let Self::Proxy { group, checked_at } = self else {
            return match self {
                Self::Manual(o) => o.to_py(),
                Self::Proxy { .. } => PyValue::Null,
            };
        };
        let provenance: IndexMap<String, PyValue> = [
            ("kind", text("fallback")),
            ("name", text("YASNO proxy")),
            ("url", text(PROXY_BASE)),
            ("confirmed", PyValue::Bool(false)),
            ("checked_at", text(checked_at)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let pairs = [
            ("group", text(group)),
            ("provenance", PyValue::Dict(provenance)),
        ];
        PyValue::Dict(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }
}

fn is_group(code: &str) -> bool {
    let Some((major, minor)) = code.strip_prefix("GPV").and_then(|r| r.split_once('.')) else {
        return false;
    };
    let number = |s: &str| {
        s.starts_with(|c: char| ('1'..='9').contains(&c)) && s.bytes().all(|b| b.is_ascii_digit())
    };
    number(major) && number(minor)
}

fn key_params(key: &Key) -> [&str; 4] {
    [&key[0], &key[1], &key[2], &key[3]]
}

fn aware(at: Naive) -> Aware {
    Aware {
        local: at,
        offset: 0,
    }
}

fn manual(conn: &Connection, key: &Key, now: Naive) -> Result<Option<GroupOverride>, PyError> {
    cached_manual_group(conn, key, Some(aware(now)))
}

/// `cached_group(conn, key, now=...)`: a still valid hint inside the caller's read (no schema
/// change, no network): the manual override, else the cached proxy hint unless it is missing,
/// malformed, dated after `now` or expired. `now` is the clock when `None`.
pub fn cached_group(
    conn: &Connection,
    key: &Key,
    now: Option<jiff::Timestamp>,
) -> Result<Option<GroupHint>, PyError> {
    let now = naive(now.unwrap_or_else(jiff::Timestamp::now));
    cached_at(conn, key, now)
}

/// [`cached_group`] at a UTC time (`now` already through `_datetime`).
pub fn cached_group_at(
    conn: &Connection,
    key: &Key,
    now: Naive,
) -> Result<Option<GroupHint>, PyError> {
    cached_at(conn, key, now)
}

fn cached_at(conn: &Connection, key: &Key, now: Naive) -> Result<Option<GroupHint>, PyError> {
    if !supported(key) {
        return Ok(None);
    }
    if let Some(o) = manual(conn, key, now)? {
        return Ok(Some(GroupHint::Manual(o)));
    }
    let query = format!(
        "SELECT group_code,checked_at,expires_at FROM address_group_lookup_cache WHERE {KEY_COLUMNS}"
    );
    let row = conn.query_row(&query, key_params(key), |r| {
        Ok([r.get::<_, Value>(0)?, r.get(1)?, r.get(2)?])
    });
    let row = match row.optional() {
        Ok(row) => row,
        Err(e) => {
            let e = sql(e);
            if e.class == "OperationalError" && e.message.contains("no such table") {
                return Ok(None);
            }
            return Err(e);
        }
    };
    let Some([Value::Text(group), checked, expires]) = row else {
        return Ok(None);
    };
    if !is_group(&group) {
        return Ok(None);
    }
    // `except (TypeError, ValueError, AttributeError, OverflowError)` since b61fd9b.
    let caught = |_: PyError| Ok(None);
    let checked = match truthy(&checked).then(|| cell_time(&checked)).transpose() {
        Ok(t) => t,
        Err(e) => return caught(e),
    };
    let expires = match truthy(&expires).then(|| cell_time(&expires)).transpose() {
        Ok(t) => t,
        Err(e) => return caught(e),
    };
    match (checked, expires) {
        (Some(checked), Some(expires)) if checked <= now && expires > now => {
            Ok(Some(GroupHint::Proxy {
                group,
                checked_at: iso_of(checked),
            }))
        }
        _ => Ok(None),
    }
}

// ---------- the proxy ----------

/// One GET of the proxy: the URL with its query as httpx sends it, and [`CLIENT_HEADERS`].
#[derive(Clone, Debug)]
pub struct LookupRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

/// The head of a streamed response; the body is read chunk by chunk.
pub struct LookupResponse<B> {
    pub status: i64,
    /// The reason phrase of the status line, when the transport gives one.
    pub reason: Option<Vec<u8>>,
    pub headers: Headers,
    pub body: B,
}

/// A response body (`response.aiter_bytes()`); dropping it closes the response.
pub trait LookupBody: Send {
    /// The next chunk, `None` at the end; `Err` is an `httpx.HTTPError` (class, message).
    fn chunk(&mut self) -> impl Future<Output = Result<Option<Vec<u8>>, (String, String)>> + Send;
}

/// The HTTP layer (`httpx.AsyncClient.stream("GET", ...)` in the original).
pub trait LookupHttp: Sync {
    type Body: LookupBody;
    fn get(
        &self,
        request: LookupRequest,
    ) -> impl Future<Output = Result<LookupResponse<Self::Body>, (String, String)>> + Send;
}

/// `eligible()`: whether the background owner may still look up.
pub type Eligible = dyn Fn() -> bool + Send + Sync;

/// `request_pacer()`: an async context entered around each request (after the eligibility
/// check, before the shared budget) and left once the response is consumed, also on errors
/// and cancellation (`exit` runs from a drop guard).
pub trait RequestPacer: Sync {
    fn enter(&self) -> Pin<Box<dyn Future<Output = Result<(), LookupError>> + Send + '_>>;
    fn exit(&self);
    /// The exit once the request returned or raised: an error is what the context's exit
    /// raised, which replaces the request's result as in Python. A cancelled request (the
    /// future dropped) runs only `exit`.
    fn exit_checked(&self) -> Result<(), LookupError> {
        self.exit();
        Ok(())
    }
}

/// The settings the lookup reads (`group_lookup_enabled`, `..._cache_ttl_seconds`,
/// `..._retry_seconds`; config validates them).
#[derive(Clone, Copy, Debug)]
pub struct LookupSettings {
    pub enabled: bool,
    pub cache_ttl_seconds: f64,
    pub retry_seconds: f64,
}

impl Default for LookupSettings {
    fn default() -> Self {
        LookupSettings {
            enabled: true,
            cache_ttl_seconds: 604_800.0,
            retry_seconds: 900.0,
        }
    }
}

/// The module's time limits (constants there; tests and the harness shorten them).
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub lookup_timeout: f64,
    pub request_interval: f64,
    pub discovery_timeout: f64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            lookup_timeout: LOOKUP_TIMEOUT_SECONDS,
            request_interval: REQUEST_INTERVAL_SECONDS,
            discovery_timeout: DISCOVERY_TIMEOUT_SECONDS,
        }
    }
}

type Sleep = Arc<dyn Fn(f64) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// What the original takes from its module: the clock (`utcnow`), `uuid4().hex`, `asyncio.sleep`,
/// `record_provider_request` and the time limits.
#[derive(Clone)]
pub struct Env {
    /// `utcnow()` in UTC microseconds (a datetime's whole range, years 1 to 9999).
    pub clock: Arc<dyn Fn() -> Naive + Send + Sync>,
    pub token: Arc<dyn Fn() -> String + Send + Sync>,
    pub sleep: Sleep,
    pub record: Arc<dyn Fn(ProviderRequest) + Send + Sync>,
    pub limits: Limits,
}

/// `uuid4().hex` from the operating system's random bytes.
pub fn uuid4_hex() -> String {
    let mut bytes = [0u8; 16];
    // Without randomness the token is still unique enough to fence one owner (the clock).
    if getrandom::fill(&mut bytes).is_err() {
        bytes = jiff::Timestamp::now().as_nanosecond().to_le_bytes();
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn duration(seconds: f64) -> Duration {
    Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX)
}

impl Default for Env {
    fn default() -> Self {
        Env {
            clock: Arc::new(|| naive(jiff::Timestamp::now())),
            token: Arc::new(uuid4_hex),
            sleep: Arc::new(|s| Box::pin(tokio::time::sleep(duration(s)))),
            record: Arc::new(|r| {
                logs_rs::port::api::record_provider_request(r, None);
            }),
            limits: Limits::default(),
        }
    }
}

/// `asyncio.timeout(seconds)` around `run`.
async fn timeout<T>(
    seconds: f64,
    run: impl Future<Output = Result<T, LookupError>>,
) -> Result<T, LookupError> {
    tokio::time::timeout(duration(seconds), run)
        .await
        .map_err(|_| LookupError::Timeout)?
}

fn py_int(value: Option<&PyValue>) -> Option<&PyInt> {
    match value {
        Some(PyValue::Int(i)) => Some(i),
        _ => None,
    }
}

fn positive(i: &PyInt) -> bool {
    match i {
        PyInt::Small(v) => *v > 0,
        PyInt::Big(t) => !t.starts_with('-'),
    }
}

/// `_autocomplete(payload)`: a list of `{"name": str, "id": positive int}` with unique names and
/// ids, as `(name, id)` pairs.
pub fn autocomplete(payload: &PyValue) -> Result<Vec<(String, PyInt)>, LookupError> {
    let PyValue::List(items) = payload else {
        return Err(lookup_error("invalid autocomplete response"));
    };
    let mut out: Vec<(String, PyInt)> = Vec::new();
    for item in items {
        let name = match item.get("name") {
            Some(PyValue::Str(name)) if matches!(item, PyValue::Dict(_)) => name,
            _ => return Err(lookup_error("invalid autocomplete item")),
        };
        let Some(id) = py_int(item.get("id")).filter(|i| positive(i)) else {
            return Err(lookup_error("invalid autocomplete item"));
        };
        if out.iter().any(|(n, i)| n == name || i == id) {
            return Err(no_match("ambiguous autocomplete response"));
        }
        out.push((name.clone(), id.clone()));
    }
    Ok(out)
}

/// `_exact_id(payload, name)`: the id of the one item named exactly `name`.
pub fn exact_id(payload: &PyValue, name: &str) -> Result<PyInt, LookupError> {
    let matches: Vec<PyInt> = autocomplete(payload)?
        .into_iter()
        .filter(|(n, _)| n == name)
        .map(|(_, i)| i)
        .collect();
    match <[PyInt; 1]>::try_from(matches) {
        Ok([id]) => Ok(id),
        Err(_) => Err(no_match("no unambiguous exact address")),
    }
}

/// `_validate_delay(value)` of a number: finite, from 0 to 600.
pub fn validate_delay(value: f64) -> Result<(), PyError> {
    if value.is_finite() && (0.0..=600.0).contains(&value) {
        Ok(())
    } else {
        Err(PyError::new("ValueError", DELAY_ERROR))
    }
}

pub const DELAY_ERROR: &str = "request delay must be a finite number from 0 to 600 seconds";
pub const REFRESH_ERROR: &str = "refresh age must be a finite nonnegative number";
pub const IDS_ERROR: &str = "verified autocomplete IDs must be two positive integers";

/// The group in a `/api/group` payload that echoes the exact address and both ids.
pub fn group_of(
    payload: &PyValue,
    street: &str,
    building: &str,
    ids: (&PyInt, &PyInt),
) -> Result<String, LookupError> {
    let ok = match payload.get("ok") {
        Some(PyValue::Bool(ok)) if matches!(payload, PyValue::Dict(_)) => *ok,
        _ => return Err(lookup_error("invalid group response")),
    };
    if !ok {
        return Err(no_match("group unavailable"));
    }
    let same =
        |field: &str, want: &str| matches!(payload.get(field), Some(PyValue::Str(s)) if s == want);
    let same_id = |field: &str, want: &PyInt| py_int(payload.get(field)) == Some(want);
    if !same("street", street)
        || !same("house", building)
        || !same_id("streetId", ids.0)
        || !same_id("houseId", ids.1)
    {
        return Err(no_match("group address does not match"));
    }
    match (
        py_int(payload.get("group")),
        py_int(payload.get("subgroup")),
    ) {
        (Some(g), Some(s)) if positive(g) && positive(s) => Ok(format!("GPV{g}.{s}")),
        _ => Err(lookup_error("invalid group")),
    }
}

/// The arguments of `resolve` after the address.
#[derive(Default)]
pub struct ResolveOptions<'a> {
    pub refresh_after_seconds: Option<f64>,
    pub verified_ids: Option<(PyInt, PyInt)>,
    pub eligible: Option<&'a Eligible>,
    pub request_pacer: Option<&'a dyn RequestPacer>,
    pub request_delay_seconds: f64,
    /// The `ValueError` of an argument whose Python type the original refuses (a caller holding
    /// Python values sets it; it is raised where the argument checks run).
    pub refused: Option<PyError>,
}

/// The arguments of `discover_houses` after the street.
#[derive(Default)]
pub struct DiscoverOptions<'a> {
    pub eligible: Option<&'a Eligible>,
    pub request_pacer: Option<&'a dyn RequestPacer>,
    pub request_delay_seconds: f64,
    pub refused: Option<PyError>,
}

/// A discovered house: `{"id", "name"}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct House {
    pub id: PyInt,
    pub name: String,
}

/// Leaves the pacer's context when dropped.
struct Paced<'a>(Option<&'a dyn RequestPacer>);

impl Paced<'_> {
    /// Leaves the context after the request: the exit's error wins over the result.
    fn leave<T>(mut self, result: Result<T, LookupError>) -> Result<T, LookupError> {
        match self.0.take() {
            Some(pacer) => pacer.exit_checked().and(result),
            None => result,
        }
    }
}

impl Drop for Paced<'_> {
    fn drop(&mut self) {
        if let Some(pacer) = self.0 {
            pacer.exit();
        }
    }
}

/// How an owner that was cancelled mid-lookup releases its reservation (the original's
/// `except asyncio.CancelledError`).
struct Owner<'a, H: LookupHttp> {
    lookup: &'a KyivGroupLookup<H>,
    key: &'a Key,
    token: &'a str,
    abandon: bool,
    preserve_positive: bool,
    armed: bool,
}

impl<H: LookupHttp> Drop for Owner<'_, H> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let done = if self.abandon {
            self.lookup.abandon(self.key, self.token)
        } else {
            let retry = self.lookup.retry_seconds();
            self.lookup
                .finish(
                    self.key,
                    self.token,
                    None,
                    retry,
                    Some("cancelled"),
                    self.preserve_positive,
                )
                .map(drop)
        };
        if let Err(e) = done {
            log::warn!(target: LOG, "Kyiv backup group lookup: releasing a cancelled owner failed ({})", e.class);
        }
    }
}

/// `KyivGroupLookup`: persistent exact-match group lookup with cross-process reservations.
pub struct KyivGroupLookup<H> {
    pub db: Arc<Database>,
    settings: std::sync::Mutex<LookupSettings>,
    http: H,
    env: Env,
}

type Found = Result<Option<GroupHint>, LookupError>;

impl<H: LookupHttp> KyivGroupLookup<H> {
    /// `KyivGroupLookup(db, settings, transport=...)`: creates the tables in one transaction.
    pub fn new(
        db: Arc<Database>,
        settings: LookupSettings,
        http: H,
        env: Env,
    ) -> Result<Self, PyError> {
        db.transaction(|conn| {
            let schema = [
                manual_group_override_rs::port::api::MANUAL_OVERRIDE_SCHEMA,
                SCHEMA[0],
                SCHEMA[1],
            ];
            for statement in schema {
                conn.execute(statement, []).map_err(sql)?;
            }
            Ok(())
        })?;
        Ok(KyivGroupLookup {
            db,
            settings: std::sync::Mutex::new(settings),
            http,
            env,
        })
    }

    fn now(&self) -> Naive {
        (self.env.clock)()
    }

    /// `lookup.settings` as the lookup reads it (each read sees the current settings).
    pub fn settings(&self) -> LookupSettings {
        *self
            .settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `lookup.settings = settings` (`SourceService.update_proxy`).
    pub fn set_settings(&self, settings: LookupSettings) {
        *self
            .settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = settings;
    }

    fn retry_seconds(&self) -> f64 {
        py_max(1.0, self.settings().retry_seconds)
    }

    /// `cached(source_id, settlement, street, building)`: the hint request handlers may show.
    pub fn cached(&self, key: &Key) -> Result<Option<GroupHint>, PyError> {
        if !self.settings().enabled {
            return Ok(None);
        }
        let now = self.now();
        self.db.read(|conn| cached_at(conn, key, now))
    }

    /// `_reserve`: a new owner token, or the hint to return instead.
    fn reserve(
        &self,
        key: &Key,
        refresh_after: Option<f64>,
        reservation_seconds: f64,
    ) -> Result<(Option<String>, Option<GroupHint>), PyError> {
        let now = self.now();
        self.db.transaction(|conn| {
            let existing = cached_at(conn, key, now)?;
            if let Some(hint) = &existing {
                let checked = parse_time(hint.checked_at())?;
                let age = (now.0 - checked.0) as f64 / 1e6;
                let manual = manual(conn, key, now)?;
                if manual.is_some() || refresh_after.is_none_or(|r| age < r) {
                    return Ok((None, existing));
                }
            }
            let query = format!("SELECT next_allowed_at,reservation_token,last_error FROM address_group_lookup_cache WHERE {KEY_COLUMNS}");
            let row = conn.query_row(&query, key_params(key), |r| Ok([r.get::<_, Value>(0)?, r.get(1)?, r.get(2)?]));
            if let Some([next, token, error]) = row.optional().map_err(sql)? {
                match cell_time(&next) {
                    Ok(next) if next > now && (existing.is_none() || truthy(&token) || truthy(&error)) => {
                        return Ok((None, existing));
                    }
                    // Every parse failure, AttributeError included (since b61fd9b), is passed over.
                    _ => {}
                }
            }
            let token = (self.env.token)();
            let until = plus(now, py_max(self.retry_seconds(), reservation_seconds))?;
            let insert = "INSERT INTO address_group_lookup_cache
                   (source_id,settlement,street,building,last_attempted_at,next_allowed_at,reservation_token)
                   VALUES(?,?,?,?,?,?,?) ON CONFLICT(source_id,settlement,street,building)
                   DO UPDATE SET last_attempted_at=excluded.last_attempted_at,
                   next_allowed_at=excluded.next_allowed_at,reservation_token=excluded.reservation_token,
                   last_error=NULL";
            let [s, t, u, b] = key_params(key);
            conn.execute(insert, params![s, t, u, b, iso_of(now), iso_of(until), token]).map_err(sql)?;
            Ok((Some(token), None))
        })
    }

    /// `_request_slot`: the next slot of the shared proxy budget, waited for.
    pub async fn request_slot(&self) -> Result<(), LookupError> {
        let now = self.now().unix_us() as f64 / 1e6;
        let interval = self.env.limits.request_interval;
        let busy = self.env.limits.lookup_timeout;
        let scheduled = self.db.transaction(|conn| {
            let query =
                "SELECT next_request_at FROM address_group_lookup_budget WHERE name='proxy'";
            let row: Option<Value> = conn
                .query_row(query, [], |r| r.get(0))
                .optional()
                .map_err(sql)?;
            let stored = match row {
                None => now,
                Some(cell) => float_of(&cell)?,
            };
            let scheduled = py_max(now, stored);
            if scheduled - now >= busy {
                return Ok(Err(lookup_error("proxy request budget busy")));
            }
            let upsert =
                "INSERT INTO address_group_lookup_budget(name,next_request_at) VALUES('proxy',?)
                   ON CONFLICT(name) DO UPDATE SET next_request_at=excluded.next_request_at";
            conn.execute(upsert, [scheduled + interval]).map_err(sql)?;
            Ok(Ok(scheduled))
        })??;
        if scheduled > now {
            (self.env.sleep)(scheduled - now).await;
        }
        Ok(())
    }

    fn check_eligible(&self, eligible: Option<&Eligible>) -> Result<(), LookupError> {
        if !self.settings().enabled || eligible.is_some_and(|e| !e()) {
            return Err(LookupError::Lookup(
                LOOKUP_ABORTED,
                "lookup no longer eligible",
            ));
        }
        Ok(())
    }

    /// `_json`: the eligibility check, the caller's pacing, then one bounded request.
    async fn json(
        &self,
        path: &str,
        params: &[(&str, String)],
        eligible: Option<&Eligible>,
        pacer: Option<&dyn RequestPacer>,
    ) -> Result<PyValue, LookupError> {
        self.check_eligible(eligible)?;
        let paced = match pacer {
            Some(p) => {
                p.enter().await?;
                Paced(Some(p))
            }
            None => Paced(None),
        };
        let result = timeout(
            self.env.limits.lookup_timeout,
            self.request_json(path, params, eligible),
        )
        .await;
        paced.leave(result)
    }

    /// `_request_json`: budget, request, and the checks of the response head and body.
    async fn request_json(
        &self,
        path: &str,
        params: &[(&str, String)],
        eligible: Option<&Eligible>,
    ) -> Result<PyValue, LookupError> {
        self.check_eligible(eligible)?;
        self.request_slot().await?;
        self.check_eligible(eligible)?;
        let url = py_httpx::with_params(&format!("{PROXY_BASE}{path}"), params);
        let headers = CLIENT_HEADERS
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let request = LookupRequest {
            url: url.clone(),
            headers,
        };
        let mut response = self
            .http
            .get(request)
            .await
            .map_err(|(c, m)| LookupError::Http(c, m))?;
        let reason = py_httpx::response_reason(response.status, response.reason.as_deref());
        if let Some(message) =
            py_httpx::status_error(response.status, &reason, &url, &response.headers)
        {
            return Err(LookupError::Http("HTTPStatusError".into(), message));
        }
        let header = |name: &str| response.headers.get(name);
        let encoding =
            py_case::lower(&header("content-encoding").unwrap_or_else(|| "identity".into()));
        if !encoding.is_empty() && encoding != "identity" {
            return Err(lookup_error("compressed response"));
        }
        if let Some(length) = header("content-length") {
            let size =
                py_text::parse_int(&length).map_err(|_| lookup_error("invalid response size"))?;
            let size = size.saturating_i64();
            if size < 0 || size > MAX_RESPONSE_BYTES as i64 {
                return Err(lookup_error("response too large"));
            }
        }
        let content_type = header("content-type").unwrap_or_default();
        let essence = content_type.split(';').next().unwrap_or_default();
        if py_text::strip(&py_case::lower(essence)) != "application/json" {
            return Err(lookup_error("response is not JSON"));
        }
        let mut chunks = Vec::new();
        while let Some(chunk) = response
            .body
            .chunk()
            .await
            .map_err(|(c, m)| LookupError::Http(c, m))?
        {
            chunks.extend_from_slice(&chunk);
            if chunks.len() > MAX_RESPONSE_BYTES {
                return Err(lookup_error("response too large"));
            }
        }
        drop(response);
        match py_httpx::json(&chunks) {
            Ok(value) => Ok(value),
            // `except (UnicodeDecodeError, ValueError, RecursionError)` since b61fd9b.
            Err(e) if py_httpx::is_value_error(e.class) || e.class == "RecursionError" => {
                Err(lookup_error("invalid JSON"))
            }
            Err(e) => Err(LookupError::Py(e)),
        }
    }

    /// `discover_houses(source_id, settlement, street, ...)`: the street's exact id and the
    /// houses its bounded autocomplete gives (capped at 20; a capped first page is supplemented
    /// by ten digit queries), sorted by name.
    pub async fn discover_houses(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        options: DiscoverOptions<'_>,
    ) -> Result<(PyInt, Vec<House>), LookupError> {
        let place = |building: &str| [source_id, settlement, street, building].map(String::from);
        if !supported(&place("1")) {
            return Err(lookup_error("unsupported street"));
        }
        if let Some(e) = options.refused {
            return Err(e.into());
        }
        validate_delay(options.request_delay_seconds)?;
        let (eligible, pacer) = (options.eligible, options.request_pacer);
        self.check_eligible(eligible)?;
        let mut houses: Vec<House> = Vec::new();
        let mut add = |payload: PyValue| -> Result<usize, LookupError> {
            let items = autocomplete(&payload)?;
            if items.len() > AUTOCOMPLETE_LIMIT {
                return Err(lookup_error("unexpected autocomplete size"));
            }
            for (name, id) in &items {
                if !supported(&place(name)) {
                    return Err(lookup_error("invalid house name"));
                }
                let clash = |h: &House| (h.name == *name) != (h.id == *id);
                if houses.iter().any(clash) {
                    return Err(lookup_error("ambiguous house autocomplete"));
                }
                if !houses.iter().any(|h| h.name == *name) {
                    houses.push(House {
                        id: id.clone(),
                        name: name.clone(),
                    });
                }
            }
            Ok(items.len())
        };
        let limit = self.env.limits.discovery_timeout + options.request_delay_seconds * 12.0;
        let street_id = timeout(limit, async {
            let streets = self
                .json(
                    "/api/streets",
                    &[("q", street.to_string())],
                    eligible,
                    pacer,
                )
                .await?;
            let street_id = exact_id(&streets, street)?;
            let query = |q: &str| [("streetId", street_id.to_string()), ("q", q.to_string())];
            let first = add(self
                .json("/api/houses", &query(""), eligible, pacer)
                .await?)?;
            if first >= AUTOCOMPLETE_LIMIT {
                for digit in "0123456789".chars() {
                    add(self
                        .json("/api/houses", &query(&digit.to_string()), eligible, pacer)
                        .await?)?;
                }
            }
            Ok(street_id)
        })
        .await?;
        self.check_eligible(eligible)?;
        houses.sort_by(|a, b| a.name.cmp(&b.name));
        Ok((street_id, houses))
    }

    /// `_lookup`: the exact street and house ids (unless verified), then the group.
    async fn lookup(
        &self,
        key: &Key,
        verified_ids: Option<&(PyInt, PyInt)>,
        eligible: Option<&Eligible>,
        pacer: Option<&dyn RequestPacer>,
    ) -> Result<String, LookupError> {
        let (street, building) = (&key[2], &key[3]);
        let (street_id, house_id) = match verified_ids {
            Some((s, h)) => (s.clone(), h.clone()),
            None => {
                let streets = self
                    .json("/api/streets", &[("q", street.clone())], eligible, pacer)
                    .await?;
                let street_id = exact_id(&streets, street)?;
                let query = [("streetId", street_id.to_string()), ("q", building.clone())];
                let house_id = exact_id(
                    &self.json("/api/houses", &query, eligible, pacer).await?,
                    building,
                )?;
                (street_id, house_id)
            }
        };
        let query = [("street", street.clone()), ("house", building.clone())];
        let payload = self.json("/api/group", &query, eligible, pacer).await?;
        group_of(&payload, street, building, (&street_id, &house_id))
    }

    /// `_finish`: store the outcome under the owner's token; the manual override, or the new
    /// hint, is the result.
    fn finish(
        &self,
        key: &Key,
        token: &str,
        group: Option<&str>,
        delay: f64,
        error: Option<&str>,
        preserve_positive: bool,
    ) -> Result<Option<GroupHint>, PyError> {
        let now = self.now();
        let [s, t, u, b] = key_params(key);
        let next = iso_of(plus(now, delay)?);
        let found = self.db.transaction(|conn| {
            if group.is_none() && preserve_positive {
                let query = format!("SELECT 1 FROM address_group_lookup_cache WHERE {KEY_COLUMNS}");
                let old = conn.query_row(&query, key_params(key), |_| Ok(())).optional().map_err(sql)?;
                let hint = cached_at(conn, key, now)?;
                if old.is_some() && hint.is_some() {
                    let update = format!("UPDATE address_group_lookup_cache SET next_allowed_at=?,last_error=?,reservation_token=NULL
                            WHERE {KEY_COLUMNS} AND reservation_token=?");
                    conn.execute(&update, params![next, error, s, t, u, b, token]).map_err(sql)?;
                    return Ok(None);
                }
            }
            let update = format!("UPDATE address_group_lookup_cache SET group_code=?,checked_at=?,expires_at=?,
                    next_allowed_at=?,last_error=?,reservation_token=NULL
                    WHERE {KEY_COLUMNS} AND reservation_token=?");
            let (checked, expires) = match group {
                Some(_) => (Some(iso_of(now)), Some(next.clone())),
                None => (None, None),
            };
            let updated = conn.execute(&update, params![group, checked, expires, next, error, s, t, u, b, token]).map_err(sql)?;
            let manual = manual(conn, key, now)?;
            Ok(Some((updated, manual)))
        })?;
        let Some((updated, manual)) = found else {
            return Ok(None);
        };
        if let Some(o) = manual {
            return Ok(Some(GroupHint::Manual(o)));
        }
        Ok(group.filter(|_| updated > 0).map(|g| GroupHint::Proxy {
            group: g.to_string(),
            checked_at: iso_of(now),
        }))
    }

    /// `_abandon`: release an interrupted owner, keeping a previous hint and retry penalty.
    fn abandon(&self, key: &Key, token: &str) -> Result<(), PyError> {
        let now = iso_of(self.now());
        let [s, t, u, b] = key_params(key);
        let update = format!(
            "UPDATE address_group_lookup_cache SET reservation_token=NULL,
                    next_allowed_at=CASE WHEN expires_at>? THEN expires_at ELSE ? END
                    WHERE {KEY_COLUMNS} AND reservation_token=?"
        );
        self.db.transaction(|conn| {
            conn.execute(&update, params![now, now, s, t, u, b, token])
                .map(drop)
                .map_err(sql)
        })
    }

    fn report(
        &self,
        key: &Key,
        started: Naive,
        status: &str,
        reason: String,
        error: Option<&LookupError>,
        code: Option<&str>,
    ) {
        let elapsed = (self.now().0 - started.0) as f64 / 1e6 * 1000.0;
        let mut request = ProviderRequest::new(&key[0], "group_lookup", "http");
        request.channel = "fallback".into();
        request.attempt = Some("1/1".into());
        request.status = status.into();
        request.duration_ms = Some(elapsed);
        request.target = format!("{}, {}", key[2], key[3]);
        request.reason = Some(reason);
        request.error = error.map(|e| RequestError::Exception {
            name: e.class().to_string(),
            message: e.message().to_string(),
            error_code: None,
        });
        request.error_code = code.map(String::from);
        (self.env.record)(request);
    }

    fn still_eligible(&self, eligible: Option<&Eligible>) -> bool {
        self.settings().enabled && eligible.is_none_or(|e| e())
    }

    /// `resolve(source_id, settlement, street, building, ...)`: the hint of an exact house,
    /// optionally refreshing an old positive hint; `None` when the lookup is off, the address
    /// is not exact, the owner stopped being eligible, or the proxy gave no exact group.
    pub async fn resolve(&self, key: &Key, options: ResolveOptions<'_>) -> Found {
        let (eligible, pacer) = (options.eligible, options.request_pacer);
        if !self.settings().enabled || !supported(key) || eligible.is_some_and(|e| !e()) {
            return Ok(None);
        }
        if let Some(e) = options.refused {
            return Err(e.into());
        }
        let refresh = options.refresh_after_seconds;
        if refresh.is_some_and(|r| !r.is_finite() || r < 0.0) {
            return Err(PyError::new("ValueError", REFRESH_ERROR).into());
        }
        if let Some((s, h)) = &options.verified_ids
            && !(positive(s) && positive(h))
        {
            return Err(PyError::new("ValueError", IDS_ERROR).into());
        }
        validate_delay(options.request_delay_seconds)?;
        let calls = if options.verified_ids.is_some() {
            1.0
        } else {
            3.0
        };
        let deadline = self.env.limits.lookup_timeout + options.request_delay_seconds * calls;
        let (token, existing) = self.reserve(key, refresh, deadline + 1.0)?;
        let Some(token) = token else {
            return Ok(existing);
        };
        let started = self.now();
        let mut owner = Owner {
            lookup: self,
            key,
            token: &token,
            abandon: eligible.is_some(),
            preserve_positive: refresh.is_some(),
            armed: true,
        };
        let ids = options.verified_ids.as_ref();
        let outcome = timeout(deadline, async {
            let group = self.lookup(key, ids, eligible, pacer).await?;
            self.check_eligible(eligible)?;
            Ok(group)
        })
        .await;
        owner.armed = false;
        let preserve = refresh.is_some();
        let failure = match outcome {
            Ok(group) => {
                let ttl = py_max(1.0, self.settings().cache_ttl_seconds);
                let reason = format!("Визначено резервну чергу будинку через YASNO: {group}");
                self.report(key, started, "ok", reason, None, None);
                return Ok(self.finish(key, &token, Some(&group), ttl, None, false)?);
            }
            Err(e) => e,
        };
        let class = failure.class().to_string();
        let caught = failure.is_lookup()
            || matches!(failure, LookupError::Http(..) | LookupError::Timeout)
            || ["ValueError", "OverflowError"].contains(&class.as_str());
        if class == LOOKUP_ABORTED {
            self.abandon(key, &token)?;
            return Ok(None);
        }
        if !caught {
            return Err(failure);
        }
        if !self.still_eligible(eligible) {
            self.abandon(key, &token)?;
            return Ok(None);
        }
        if class == NO_EXACT_MATCH {
            let reason =
                "Резервний пошук черги YASNO: точного збігу адреси не знайдено".to_string();
            self.report(
                key,
                started,
                "error",
                reason,
                Some(&failure),
                Some("NO_EXACT_MATCH"),
            );
            return Ok(self.finish(
                key,
                &token,
                None,
                NEGATIVE_CACHE_SECONDS,
                Some("no exact match"),
                preserve,
            )?);
        }
        log::info!(target: LOG, "Kyiv backup group lookup failed ({class})");
        let reason = "Резервний пошук черги YASNO не вдався".to_string();
        self.report(key, started, "error", reason, Some(&failure), None);
        Ok(self.finish(
            key,
            &token,
            None,
            self.retry_seconds(),
            Some("lookup unavailable"),
            preserve,
        )?)
    }
}

/// `float(cell)` of a stored budget time.
fn float_of(cell: &Value) -> Result<f64, PyError> {
    match cell {
        Value::Real(x) => Ok(*x),
        #[expect(clippy::cast_precision_loss, reason = "float(int) rounds the same way")]
        Value::Integer(i) => Ok(*i as f64),
        Value::Text(t) => py_text::parse_float(t).map_err(|_| {
            PyError::new(
                "ValueError",
                format!("could not convert string to float: {}", py_text::repr(t)),
            )
        }),
        Value::Null => Err(PyError::new(
            "TypeError",
            "float() argument must be a string or a real number, not 'NoneType'",
        )),
        Value::Blob(b) => {
            let text = std::str::from_utf8(b).ok().filter(|t| t.is_ascii());
            let fail = || {
                let shown = format!("could not convert string to float: {}", bytes_repr(b));
                PyError::new("ValueError", shown)
            };
            text.and_then(|t| py_text::parse_float(t).ok())
                .ok_or_else(fail)
        }
    }
}

/// `repr(bytes)`.
fn bytes_repr(data: &[u8]) -> String {
    let quote = if data.contains(&b'\'') && !data.contains(&b'"') {
        '"'
    } else {
        '\''
    };
    let mut out = format!("b{quote}");
    for &c in data {
        match c {
            b'\\' => out.push_str("\\\\"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            c if char::from(c) == quote => out.push_str(&format!("\\{quote}")),
            0x20..=0x7e => out.push(char::from(c)),
            _ => out.push_str(&format!("\\x{c:02x}")),
        }
    }
    out.push(quote);
    out
}
