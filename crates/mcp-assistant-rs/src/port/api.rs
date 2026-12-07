//! Read-only assistant tools with a signed, short-lived Telegram identity (`app/mcp_assistant.py`).
//!
//! The bot signs the authenticated sender and role; [`verify_context`] checks that signature
//! and the claims, and [`McpAssistantReader`] answers the tools for that principal over an
//! `McpReader`. The wall clock is a parameter `now` (the original's `datetime.now` and
//! `time.time`); the statistics failure log uses `McpAssistantReader::monotonic`.

use address_model_rs::port::api::{At, current_schedule_state};
use address_state_view_rs::port::api::freshness_metadata;
use base64::Engine;
use hmac::{Hmac, Mac};
use indexmap::IndexMap;
use jiff::Timestamp;
use mcp_address_lookup_rs::port::api::{Error, Lookup};
use mcp_building_stats_rs::port::api::{DEFINITION, Diagnostics, Probes, Scan};
use mcp_data_rs::port::api::{McpReader, integer};
use num_bigint::BigInt;
use py_datetime::{Aware, Zone};
use py_json::{JsonError, PyJson};
use py_value::{PyInt, PyValue};
use scraper_rs::port::api::source_tz;
use sha2::{Digest, Sha256};
use sources_rs::port::api::Source;
use std::cmp::Ordering;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

pub type Dict = IndexMap<String, PyValue>;

pub const MAX_SQL_INT: i64 = i64::MAX;
const IDENTITY: &str = "Invalid assistant identity";
const STATS_PHASES: &str =
    "snapshot street_checks house_heads history_metadata history_body orphan_head_body result";
const STATS_REASONS: &str = "time bytes responses buildings heads streets pending_bytes response_size sqlite_interrupt capacity";
const STATS_SQLITE_ERRORS: &str = "SQLITE_INTERRUPT SQLITE_TOOBIG SQLITE_BUSY SQLITE_LOCKED SQLITE_CORRUPT SQLITE_IOERR SQLITE_AUTH SQLITE_NOMEM SQLITE_ERROR SQLITE_NOTADB";
pub const ACTIVE_SQL: &str = "SELECT id,enabled FROM client_users WHERE telegram_id=?";
pub const LATEST_SQL: &str = "SELECT s.source_id,s.id,s.fetched_at,s.source_update FROM snapshots s\n            WHERE s.id=(SELECT MAX(x.id) FROM snapshots x WHERE x.source_id=s.source_id)";
pub const CHECKED_SQL: &str =
    "SELECT source_id,MAX(finished_at) AS checked_at FROM poll_runs WHERE ok=1 GROUP BY source_id";
pub const SCHEDULE_SQL: &str = "SELECT id,fetched_at,source_update,fact_json,preset_json,flags_json,messages_json FROM snapshots\n            WHERE source_id=? ORDER BY id DESC LIMIT 1";
pub const SOURCE_CHECKED_SQL: &str =
    "SELECT MAX(finished_at) AS checked_at FROM poll_runs WHERE source_id=? AND ok=1";
pub const LINKS_SQL: &str = "SELECT c.id AS subscription_id,c.label,c.enabled,a.id AS address_subscription_id,\n            a.source_id,a.settlement,a.street,a.building,a.archived,a.last_checked_at,a.last_error,\n            p.address_id,p.state_json AS projection_state,p.last_checked_at AS projection_checked,\n            p.updated_at AS projection_observed,p.is_stale,p.availability,\n            s.state_json AS snapshot_state,s.observed_at AS snapshot_observed\n            FROM client_subscriptions c JOIN client_users u ON u.id=c.user_id\n            JOIN address_subscriptions a ON a.id=c.address_subscription_id\n            LEFT JOIN integration_addresses p ON p.source_id=a.source_id AND p.settlement=a.settlement\n                AND p.street=a.street AND p.building=a.building\n            LEFT JOIN address_snapshots s ON s.id=(SELECT x.id FROM address_snapshots x\n                WHERE x.source_id=a.source_id AND x.subscription_id=a.id ORDER BY x.id DESC LIMIT 1)\n            WHERE u.enabled=1";
pub const HISTORY_SQL: &str = "SELECT e.id,e.observed_at,e.kind,e.message,e.line_id,e.old_value_json,e.new_value_json\n            FROM address_events e JOIN address_subscriptions a ON a.id=e.subscription_id AND a.source_id=e.source_id\n            JOIN client_subscriptions c ON c.address_subscription_id=a.id JOIN client_users u ON u.id=c.user_id\n            WHERE c.id=? AND u.enabled=1";
pub const COUNTS_SQL: &str = "SELECT (SELECT COUNT(*) FROM client_users) AS users,\n            (SELECT COUNT(*) FROM client_subscriptions) AS personal_addresses,\n            (SELECT COUNT(*) FROM address_subscriptions) AS tracked_addresses";
pub const POLLS_SQL: &str = "SELECT p.source_id,p.started_at,p.finished_at,p.ok,p.duration_ms,p.error\n            FROM poll_runs p WHERE p.id=(SELECT MAX(x.id) FROM poll_runs x WHERE x.source_id=p.source_id)";
const SCHEDULE_NOTICE: &str = "Published group schedules are plans, not confirmed house electricity. Never infer current supply from a missing day.";
const LINKS_NOTICE: &str =
    "Only saved personal links are returned. Use the bot's address setup flow to add an address.";
const STATE_KEYS: &str = "address_available building_scope address source_update outage lines summary provider_flags schedule_applicable schedule_status schedule_source";
const GENERIC_TOOLS: &str = "list_databases list_tables describe_table read_rows query";

fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_string())
}

fn int(n: i64) -> PyValue {
    PyValue::Int(PyInt::Small(n))
}

fn fields<'a>(items: impl IntoIterator<Item = (&'a str, PyValue)>) -> Dict {
    items.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn dict<'a>(items: impl IntoIterator<Item = (&'a str, PyValue)>) -> PyValue {
    PyValue::Dict(fields(items))
}

/// `text or None`.
fn or_none(text: &str) -> PyValue {
    match text.is_empty() {
        true => PyValue::Null,
        false => s(text),
    }
}

fn value_error(message: &str) -> Error {
    Error::new("ValueError", message)
}

fn clone(value: &PyValue) -> PyValue {
    value.clone()
}

/// The tool definitions of the original (`ASSISTANT_TOOLS`, `ADMIN_OVERVIEW_TOOL`,
/// `ADMIN_BUILDING_STATS_TOOL`), with the original's texts and key order.
static TOOLS: LazyLock<Dict> = LazyLock::new(|| {
    let tools = py_value::loads(include_str!("api/tools.json"));
    tools
        .ok()
        .and_then(|t| t.into_dict().ok())
        .unwrap_or_default()
});

/// `ASSISTANT_TOOLS`.
pub fn assistant_tools() -> PyValue {
    TOOLS.get("assistant").map_or(PyValue::Null, clone)
}

/// `ADMIN_OVERVIEW_TOOL`.
pub fn admin_overview_tool() -> PyValue {
    TOOLS.get("overview").map_or(PyValue::Null, clone)
}

/// `ADMIN_BUILDING_STATS_TOOL`.
pub fn admin_building_stats_tool() -> PyValue {
    TOOLS.get("building_stats").map_or(PyValue::Null, clone)
}

/// `AssistantPrincipal(telegram_id, role)`: the verified sender and role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssistantPrincipal {
    pub telegram_id: i64,
    pub role: String,
}

impl AssistantPrincipal {
    /// `principal.admin`.
    pub fn admin(&self) -> bool {
        self.role == "admin"
    }
}

/// `_unbase64(value)`: unpadded URL-safe base64 of 1 to 2048 characters.
pub fn unbase64(value: &str) -> Result<Vec<u8>, Error> {
    let shape = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if value.is_empty() || value.chars().count() > 2048 || !value.chars().all(shape) {
        return Err(value_error(IDENTITY));
    }
    if value.len() % 4 == 1 {
        let message = format!(
            "Invalid base64-encoded string: number of data characters ({}) cannot be 1 more than a multiple of 4",
            value.len()
        );
        return Err(Error::new("Error", message));
    }
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone),
    );
    engine.decode(value).map_err(|_| value_error(IDENTITY))
}

/// `text.encode("ascii")`, with CPython's `UnicodeEncodeError` text.
pub fn ascii(text: &str) -> Result<&[u8], Error> {
    let chars: Vec<char> = text.chars().collect();
    let Some(start) = chars.iter().position(|c| !c.is_ascii()) else {
        return Ok(text.as_bytes());
    };
    let end = start + chars[start..].iter().take_while(|c| !c.is_ascii()).count();
    let message = match end - start {
        1 => format!(
            "'ascii' codec can't encode character {} in position {start}: ordinal not in range(128)",
            escaped(chars[start])
        ),
        _ => format!(
            "'ascii' codec can't encode characters in position {start}-{}: ordinal not in range(128)",
            end - 1
        ),
    };
    Err(Error::new("UnicodeEncodeError", message))
}

/// A character as `UnicodeEncodeError` shows it: `'\xe9'`, `'й'`, `'\U0001f600'`.
fn escaped(c: char) -> String {
    let (n, bs) = (u32::from(c), char::from(92u8));
    match n {
        0..=0xff => format!("'{bs}x{n:02x}'"),
        0x100..=0xffff => format!("'{bs}u{n:04x}'"),
        _ => format!("'{bs}U{n:08x}'"),
    }
}

/// `int > float` and the like, exactly (`None` for NaN).
fn cmp_int_float(i: &BigInt, x: f64) -> Option<Ordering> {
    if x.is_nan() {
        return None;
    }
    if x.is_infinite() {
        return Some(if x > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    let whole = x.trunc();
    // INFALLIBLE: a finite float's integer part is an exact integer.
    let whole_int: BigInt = format!("{whole:.0}").parse().unwrap_or_default();
    Some(
        i.cmp(&whole_int)
            .then_with(|| 0.0_f64.partial_cmp(&(x - whole)).unwrap_or(Ordering::Equal)),
    )
}

/// The signed claims of an assistant context, before the clock is consulted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claims {
    pub principal: AssistantPrincipal,
    pub iat: BigInt,
    pub exp: BigInt,
}

impl Claims {
    /// `not (claims["iat"] > now + 30 or claims["exp"] <= now)`.
    pub fn fresh(&self, now: f64) -> bool {
        cmp_int_float(&self.iat, now + 30.0) != Some(Ordering::Greater)
            && cmp_int_float(&self.exp, now).is_none_or(|o| o == Ordering::Greater)
    }
}

/// `verify_context(token, encoded, signature, now=now)`: only application-generated context,
/// independently of model input. `now` is `time.time()` (an `int` or `float` in seconds).
pub fn verify_context(
    token: &str,
    encoded: &str,
    signature: &str,
    now: f64,
) -> Result<AssistantPrincipal, Error> {
    let claims = verify_claims(token, encoded, signature)?;
    match claims.fresh(now) {
        true => Ok(claims.principal),
        false => Err(value_error(EXPIRED)),
    }
}

const EXPIRED: &str = "Invalid or expired assistant identity";

/// Everything `verify_context` checks but the time: the signature, the claims' JSON and
/// their types and ranges.
pub fn verify_claims(token: &str, encoded: &str, signature: &str) -> Result<Claims, Error> {
    let signed = unbase64(signature)?;
    let key = Sha256::digest(ascii(token)?);
    // INFALLIBLE: HMAC takes a key of any length.
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("an HMAC key");
    mac.update(ascii(encoded)?);
    if mac.verify_slice(&signed).is_err() {
        return Err(value_error(IDENTITY));
    }
    let claims = claims(encoded).map_err(|_| value_error(IDENTITY))?;
    let invalid = || value_error(EXPIRED);
    let PyJson::Dict(ref claims) = claims else {
        return Err(invalid());
    };
    let names = ["v", "telegram_id", "role", "iat", "exp"];
    if claims.len() != 5 || !names.iter().all(|n| claims.contains_key(*n)) {
        return Err(invalid());
    }
    let int_of = |name: &str| match &claims[name] {
        PyJson::Int(text) => text.parse::<BigInt>().ok(),
        _ => None,
    };
    let (v, telegram_id, iat, exp) = (
        int_of("v"),
        int_of("telegram_id"),
        int_of("iat"),
        int_of("exp"),
    );
    let one = BigInt::from(1);
    let telegram_ok = telegram_id
        .as_ref()
        .is_some_and(|t| *t >= one && *t < (BigInt::from(1) << 52));
    let role = match &claims["role"] {
        PyJson::Str(role) if role == "user" || role == "admin" => Some(role.clone()),
        _ => None,
    };
    let (Some(v), Some(telegram_id), Some(role), Some(iat), Some(exp)) =
        (v, telegram_id.filter(|_| telegram_ok), role, iat, exp)
    else {
        return Err(invalid());
    };
    let span = &exp - &iat;
    if v != one || span <= BigInt::from(0) || span > BigInt::from(120) {
        return Err(invalid());
    }
    let telegram_id = i64::try_from(telegram_id).unwrap_or(0);
    Ok(Claims {
        principal: AssistantPrincipal { telegram_id, role },
        iat,
        exp,
    })
}

/// `json.loads(_unbase64(encoded), object_pairs_hook=_unique)`.
fn claims(encoded: &str) -> Result<PyJson, Error> {
    let raw = unbase64(encoded)?;
    let text = py_codecs::decode(&raw, py_codecs::detect_encoding(&raw))
        .map_err(|m| Error::new("UnicodeDecodeError", m))?;
    let mut unique = |pairs: py_json::Pairs| {
        let mut out = std::collections::BTreeMap::new();
        for (key, value) in pairs {
            if out.insert(key, value).is_some() {
                return Err(JsonError {
                    class: "ValueError",
                    message: IDENTITY.into(),
                });
            }
        }
        Ok(PyJson::Dict(out))
    };
    py_json::loads_with_pairs_hook(&text, &mut unique).map_err(|e| Error::new(e.class, e.message))
}

/// `_stats_failure_logged_at` and `_stats_failure_suppressed`, under `_stats_failure_lock`.
static STATS_FAILURES: Mutex<(f64, i64)> = Mutex::new((f64::NEG_INFINITY, 0));

/// Forget the logged failure and the suppressed count (a fresh process).
pub fn reset_stats_log() {
    *STATS_FAILURES
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = (f64::NEG_INFINITY, 0);
}

/// `_log_building_stats_failure(value)`: the warning message for a failed scan's bounded
/// metrics, at most one a minute (`monotonic` is `time.monotonic()`); `None` when nothing is
/// logged.
pub fn log_building_stats_failure(value: &PyValue, monotonic: f64) -> Option<String> {
    let PyValue::Dict(value) = value else {
        return None;
    };
    if !matches!(value.get("ok"), Some(PyValue::Bool(false))) {
        return None;
    }
    let suppressed = {
        let mut state = STATS_FAILURES
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if monotonic - state.0 < 60.0 {
            state.1 = (state.1 + 1).min(1_000_000_000);
            return None;
        }
        let suppressed = state.1;
        *state = (monotonic, 0);
        suppressed
    };
    let numeric = |item: Option<&PyValue>| match item {
        Some(PyValue::Int(PyInt::Small(i))) if (0..1_000_000_000_000_000).contains(i) => int(*i),
        Some(PyValue::Float(x)) if (0.0..1e15).contains(x) => PyValue::Float(*x),
        _ => PyValue::Null,
    };
    let category = |name: &str, allowed: &str| match value.get(name) {
        Some(PyValue::Str(item)) if allowed.split(' ').any(|a| a == item) => s(item),
        _ => PyValue::Null,
    };
    let mut metrics = Dict::new();
    for name in [
        "elapsed_ms",
        "decoded_bytes",
        "decoded_responses",
        "building_keys",
    ] {
        metrics.insert(name.into(), numeric(value.get(name)));
    }
    metrics.insert("phase".into(), category("phase", STATS_PHASES));
    metrics.insert(
        "limit_reason".into(),
        category("limit_reason", STATS_REASONS),
    );
    metrics.insert(
        "sqlite_error".into(),
        category("sqlite_error", STATS_SQLITE_ERRORS),
    );
    metrics.insert("suppressed_count".into(), int(suppressed));
    if let Some(PyValue::Dict(limits)) = value.get("limits") {
        let names = [
            "seconds",
            "bytes",
            "responses",
            "building_keys",
            "pending_bytes",
        ];
        let limits = names.map(|n| (n.to_string(), numeric(limits.get(n))));
        metrics.insert("limits".into(), PyValue::Dict(limits.into_iter().collect()));
    }
    let text = py_codecs::json::dumps(&PyValue::Dict(metrics));
    Some(format!("Exact cached-house statistics scan failed: {text}"))
}

/// `_json(value)`: stored JSON text decoded, other values unchanged.
fn json_value(value: &PyValue) -> Result<PyValue, Error> {
    match value {
        PyValue::Str(text) => py_value::loads(text).map_err(|e| match e {
            py_value::DecodeError::Json(message) => Error::new("JSONDecodeError", message),
            py_value::DecodeError::Other(e) => e.into(),
        }),
        other => Ok(clone(other)),
    }
}

fn field<'a>(row: &'a Dict, name: &str) -> Result<&'a PyValue, Error> {
    let missing = || Error::new("KeyError", py_text::repr(name));
    row.get(name).ok_or_else(missing)
}

/// `value.strip()` of a row value, with the `AttributeError` of a value that is not a `str`.
fn strip(value: &PyValue) -> Result<String, Error> {
    match value {
        PyValue::Str(text) => Ok(py_text::strip(text).to_string()),
        other => {
            let message = format!("'{}' object has no attribute 'strip'", other.type_name());
            Err(Error::new("AttributeError", message))
        }
    }
}

/// `datetime.now(zone)` (`source_tz()` or UTC); `OverflowError` past year 9999.
fn now_in(zone: &jiff::tz::TimeZone, now: Timestamp) -> Result<Aware, Error> {
    let overflow = || Error::new("OverflowError", "date value out of range");
    Zone(zone).now(now).ok_or_else(overflow)
}

/// `datetime.fromtimestamp(int(timestamp), source_tz()).date()` as ISO text, `None` where the
/// original skips the day (`ValueError`, `OverflowError`, `OSError`).
fn day_of(timestamp: &str) -> Option<String> {
    let PyInt::Small(seconds) = py_text::parse_int(timestamp).ok()? else {
        return None;
    };
    Some(
        Zone(source_tz())
            .fromtimestamp(seconds, 0)?
            .local
            .date_iso(),
    )
}

/// `set(value)` of the group names: the keys of a dict, the items of a list, the characters
/// of a str; only `str` groups are ported (sorting others is a `TypeError`).
fn group_names(value: &PyValue, out: &mut Vec<String>) -> Result<(), Error> {
    let type_error = |m: String| Error::new("TypeError", m);
    match value {
        PyValue::Dict(map) => out.extend(map.keys().cloned()),
        PyValue::Str(text) => out.extend(text.chars().map(String::from)),
        PyValue::List(items) => {
            for item in items {
                match item {
                    PyValue::Str(text) => out.push(text.clone()),
                    other => {
                        return Err(type_error(format!(
                            "unsortable group {}",
                            other.type_name()
                        )));
                    }
                }
            }
        }
        other => {
            return Err(type_error(format!(
                "'{}' object is not iterable",
                other.type_name()
            )));
        }
    }
    Ok(())
}

/// `re.fullmatch(r"GPV[1-6]\.[12]", code)`.
fn standard_group(code: &str) -> bool {
    let c: Vec<char> = code.chars().collect();
    c.len() == 6
        && c[..3] == ['G', 'P', 'V']
        && ('1'..='6').contains(&c[3])
        && c[4] == '.'
        && ['1', '2'].contains(&c[5])
}

/// `McpAssistantReader(reader, principal, sources=sources)`.
pub struct McpAssistantReader<'r> {
    pub reader: &'r McpReader,
    pub principal: AssistantPrincipal,
    /// `{source.id: source}` in the catalogue's order.
    pub sources: IndexMap<String, Source>,
    /// The address lookups' limits (the original's by default).
    pub lookup: Lookup,
    /// `time.monotonic()` of the statistics failure log.
    pub monotonic: Arc<dyn Fn() -> f64 + Send + Sync>,
    /// Where the statistics failure warning goes (`logging.getLogger("app.mcp_assistant")`).
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
}

fn monotonic() -> f64 {
    static START: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);
    START.elapsed().as_secs_f64()
}

impl<'r> McpAssistantReader<'r> {
    /// `sources` `None` is `BUILTIN_SOURCES`.
    pub fn new(
        reader: &'r McpReader,
        principal: AssistantPrincipal,
        sources: Option<Vec<Source>>,
    ) -> Self {
        let sources = sources.unwrap_or_else(sources_rs::port::api::builtin_sources);
        McpAssistantReader {
            reader,
            principal,
            sources: sources.into_iter().map(|s| (s.id.clone(), s)).collect(),
            lookup: Lookup::default(),
            monotonic: Arc::new(monotonic),
            log: Arc::new(|message| log::warn!(target: "app.mcp_assistant", "{message}")),
        }
    }

    /// Enable subscription-only cached address lookup semantics (`address_subscriptions_only`).
    pub fn with_subscriptions_only(mut self, subscriptions_only: bool) -> Self {
        self.lookup.subscriptions_only = subscriptions_only;
        self
    }

    /// `_rows(sql, parameters, limit)`: the rows of a bounded reader query as dicts.
    fn rows(
        &self,
        sql: &str,
        parameters: Option<Vec<PyValue>>,
        limit: i64,
    ) -> Result<Vec<Dict>, Error> {
        let parameters = parameters.map_or(PyValue::Null, PyValue::List);
        let answer = self
            .reader
            .query_result(&s("power"), &s(sql), &parameters, &int(limit))?;
        let rows = answer
            .rows
            .into_iter()
            .map(|row| answer.columns.iter().cloned().zip(row).collect());
        Ok(rows.collect())
    }

    /// `assert_active()`: a disabled user is refused even with a valid context.
    pub fn assert_active(&self) -> Result<(), Error> {
        let rows = self.rows(ACTIVE_SQL, Some(vec![int(self.principal.telegram_id)]), 1)?;
        if let Some(row) = rows.first()
            && !field(row, "enabled")?.truthy()
        {
            return Err(Error::new("PermissionError", "User access is disabled"));
        }
        Ok(())
    }

    fn get_access(&self, now: Timestamp) -> Result<PyValue, Error> {
        self.assert_active()?;
        let mut scopes = vec![
            s("public:read"),
            s("own_addresses:read"),
            s("own_history:read"),
        ];
        if self.principal.admin() {
            scopes.extend([s("all_data:read"), s("service:read")]);
        }
        Ok(dict([
            ("telegram_id", int(self.principal.telegram_id)),
            ("role", s(&self.principal.role)),
            ("scopes", PyValue::List(scopes)),
            ("read_only", PyValue::Bool(true)),
            ("time_zone", s("Europe/Kyiv")),
            (
                "server_time",
                s(&now_in(&jiff::tz::TimeZone::UTC, now)?.iso()),
            ),
            ("writes_available", PyValue::Bool(false)),
        ]))
    }

    /// `_source(source_id)`.
    fn source(&self, source_id: &PyValue) -> Result<&Source, Error> {
        let found = match source_id {
            PyValue::Str(id) => self.sources.get(id),
            _ => None,
        };
        found.ok_or_else(|| value_error("Unknown source; use list_sources"))
    }

    /// `_source_fields(source_id)`: display names from the configured catalogue only.
    fn source_fields(&self, source_id: &PyValue) -> Result<Dict, Error> {
        let source = match source_id {
            PyValue::Str(id) => self.sources.get(id),
            PyValue::List(_) | PyValue::Dict(_) => {
                let message = format!("unhashable type: '{}'", source_id.type_name());
                return Err(Error::new("TypeError", message));
            }
            _ => None,
        };
        let Some(source) = source else {
            return Ok(fields([
                ("source", PyValue::Null),
                ("source_label", PyValue::Null),
            ]));
        };
        let (provider, name) = (
            py_text::strip(&source.provider),
            py_text::strip(&source.name),
        );
        let label = if provider != name {
            format!("{provider} — {name}")
        } else {
            name.to_string()
        };
        let fields = [
            ("id", &source.id),
            ("name", &source.name),
            ("provider", &source.provider),
            ("region", &source.region),
        ];
        let described = fields
            .map(|(k, v)| (k, s(v)))
            .into_iter()
            .chain([("label", s(&label))]);
        Ok(self::fields([
            ("source", dict(described)),
            ("source_label", s(&label)),
        ]))
    }

    /// `_address_fields(row)`: the saved address as people read it.
    fn address_fields(row: &Dict) -> Result<Dict, Error> {
        let mut parts = Vec::new();
        for key in ["settlement", "street"] {
            let part = strip(field(row, key)?)?;
            if !part.is_empty() {
                parts.push(part);
            }
        }
        let building = strip(field(row, "building")?)?;
        if !building.is_empty() && building != "-" {
            parts.push(format!("буд. {building}"));
        }
        let address = parts.join(", ");
        let label = strip(field(row, "label")?)?;
        let display = match (label.is_empty(), address.is_empty()) {
            (false, false) if label != address => format!("{label} — {address}"),
            (false, _) => label,
            (true, _) => address.clone(),
        };
        Ok(fields([
            ("address_display", or_none(&address)),
            ("address_label", or_none(&display)),
        ]))
    }

    fn list_sources(&self) -> Result<PyValue, Error> {
        let records = self.rows(LATEST_SQL, None, 100)?;
        let checked = self.rows(CHECKED_SQL, None, 100)?;
        let find = |rows: &[Dict], id: &str, column: &str| -> Option<PyValue> {
            let row = rows
                .iter()
                .rev()
                .find(|r| matches!(r.get("source_id"), Some(PyValue::Str(k)) if k == id))?;
            Some(if column.is_empty() {
                PyValue::Dict(row.iter().map(|(k, v)| (k.clone(), clone(v))).collect())
            } else {
                row.get(column).map_or(PyValue::Null, clone)
            })
        };
        let mut sources = Vec::new();
        for source in self.sources.values() {
            let mut item = fields([
                ("id", s(&source.id)),
                ("name", s(&source.name)),
                ("provider", s(&source.provider)),
                ("region", s(&source.region)),
                ("enabled", PyValue::Bool(source.enabled)),
            ]);
            item.extend(self.source_fields(&s(&source.id))?);
            let latest = find(&records, &source.id, "");
            item.extend(fields([
                ("has_data", PyValue::Bool(latest.is_some())),
                (
                    "last_checked_at",
                    find(&checked, &source.id, "checked_at").unwrap_or(PyValue::Null),
                ),
                ("latest_snapshot", latest.unwrap_or(PyValue::Null)),
            ]));
            sources.push(PyValue::Dict(item));
        }
        Ok(dict([("sources", PyValue::List(sources))]))
    }

    fn resolve_location(
        &self,
        query: &PyValue,
        limit: &PyValue,
        now: Timestamp,
    ) -> Result<PyValue, Error> {
        self.assert_active()?;
        let sources: Vec<Source> = self.sources.values().cloned().collect();
        let mut result =
            self.lookup
                .resolve_cached_location(self.reader, &sources, query, limit, now)?;
        if let PyValue::Dict(map) = &mut result
            && let Some(PyValue::List(matches)) = map.get_mut("matches")
        {
            for row in matches.iter_mut() {
                let PyValue::Dict(row) = row else { continue };
                let id = clone(field(row, "source_id")?);
                row.extend(self.source_fields(&id)?);
                let enabled = self
                    .source(&id)
                    .map(|s| s.enabled)
                    .map_err(|_| Error::new("KeyError", id.repr()))?;
                row.insert("enabled".into(), PyValue::Bool(enabled));
            }
        }
        Ok(result)
    }

    fn get_operator_contacts(&self, source_id: &PyValue) -> Result<PyValue, Error> {
        self.assert_active()?;
        let source = self.source(source_id)?;
        let contacts = operator_contacts_rs::port::api::operator_contacts(&source.id, &source.url)
            .map_err(|e| Error::new("ValueError", e.message))?;
        let contacts = serde_json::to_value(&contacts).unwrap_or_default();
        let mut out = py_value::bridge::from_bridge(&contacts)
            .ok()
            .and_then(|v| v.into_dict().ok())
            .unwrap_or_default();
        out.extend(self.source_fields(source_id)?);
        Ok(PyValue::Dict(out))
    }

    fn get_schedule(
        &self,
        source_id: &PyValue,
        group: &PyValue,
        now: Timestamp,
    ) -> Result<PyValue, Error> {
        let source = self.source(source_id)?;
        let group = match group {
            PyValue::Null => None,
            PyValue::Str(g) if (1..=40).contains(&g.chars().count()) => Some(g.clone()),
            _ => return Err(value_error("Invalid schedule group")),
        };
        let rows = self.rows(SCHEDULE_SQL, Some(vec![clone(source_id)]), 1)?;
        let (instant, now) = (now, now_in(source_tz(), now)?);
        let mut out = Dict::new();
        out.insert("source_id".into(), clone(source_id));
        out.extend(self.source_fields(source_id)?);
        let Some(row) = rows.first() else {
            out.insert("availability".into(), s("pending"));
            out.insert("days".into(), PyValue::List(Vec::new()));
            out.insert("server_time".into(), s(&now.iso()));
            out.insert("selected_group".into(), PyValue::Null);
            out.insert("selected_group_label".into(), PyValue::Null);
            return Ok(PyValue::Dict(out));
        };
        let decoded = |key: &str| -> Result<PyValue, Error> {
            let value = json_value(field(row, key)?)?;
            Ok(if value.truthy() {
                value
            } else {
                PyValue::Dict(Dict::new())
            })
        };
        let (fact, preset, flags) = (
            decoded("fact_json")?,
            decoded("preset_json")?,
            decoded("flags_json")?,
        );
        let empty = PyValue::Dict(Dict::new());
        let get = |value: &PyValue, key: &str| -> Result<PyValue, Error> {
            let found = py_ops::get(value, key)?.filter(|v| v.truthy());
            Ok(found.map_or_else(|| clone(&empty), clone))
        };
        let (names, windows) = (get(&preset, "sch_names")?, get(&preset, "time_zone")?);
        let mut groups = Vec::new();
        group_names(&names, &mut groups)?;
        group_names(&get(&preset, "data")?, &mut groups)?;
        let fact_data = get(&fact, "data")?;
        for value in py_ops::dict(&fact_data, "values")?.values() {
            if let PyValue::Dict(codes) = value {
                groups.extend(codes.keys().cloned());
            }
        }
        groups.sort();
        groups.dedup();
        let group = match group {
            Some(g) => {
                let g = if groups.contains(&g) {
                    g
                } else {
                    format!("GPV{g}")
                };
                if !groups.contains(&g) {
                    return Err(value_error(
                        "Group is not published for this source; use the group list in get_schedule",
                    ));
                }
                Some(g)
            }
            None => None,
        };
        let name_of = |code: &str| -> Result<PyValue, Error> {
            Ok(py_ops::get(&names, code)?.map_or_else(|| s(code), clone))
        };
        let today = now.local.date_iso();
        let mut days: Vec<(String, PyValue)> = Vec::new();
        for (timestamp, by_group) in py_ops::dict(&fact_data, "items")? {
            let Some(day) = day_of(timestamp) else {
                continue;
            };
            let PyValue::Dict(by_group) = by_group else {
                continue;
            };
            if day < today {
                continue;
            }
            let standard_only = group.is_none()
                && by_group.len() > 16
                && by_group.keys().any(|k| standard_group(k));
            let mut entries = Dict::new();
            for (code, hours) in by_group {
                if group.as_ref().is_some_and(|g| g != code)
                    || (standard_only && !standard_group(code))
                {
                    continue;
                }
                entries.insert(
                    code.clone(),
                    dict([("name", name_of(code)?), ("hours", clone(hours))]),
                );
            }
            let date = day.clone();
            let entry = dict([
                ("date", s(&date)),
                ("is_today", PyValue::Bool(day == today)),
                ("groups", PyValue::Dict(entries)),
            ]);
            days.push((date, entry));
        }
        days.sort_by(|a, b| a.0.cmp(&b.0));
        let checks = self.rows(SOURCE_CHECKED_SQL, Some(vec![clone(source_id)]), 1)?;
        let checked_at = match checks.first() {
            Some(row) => clone(field(row, "checked_at")?),
            None => PyValue::Null,
        };
        let get_or = |value: &PyValue, key: &str, default: PyValue| -> Result<PyValue, Error> {
            Ok(py_ops::get(value, key)?.map_or(default, clone))
        };
        let (selected_label, weekly) = match &group {
            Some(g) => (
                name_of(g)?,
                py_ops::get(&get(&preset, "data")?, g)?.map_or_else(|| clone(&empty), clone),
            ),
            None => (PyValue::Null, clone(&empty)),
        };
        let checked = match &checked_at {
            PyValue::Str(text) => Some(text.as_str()),
            _ => None,
        };
        let f = freshness_metadata(true, checked, false, true, &int(600), instant);
        let freshness = dict([
            ("is_stale", PyValue::Bool(f.is_stale)),
            ("availability", s(f.replaced.unwrap_or("available"))),
            (
                "data_status",
                dict([
                    ("status", s(f.data_status.as_str())),
                    ("message", s(f.data_status.message())),
                ]),
            ),
        ]);
        let primary = dict([("kind", s("primary")), ("name", s(&source.provider))]);
        let schedule_source = py_ops::get(&preset, "schedule_source")?
            .filter(|v| v.truthy())
            .map_or(primary, clone);
        let fields = [
            ("provider", s(&source.provider)),
            ("snapshot_id", clone(field(row, "id")?)),
            ("fetched_at", clone(field(row, "fetched_at")?)),
            ("source_update", clone(field(row, "source_update")?)),
            ("last_checked_at", checked_at),
            ("server_time", s(&now.iso())),
            ("time_zone", s("Europe/Kyiv")),
            ("slot_minutes", get_or(&preset, "slot_minutes", int(60))?),
            ("slot_windows", windows),
            ("status_legend", get(&preset, "time_type")?),
            (
                "available_groups",
                PyValue::List(groups.iter().map(|g| s(g)).collect()),
            ),
            ("selected_group", group.as_deref().map_or(PyValue::Null, s)),
            ("selected_group_label", selected_label),
            ("weekly_template", weekly),
            (
                "days",
                PyValue::List(days.into_iter().take(3).map(|d| d.1).collect()),
            ),
            ("flags", flags),
            ("messages", json_value(field(row, "messages_json")?)?),
            ("schedule_source", schedule_source),
            ("freshness", freshness),
            ("notice", s(SCHEDULE_NOTICE)),
        ];
        out.extend(self::fields(fields));
        Ok(PyValue::Dict(out))
    }

    /// `_links(subscription_id=..., limit=..., offset=...)`: ownership, enablement and data in
    /// one SQL read.
    fn links(
        &self,
        subscription_id: Option<i64>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Dict>, Error> {
        let mut sql = LINKS_SQL.to_string();
        let mut params = Vec::new();
        if !self.principal.admin() || subscription_id.is_none() {
            sql.push_str(" AND u.telegram_id=?");
            params.push(int(self.principal.telegram_id));
        }
        if let Some(id) = subscription_id {
            sql.push_str(" AND c.id=?");
            params.push(int(id));
        }
        sql.push_str(" ORDER BY c.id LIMIT ? OFFSET ?");
        params.extend([int(limit), int(offset)]);
        self.rows(&sql, Some(params), limit)
    }

    /// `_public_address_labels(row)`.
    fn public_labels(&self, row: &Dict) -> Result<Dict, Error> {
        let mut out: Dict = row.iter().map(|(k, v)| (k.clone(), clone(v))).collect();
        out.extend(self.source_fields(field(row, "source_id")?)?);
        let mut unlabeled: Dict = row.iter().map(|(k, v)| (k.clone(), clone(v))).collect();
        unlabeled.insert("label".into(), s(""));
        out.extend(Self::address_fields(&unlabeled)?);
        Ok(out)
    }

    fn search_addresses(&self, args: [&PyValue; 4], now: Timestamp) -> Result<PyValue, Error> {
        let [query, source_id, settlement, limit] = args;
        self.assert_active()?;
        let ids = match source_id {
            PyValue::Null => {
                let mut ids: Vec<String> = self.sources.keys().cloned().collect();
                ids.sort();
                ids
            }
            id => vec![self.source(id)?.id.clone()],
        };
        let names: IndexMap<String, String> = self
            .sources
            .iter()
            .map(|(k, v)| (k.clone(), v.name.clone()))
            .collect();
        let mut result = self.lookup.search_cached_addresses(
            self.reader,
            &ids,
            query,
            settlement,
            limit,
            Some(&names),
            now,
        )?;
        if let PyValue::Dict(map) = &mut result {
            if let Some(PyValue::List(matches)) = map.get_mut("matches") {
                for row in matches.iter_mut() {
                    if let PyValue::Dict(found) = row {
                        *row = PyValue::Dict(self.public_labels(found)?);
                    }
                }
            }
            if let Some(PyValue::List(streets)) = map.get_mut("catalog_streets") {
                for row in streets.iter_mut() {
                    if let PyValue::Dict(found) = row {
                        let mut found: Dict =
                            found.iter().map(|(k, v)| (k.clone(), clone(v))).collect();
                        found.insert("building".into(), s("-"));
                        let mut labeled = self.public_labels(&found)?;
                        labeled.shift_remove("building");
                        *row = PyValue::Dict(labeled);
                    }
                }
            }
        }
        Ok(result)
    }

    fn address_preview(&self, address: [&PyValue; 4], now: Timestamp) -> Result<PyValue, Error> {
        self.assert_active()?;
        self.source(address[0])?;
        let preview = self
            .lookup
            .cached_address_preview(self.reader, address, now)?;
        let preview = preview.into_dict().unwrap_or_default();
        Ok(PyValue::Dict(self.public_labels(&preview)?))
    }

    /// `_address(row, include_state=...)`: a saved link with its cached state and freshness.
    fn address(&self, row: &Dict, include_state: bool, now: Timestamp) -> Result<PyValue, Error> {
        let projected = !matches!(field(row, "projection_state")?, PyValue::Null);
        let pick = |a: &str, b: &str| field(row, if projected { a } else { b });
        let state = json_value(pick("projection_state", "snapshot_state")?)?;
        let state = current_schedule_state(&state, &At::Value(&PyValue::Null), now)?;
        let checked = clone(pick("projection_checked", "last_checked_at")?);
        let keys = [
            "subscription_id",
            "label",
            "enabled",
            "source_id",
            "settlement",
            "street",
            "building",
            "archived",
        ];
        let mut out = Dict::new();
        for key in keys {
            out.insert(key.into(), clone(field(row, key)?));
        }
        out.extend(self.source_fields(field(row, "source_id")?)?);
        out.extend(Self::address_fields(row)?);
        out.insert("last_checked_at".into(), clone(&checked));
        out.insert(
            "observed_at".into(),
            clone(pick("projection_observed", "snapshot_observed")?),
        );
        let stale = pick("is_stale", "last_error")?.truthy();
        let availability = field(row, "availability")?;
        let availability = if availability.truthy() {
            clone(availability)
        } else {
            s("available")
        };
        let has_state = !matches!(state, PyValue::Null);
        let checked_text = match &checked {
            PyValue::Str(text) => Some(text.as_str()),
            _ => None,
        };
        let available = matches!(&availability, PyValue::Str(a) if a == "available");
        let f = freshness_metadata(has_state, checked_text, stale, available, &int(600), now);
        out.insert("is_stale".into(), PyValue::Bool(f.is_stale));
        out.insert("availability".into(), f.replaced.map_or(availability, s));
        let status = dict([
            ("status", s(f.data_status.as_str())),
            ("message", s(f.data_status.message())),
        ]);
        out.insert("data_status".into(), status);
        let found = [
            ("found", "saved_address", PyValue::Null, "show_address"),
            (
                "pending",
                "saved_address_data_pending",
                int(60),
                "retry_saved_address",
            ),
        ];
        let (status, reason, retry, action) = found[usize::from(!has_state)].clone();
        out.insert("lookup_status".into(), s(status));
        out.insert("reason".into(), s(reason));
        out.insert("retry_after_seconds".into(), retry);
        out.insert("next_action".into(), s(action));
        if let PyValue::Dict(map) = &state {
            out.insert(
                "summary".into(),
                map.get("summary").map_or(PyValue::Null, clone),
            );
            let empty = PyValue::List(Vec::new());
            let mut groups = Vec::new();
            for line in py_ops::iterate(map.get("lines").unwrap_or(&empty))? {
                if let PyValue::Dict(line) = line.as_ref()
                    && let Some(group) = line.get("group").filter(|g| g.truthy())
                {
                    groups.push(clone(group));
                }
            }
            out.insert("groups".into(), PyValue::List(groups));
            if include_state {
                let kept = STATE_KEYS
                    .split(' ')
                    .filter_map(|k| Some((k.to_string(), clone(map.get(k)?))));
                out.insert("state".into(), PyValue::Dict(kept.collect()));
            }
        } else if include_state {
            out.insert("state".into(), PyValue::Null);
        }
        Ok(PyValue::Dict(out))
    }

    fn my_addresses(
        &self,
        limit: &PyValue,
        offset: &PyValue,
        now: Timestamp,
    ) -> Result<PyValue, Error> {
        let limit = integer(limit, "limit", 1, 100)?;
        let offset = integer(offset, "offset", 0, 10000)?;
        let rows = self.links(None, limit + 1, offset)?;
        let mut addresses = Vec::new();
        for row in rows.iter().take(limit as usize) {
            addresses.push(self.address(row, false, now)?);
        }
        let next = (rows.len() as i64 > limit).then(|| int(offset + limit));
        let next = next.unwrap_or(PyValue::Null);
        Ok(dict([
            ("addresses", PyValue::List(addresses)),
            ("next_offset", next),
            ("notice", s(LINKS_NOTICE)),
        ]))
    }

    fn address_state(&self, subscription_id: &PyValue, now: Timestamp) -> Result<PyValue, Error> {
        let id = integer(subscription_id, "subscription_id", 1, MAX_SQL_INT)?;
        let rows = self.links(Some(id), 1, 0)?;
        let row = rows
            .first()
            .ok_or_else(|| value_error("Saved address not found or unavailable for this user"))?;
        self.address(row, true, now)
    }

    fn address_history(
        &self,
        subscription_id: &PyValue,
        limit: &PyValue,
        now: Timestamp,
    ) -> Result<PyValue, Error> {
        let id = integer(subscription_id, "subscription_id", 1, MAX_SQL_INT)?;
        let limit = integer(limit, "limit", 1, 50)?;
        let mut sql = HISTORY_SQL.to_string();
        let mut params = vec![int(id)];
        if !self.principal.admin() {
            sql.push_str(" AND u.telegram_id=?");
            params.push(int(self.principal.telegram_id));
        }
        // The same ownership boundary even if the address has no events.
        let address = self.address_state(subscription_id, now)?;
        sql.push_str(" ORDER BY e.id DESC LIMIT ?");
        params.push(int(limit));
        let mut events = Vec::new();
        for mut row in self.rows(&sql, Some(params), limit)? {
            for (from, to) in [
                ("old_value_json", "old_value"),
                ("new_value_json", "new_value"),
            ] {
                let value = row
                    .shift_remove(from)
                    .ok_or_else(|| Error::new("KeyError", py_text::repr(from)))?;
                row.insert(to.into(), json_value(&value)?);
            }
            events.push(PyValue::Dict(row));
        }
        let mut out: Dict = [
            ("subscription_id".to_string(), int(id)),
            ("events".to_string(), PyValue::List(events)),
        ]
        .into();
        let PyValue::Dict(ref address) = address else {
            return Ok(PyValue::Dict(out));
        };
        for key in [
            "label",
            "address_label",
            "address_display",
            "source_id",
            "source",
            "source_label",
        ] {
            out.insert(key.into(), clone(field(address, key)?));
        }
        Ok(PyValue::Dict(out))
    }

    fn admin_only(&self) -> Result<(), Error> {
        match self.principal.admin() {
            true => Ok(()),
            false => Err(Error::new(
                "PermissionError",
                "Administrator access is required",
            )),
        }
    }

    fn service_overview(&self) -> Result<PyValue, Error> {
        self.admin_only()?;
        let counts = self.rows(COUNTS_SQL, None, 1)?;
        let mut runs = Vec::new();
        for mut run in self.rows(POLLS_SQL, None, 100)? {
            let fields = self.source_fields(field(&run, "source_id")?)?;
            run.extend(fields);
            runs.push(PyValue::Dict(run));
        }
        let counts = counts
            .into_iter()
            .next()
            .ok_or_else(|| Error::new("IndexError", "list index out of range"))?;
        let sources = self
            .list_sources()?
            .into_dict()
            .unwrap_or_default()
            .shift_remove("sources");
        Ok(dict([
            ("counts", PyValue::Dict(counts)),
            ("sources", sources.unwrap_or(PyValue::Null)),
            ("latest_polls", PyValue::List(runs)),
        ]))
    }

    fn source_building_stats(&self, source_id: &PyValue, now: Timestamp) -> Result<PyValue, Error> {
        self.admin_only()?;
        let ids = match source_id {
            PyValue::Null => {
                let mut ids: Vec<String> = self.sources.keys().cloned().collect();
                ids.sort();
                ids
            }
            id => vec![self.source(id)?.id.clone()],
        };
        let single = !matches!(source_id, PyValue::Null);
        let mut diagnostics = |d: &Diagnostics| {
            let value = serde_json::to_value(d)
                .ok()
                .and_then(|v| py_value::bridge::from_bridge(&v).ok());
            if let Some(message) =
                value.and_then(|v| log_building_stats_failure(&v, (self.monotonic)()))
            {
                (self.log)(&message);
            }
        };
        let at =
            py_datetime::Naive::from_unix_us(now.as_microsecond()).unwrap_or(py_datetime::Naive(0));
        let probes = Probes {
            monotonic: Arc::clone(&self.monotonic),
            now: Box::new(move || at),
            ..Probes::default()
        };
        let scan = Scan {
            limits: Default::default(),
            probes,
        };
        let stats =
            scan.cached_building_stats(self.reader, &ids, single, Some(&mut diagnostics))?;
        let mut sources = Vec::new();
        for stat in &stats {
            let value = serde_json::to_value(stat)
                .ok()
                .and_then(|v| py_value::bridge::from_bridge(&v).ok());
            let mut map = value.and_then(|v| v.into_dict().ok()).unwrap_or_default();
            let fields = self.source_fields(&s(&stat.source_id))?;
            map.extend(fields);
            sources.push(map);
        }
        let mut out = fields([
            ("complete", PyValue::Bool(true)),
            ("exact", PyValue::Bool(true)),
            ("counts_scope", s("cached_house_information")),
            ("definition", s(DEFINITION)),
            ("group_counts_overlap", PyValue::Bool(true)),
        ]);
        let listed = sources.iter().map(|m| PyValue::Dict(m.clone()));
        out.insert("sources".into(), PyValue::List(listed.collect()));
        let totals = "total_buildings unknown_group_buildings multi_group_buildings partially_known_group_buildings";
        for key in totals.split(' ') {
            let count = |m: &Dict| match m.get(key) {
                Some(PyValue::Int(PyInt::Small(n))) => *n,
                _ => 0,
            };
            out.insert(key.into(), int(sources.iter().map(count).sum()));
        }
        if single && let Some(first) = sources.first() {
            for key in [
                "source_id",
                "source",
                "source_label",
                "groups",
                "freshness",
                "coverage",
            ] {
                out.insert(key.into(), clone(field(first, key)?));
            }
        }
        Ok(PyValue::Dict(out))
    }

    /// `call(name, arguments)`: a tool of the principal's access level; a `TypeError` of the
    /// call (an unknown, missing or ill-typed argument) is `ValueError("Invalid assistant tool
    /// arguments")`.
    pub fn call(
        &self,
        name: &PyValue,
        arguments: &PyValue,
        now: Timestamp,
    ) -> Result<PyValue, Error> {
        self.assert_active()?;
        if let PyValue::List(_) | PyValue::Dict(_) = name {
            return Err(Error::new(
                "TypeError",
                format!("unhashable type: '{}'", name.type_name()),
            ));
        }
        let name = match name {
            PyValue::Str(name) => name.as_str(),
            _ => "",
        };
        if self.principal.admin() && GENERIC_TOOLS.split(' ').any(|t| t == name) {
            return Ok(self.reader.call(&s(name), arguments)?);
        }
        let mut allowed: Vec<String> = Vec::new();
        if let PyValue::List(ref tools) = assistant_tools() {
            allowed.extend(tools.iter().filter_map(|t| match t.get("name") {
                Some(PyValue::Str(n)) => Some(n.clone()),
                _ => None,
            }));
        }
        if self.principal.admin() {
            allowed.extend([
                "service_overview".to_string(),
                "source_building_stats".to_string(),
            ]);
        }
        if !allowed.iter().any(|a| a == name) {
            return Err(Error::new(
                "PermissionError",
                "Tool is unavailable for this user's access level",
            ));
        }
        match self.dispatch(name, arguments, now) {
            Err(e) if e.class == "TypeError" => {
                Err(value_error("Invalid assistant tool arguments"))
            }
            other => other,
        }
    }

    /// `getattr(self, name)(**arguments)`.
    fn dispatch(&self, name: &str, arguments: &PyValue, now: Timestamp) -> Result<PyValue, Error> {
        let PyValue::Dict(arguments) = arguments else {
            return Err(Error::new(
                "TypeError",
                "argument after ** must be a mapping",
            ));
        };
        #[rustfmt::skip]
        let (names, required): (&str, usize) = match name {
            "resolve_location" => ("query limit", 1),
            "get_operator_contacts" => ("source_id", 1),
            "get_schedule" => ("source_id group", 1),
            "search_addresses" => ("query source_id settlement limit", 1),
            "address_preview" => ("source_id settlement street building", 4),
            "my_addresses" => ("limit offset", 0),
            "address_state" => ("subscription_id", 1),
            "address_history" => ("subscription_id limit", 1),
            "source_building_stats" => ("source_id", 0),
            _ => ("", 0),
        };
        let names: Vec<&str> = names.split_whitespace().collect();
        let unknown = arguments.keys().any(|k| !names.contains(&k.as_str()));
        if unknown
            || names[..required]
                .iter()
                .any(|n| !arguments.contains_key(*n))
        {
            return Err(Error::new(
                "TypeError",
                format!("{name}() got unexpected or missing arguments"),
            ));
        }
        let none = PyValue::Null;
        let (five, fifty, zero, twenty) = (int(5), int(50), int(0), int(20));
        let arg = |n: &str, default: &'_ PyValue| -> PyValue {
            clone(arguments.get(n).unwrap_or(default))
        };
        match name {
            "get_access" => self.get_access(now),
            "list_sources" => self.list_sources(),
            "resolve_location" => {
                self.resolve_location(&arg("query", &none), &arg("limit", &five), now)
            }
            "get_operator_contacts" => self.get_operator_contacts(&arg("source_id", &none)),
            "get_schedule" => {
                self.get_schedule(&arg("source_id", &none), &arg("group", &none), now)
            }
            "search_addresses" => {
                let args = [
                    arg("query", &none),
                    arg("source_id", &none),
                    arg("settlement", &none),
                    arg("limit", &five),
                ];
                self.search_addresses([&args[0], &args[1], &args[2], &args[3]], now)
            }
            "address_preview" => {
                let args = ["source_id", "settlement", "street", "building"].map(|n| arg(n, &none));
                self.address_preview([&args[0], &args[1], &args[2], &args[3]], now)
            }
            "my_addresses" => self.my_addresses(&arg("limit", &fifty), &arg("offset", &zero), now),
            "address_state" => self.address_state(&arg("subscription_id", &none), now),
            "address_history" => {
                self.address_history(&arg("subscription_id", &none), &arg("limit", &twenty), now)
            }
            "service_overview" => self.service_overview(),
            _ => self.source_building_stats(&arg("source_id", &none), now),
        }
    }
}
