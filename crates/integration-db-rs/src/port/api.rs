//! The integration storage of `app/integration_db.py` (GLOSSARY: `Journal`, `StatesFeed`,
//! `FeedEpoch`, `HighWater`, `Interest`): shared house projections of trusted integrations,
//! their replayable journal, the numbered state feed, the services' street watches and the
//! materialized reference schedules, over db-rs's [`Database`].
//!
//! Every write runs in one `Database::transaction` (`BEGIN IMMEDIATE`), every related read in
//! one `snapshot_read`, with the original's SQL, parameter order and statements. Errors are
//! `PyError`s with the original's classes and messages (the module's own exception classes by
//! name: `CursorExpired`, `InvalidCursor`, `FeedCursorAhead`, `FeedPending`, `WatchLimitReached`,
//! `RegionalVersionChanged`, `GroupedJournalRequired`).

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use address_model_rs::port::api::detect_address_events;
use address_schedule_fallback_rs::port::api::{
    confirmed_groups, reference_content_fingerprint, reference_schedule,
};
use address_state_codec_rs::port::api as state_codec;
use db_rs::port::api::{self as db, Database};
use feed_epoch_rs::port::api::sqlite_error_class;
use indexmap::IndexMap;
use journal_codec_rs::port::api as journal;
use py_datetime::Naive;
use py_ops::{Dict, py_eq, py_eq_item};
use py_value::{PyInt, PyValue};
use rusqlite::types::{FromSql, Value};
use rusqlite::{Connection, OptionalExtension, Params, Row, params, params_from_iter};

pub use address_schedule_fallback_rs::port::api::{Key, ReferenceSettings, Tz, When};
pub use feed_epoch_rs::port::api::{FeedEpoch, FeedEpochError};
pub use journal_codec_rs::port::api::CodecStatus;
pub use py_value::PyError;

mod delta;
mod feed;
mod journal_store;
pub mod sql;
mod watches;

pub use feed::{FeedState, SourceCount, Status};
pub use journal_store::{JournalError, JournalPage, JournalReader, MaintainReport};
pub use watches::{Authorize, Interest, Street, WatchRow};

pub const PROVENANCE_EVENT: &str = "schedule_provenance_changed";
/// The state feed (GET /states/feed): page size, encoded page size, rows examined per request.
pub const FEED_MAX_LIMIT: i64 = 500;
pub const FEED_MAX_BYTES: usize = 4 * (1 << 20);
pub const FEED_SCAN_WINDOW: i64 = 50_000;
/// Lock time of one repair (or reference refresh) transaction, BEGIN..COMMIT.
pub const REPAIR_BUDGET: f64 = 0.04;
pub const REPAIR_START_ROWS: i64 = 250;
pub const MAX_SQL_INT: i64 = db::MAX_SQL_INT;
const DICTIONARY_CACHE: usize = 64;
/// Verifies a freshly installed dictionary when no sample payload is given.
const PROBE_TEXT: &str = "{\"verify\":\"журнал\"}";

pub const CURSOR_EXPIRED: &str = "CursorExpired";
pub const INVALID_CURSOR: &str = "InvalidCursor";
pub const FEED_CURSOR_AHEAD: &str = "FeedCursorAhead";
pub const FEED_PENDING: &str = "FeedPending";
pub const WATCH_LIMIT_REACHED: &str = "WatchLimitReached";
pub const REGIONAL_VERSION_CHANGED: &str = "RegionalVersionChanged";
pub const GROUPED_JOURNAL_REQUIRED: &str = "GroupedJournalRequired";
/// `_sources(None)` and `_sources(<a str>)`: an absent scope never means all sources.
pub const SOURCES_REQUIRED: &str = "Explicit source_ids are required";
pub const CODEC_INVALID: &str = "Journal codec must be text, zlib or zdict";

/// `regional_version`'s result: the newest snapshot id and the catalogue revision of a source.
pub type RegionalVersion = (Option<i64>, Option<i64>);

/// Where the store reads the time, its random tokens and epochs, and where it logs (the
/// original: `utcnow()`, `uuid.uuid4().hex`, `secrets.randbits(52)`, logger `power.integration`).
#[derive(Clone)]
pub struct Env {
    pub clock: Arc<dyn Fn() -> jiff::Timestamp + Send + Sync>,
    pub token: Arc<dyn Fn() -> String + Send + Sync>,
    /// 52 random bits (`secrets.randbits(52)` of `feed_epoch.new_epoch`).
    pub random_bits: Arc<dyn Fn() -> Result<u64, FeedEpochError> + Send + Sync>,
    pub log: LogSink,
}

/// Where the store's records of logger `power.integration` go.
pub type LogSink = Arc<dyn Fn(log::Level, &str) + Send + Sync>;

impl Default for Env {
    fn default() -> Self {
        Env {
            clock: Arc::new(jiff::Timestamp::now),
            token: Arc::new(group_lookup_rs::port::api::uuid4_hex),
            random_bits: Arc::new(|| {
                getrandom::u64()
                    .map(|bits| bits >> 12)
                    .map_err(FeedEpochError::Random)
            }),
            log: Arc::new(|level, text| log::log!(target: "power.integration", level, "{text}")),
        }
    }
}

/// What the store reads from its `reference_settings` (an object or a callable returning one):
/// the reference schedule settings and `integration_grouped_journal_sources`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StoreSettings {
    pub reference: ReferenceSettings,
    pub grouped_journal_sources: Vec<String>,
}

/// The settings of a store, read again at every use (the original's callable form).
pub type SettingsSource = Arc<dyn Fn() -> StoreSettings + Send + Sync>;

/// Fixed settings (`reference_settings=<object>` or `None`).
pub fn fixed(settings: StoreSettings) -> SettingsSource {
    Arc::new(move || settings.clone())
}

/// The representation of new journal rows (`journal_codec`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Text,
    Zlib,
    Zdict,
}

impl Codec {
    pub fn parse(name: &str) -> Result<Codec, PyError> {
        match name {
            "text" => Ok(Codec::Text),
            "zlib" => Ok(Codec::Zlib),
            "zdict" => Ok(Codec::Zdict),
            _ => Err(value_error(CODEC_INVALID)),
        }
    }

    pub fn name(self) -> &'static str {
        journal::CODECS[self as usize]
    }
}

/// The durable high-water record (`.feed-hw` next to the database).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HighWater {
    pub epoch: i64,
    pub high_water: i64,
}

/// A row of `integration_addresses` (`SELECT *`), columns by name.
#[derive(Clone, Debug, PartialEq)]
pub struct AddressRow {
    pub address_id: String,
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub building: String,
    pub revision: i64,
    pub state_json: Value,
    pub is_stale: i64,
    pub availability: String,
    pub last_checked_at: Option<String>,
    pub updated_at: String,
    pub shared_schedule: Option<i64>,
    pub touch_seq: Option<i64>,
    pub content_seq: Option<i64>,
}

impl AddressRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(AddressRow {
            address_id: row.get("address_id")?,
            source_id: row.get("source_id")?,
            settlement: row.get("settlement")?,
            street: row.get("street")?,
            building: row.get("building")?,
            revision: row.get("revision")?,
            state_json: row.get("state_json")?,
            is_stale: row.get("is_stale")?,
            availability: row.get("availability")?,
            last_checked_at: row.get("last_checked_at")?,
            updated_at: row.get("updated_at")?,
            shared_schedule: row.get("shared_schedule")?,
            touch_seq: row.get("touch_seq")?,
            content_seq: row.get("content_seq")?,
        })
    }

    fn key(&self) -> Key {
        let r = self;
        [&r.source_id, &r.settlement, &r.street, &r.building].map(String::clone)
    }
}

/// The arguments of [`IntegrationStore::project_street`] after `source_id, settlement, street,
/// states`; [`Projection::new`] gives the original's defaults.
#[derive(Clone, Debug)]
pub struct Projection<'a> {
    pub checked_at: Option<&'a str>,
    pub invalid_buildings: Vec<String>,
    pub checked: bool,
    pub mark_missing: bool,
    pub stale_cache: bool,
    pub checked_buildings: Option<Vec<String>>,
    pub checked_at_by_building: Option<IndexMap<String, Option<String>>>,
    pub stale_buildings: Vec<String>,
    pub waiting_buildings: Vec<String>,
    pub checked_scope: Option<Vec<String>>,
    pub expected_region: Option<RegionalVersion>,
    pub shared_schedule_buildings: Vec<String>,
    pub regional_recompute: bool,
}

impl<'a> Projection<'a> {
    pub fn new(checked_at: Option<&'a str>) -> Self {
        Projection {
            checked_at,
            invalid_buildings: Vec::new(),
            checked: true,
            mark_missing: true,
            stale_cache: false,
            checked_buildings: None,
            checked_at_by_building: None,
            stale_buildings: Vec::new(),
            waiting_buildings: Vec::new(),
            checked_scope: None,
            expected_region: None,
            shared_schedule_buildings: Vec::new(),
            regional_recompute: false,
        }
    }
}

/// The keyword arguments of [`IntegrationStore::addresses`].
#[derive(Clone, Debug)]
pub struct AddressQuery<'a> {
    pub source_id: Option<&'a str>,
    pub settlement: Option<&'a str>,
    pub street: Option<&'a str>,
    pub limit: i64,
    pub offset: i64,
    pub current_catalog_only: bool,
    pub with_states: bool,
}

impl Default for AddressQuery<'_> {
    fn default() -> Self {
        AddressQuery {
            source_id: None,
            settlement: None,
            street: None,
            limit: 100,
            offset: 0,
            current_catalog_only: false,
            with_states: true,
        }
    }
}

/// One page of `addresses`.
#[derive(Clone, Debug, PartialEq)]
pub struct AddressPage {
    pub addresses: Vec<PyValue>,
    pub total: i64,
    pub next_offset: Option<i64>,
    pub cursor: i64,
}

impl AddressPage {
    pub fn to_py(&self) -> PyValue {
        dict([
            ("addresses", PyValue::List(self.addresses.clone())),
            ("total", int(self.total)),
            ("next_offset", opt_int(self.next_offset)),
            ("cursor", int(self.cursor)),
        ])
    }
}

/// The house states of `states`, in the requested order.
#[derive(Clone, Debug, PartialEq)]
pub struct StatesPage {
    pub states: Vec<PyValue>,
    pub cursor: i64,
}

impl StatesPage {
    pub fn to_py(&self) -> PyValue {
        let states = PyValue::List(self.states.clone());
        dict([("states", states), ("cursor", int(self.cursor))])
    }
}

/// The state of the store that the original keeps in its instance.
struct Inner {
    /// Dictionary id -> bytes.
    dictionaries: HashMap<i64, Vec<u8>>,
    fallbacks: u64,
    repair_rows: i64,
}

/// `IntegrationStore` (`integration_db.py:282`).
pub struct IntegrationStore {
    pub db: Arc<Database>,
    /// New journal rows only; every reader accepts each stored representation.
    pub journal_codec: Codec,
    settings: SettingsSource,
    env: Env,
    inner: Mutex<Inner>,
    high_water_lock: Mutex<()>,
}

/// Encoder of new journal rows of a source, valid only in the current write transaction.
pub(crate) enum Encoder {
    Verbatim,
    Verified(Option<Vec<u8>>),
}

/// The options of `_save`.
struct Save<'a> {
    now: &'a str,
    checked_at: Option<&'a str>,
    is_stale: bool,
    availability: &'a str,
    journal: Option<&'a Encoder>,
    derived_only: bool,
    compress_state: bool,
    delta: Option<delta::StateDelta>,
    shared_schedule: Option<i64>,
    regional_recompute: bool,
    suppress_shared_event: bool,
}

impl<'a> Save<'a> {
    fn new(now: &'a str, is_stale: bool, availability: &'a str) -> Self {
        Save {
            now,
            checked_at: None,
            is_stale,
            availability,
            journal: None,
            derived_only: false,
            compress_state: false,
            delta: None,
            shared_schedule: None,
            regional_recompute: false,
            suppress_shared_event: false,
        }
    }
}

pub(crate) fn value_error(message: impl Into<String>) -> PyError {
    PyError::new("ValueError", message)
}

pub(crate) fn sql(e: rusqlite::Error) -> PyError {
    db::sqlite_error(e)
}

fn none_subscript() -> PyError {
    PyError::new("TypeError", "'NoneType' object is not subscriptable")
}

pub(crate) fn exec(conn: &Connection, text: &str, p: impl Params) -> Result<usize, PyError> {
    conn.execute(text, p).map_err(sql)
}

pub(crate) fn rows<T>(
    conn: &Connection,
    text: &str,
    p: impl Params,
    f: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, PyError> {
    let mut stmt = conn.prepare(text).map_err(sql)?;
    let out = stmt.query_map(p, f).map_err(sql)?;
    out.collect::<rusqlite::Result<Vec<T>>>().map_err(sql)
}

pub(crate) fn first<T>(
    conn: &Connection,
    text: &str,
    p: impl Params,
    f: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Option<T>, PyError> {
    conn.query_row(text, p, f).optional().map_err(sql)
}

/// `.fetchone()[0]` of a query that returns one row.
pub(crate) fn scalar<T: FromSql>(
    conn: &Connection,
    text: &str,
    p: impl Params,
) -> Result<T, PyError> {
    first(conn, text, p, |r| r.get(0))?.ok_or_else(none_subscript)
}

pub(crate) fn int(i: i64) -> PyValue {
    PyValue::Int(PyInt::Small(i))
}

pub(crate) fn opt_int(i: Option<i64>) -> PyValue {
    i.map_or(PyValue::Null, int)
}

pub(crate) fn opt_str(s: Option<&str>) -> PyValue {
    s.map_or(PyValue::Null, |s| PyValue::Str(s.to_string()))
}

pub(crate) fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

pub(crate) fn placeholders(n: usize) -> String {
    vec!["?"; n].join(",")
}

pub(crate) fn texts(values: &[String]) -> Vec<Value> {
    values.iter().map(|s| Value::Text(s.clone())).collect()
}

/// `_json`: the canonical JSON text of a value.
pub fn canonical(value: &PyValue) -> String {
    db::dumps(value)
}

/// A stored value as the journal codec reads it.
pub(crate) fn stored(value: &Value) -> journal::Stored<'_> {
    rusqlite::types::ValueRef::from(value).into()
}

fn undecodable(e: journal::UndecodableValue) -> PyError {
    PyError::new(e.class(), e.to_string())
}

/// `address_state_codec.text(value)`.
pub(crate) fn state_text(value: &Value) -> Result<Option<String>, PyError> {
    Ok(state_codec::text(stored(value))
        .map_err(undecodable)?
        .map(|t| t.into_owned()))
}

/// `address_state_codec.state(value)`, `None` as [`PyValue::Null`].
pub(crate) fn state_value(value: &Value) -> Result<PyValue, PyError> {
    Ok(state_codec::state(stored(value))?.unwrap_or(PyValue::Null))
}

/// `_text(value, name, empty=...)`: a str of at most 512 characters without control
/// characters, not blank unless `empty`.
pub fn text<'a>(value: &'a str, name: &str, empty: bool) -> Result<&'a str, PyError> {
    let blank = !empty && py_text::strip(value).is_empty();
    if blank || value.chars().count() > 512 || value.chars().any(|c| u32::from(c) < 32) {
        return Err(value_error(format!("Invalid {name}")));
    }
    Ok(value)
}

/// `_limit(value, maximum=...)`.
pub fn limit(value: i64, maximum: i64) -> Result<i64, PyError> {
    if !(1..=maximum).contains(&value) {
        return Err(value_error(format!(
            "limit must be between 1 and {maximum}"
        )));
    }
    Ok(value)
}

/// `_sources(source_ids)`: the checked ids, sorted and distinct.
pub fn sources(source_ids: &[String]) -> Result<Vec<String>, PyError> {
    let mut out = BTreeSet::new();
    for value in source_ids {
        out.insert(text(value, "source_id", false)?.to_string());
    }
    Ok(out.into_iter().collect())
}

/// `_watermark(value, name)`.
pub fn watermark(value: i64, name: &str) -> Result<i64, PyError> {
    if value < 0 {
        return Err(value_error(format!("Invalid {name}")));
    }
    Ok(value)
}

/// `regional_version(conn, source_id)`.
pub fn regional_version(conn: &Connection, source_id: &str) -> Result<RegionalVersion, PyError> {
    let text = "SELECT
        (SELECT id FROM snapshots WHERE source_id=? ORDER BY id DESC LIMIT 1),
        (SELECT revision FROM source_catalogs WHERE source_id=?)";
    let found = first(conn, text, [source_id, source_id], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    found.ok_or_else(none_subscript)
}

/// The UTC time of an instant (years 1..=9999; the clock never leaves them).
pub(crate) fn naive(at: jiff::Timestamp) -> Naive {
    Naive::from_unix_us(at.as_microsecond()).unwrap_or(Naive(0))
}

/// `iso(dt)` of a UTC time: whole seconds, `+00:00`.
pub fn iso(at: Naive) -> String {
    let ((y, mo, d), (h, mi, s, _)) = (at.ymd(), at.time());
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}+00:00")
}

/// `iso(moment)` of an aware time.
pub fn iso_when(moment: &When) -> String {
    iso(Naive(moment.local.0 - moment.offset))
}

/// An aware UTC `datetime`.
pub fn utc(at: Naive) -> When {
    When::at(at, 0, Tz::Utc)
}

fn overflow(message: impl Into<String>) -> PyError {
    PyError::new("OverflowError", message)
}

/// `timedelta(seconds=seconds)` in microseconds (rounded half to even), with its
/// `OverflowError`s.
pub fn timedelta_us(seconds: f64) -> Result<i64, PyError> {
    let us = (seconds * 1e6).round_ties_even();
    let days = (us / 86_400e6).floor();
    if !(-2_147_483_648.0..=2_147_483_647.0).contains(&days) {
        return Err(overflow("Python int too large to convert to C int"));
    }
    if days.abs() > 999_999_999.0 {
        return Err(overflow(format!(
            "days={days}; must have magnitude <= 999999999"
        )));
    }
    // |us| < 10^9 days in microseconds: exact in i64.
    Ok(us as i64)
}

/// `at - timedelta(microseconds=us)`.
pub fn minus(at: Naive, us: i64) -> Result<Naive, PyError> {
    let back = us
        .checked_neg()
        .ok_or_else(|| overflow(py_datetime::OUT_OF_RANGE));
    at.checked_add(back?)
        .ok_or_else(|| overflow(py_datetime::OUT_OF_RANGE))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn adler32(data: &[u8]) -> i64 {
    i64::from(zlib_rs::adler32::adler32(1, data))
}

impl IntegrationStore {
    /// `IntegrationStore(db, journal_codec=..., reference_settings=...)` with the wall clock,
    /// OS tokens and epochs, and the `log` crate.
    pub fn new(
        db: Arc<Database>,
        journal_codec: &str,
        settings: SettingsSource,
    ) -> Result<Self, PyError> {
        Self::with_env(db, journal_codec, settings, Env::default())
    }

    /// [`IntegrationStore::new`] with the clock, tokens, epochs and log of `env`: runs the
    /// schema and its migrations in one transaction, then checks the high-water record.
    pub fn with_env(
        db: Arc<Database>,
        journal_codec: &str,
        settings: SettingsSource,
        env: Env,
    ) -> Result<Self, PyError> {
        let journal_codec = Codec::parse(journal_codec)?;
        let store = IntegrationStore {
            db,
            journal_codec,
            settings,
            env,
            inner: Mutex::new(Inner {
                dictionaries: HashMap::new(),
                fallbacks: 0,
                repair_rows: REPAIR_START_ROWS,
            }),
            high_water_lock: Mutex::new(()),
        };
        store.db.transaction(|conn| {
            for statement in sql::SCHEMA {
                exec(conn, statement, [])?;
            }
            if !columns(conn, "integration_watches")?.contains("expires_at") {
                exec(
                    conn,
                    "ALTER TABLE integration_watches ADD COLUMN expires_at TEXT",
                    [],
                )?;
            }
            migrate_grouped_journal(conn)?;
            store.migrate_feed(conn)
        })?;
        store.check_high_water()?;
        Ok(store)
    }

    fn log(&self, level: log::Level, text: &str) {
        (self.env.log)(level, text);
    }

    pub(crate) fn now(&self) -> Naive {
        naive((self.env.clock)())
    }

    pub(crate) fn token(&self) -> String {
        (self.env.token)()
    }

    fn settings(&self) -> StoreSettings {
        (self.settings)()
    }

    /// `_migrate_feed`: sequence columns, their indexes and counters.
    fn migrate_feed(&self, conn: &Connection) -> Result<(), PyError> {
        let existing = columns(conn, "integration_addresses")?;
        for name in ["touch_seq", "content_seq"] {
            if !existing.contains(name) {
                let text = format!("ALTER TABLE integration_addresses ADD COLUMN {name} INTEGER");
                exec(conn, &text, [])?;
            }
        }
        for statement in sql::FEED_SCHEMA {
            exec(conn, statement, [])?;
        }
        let empty: i64 = scalar(
            conn,
            "SELECT NOT EXISTS(SELECT 1 FROM integration_addresses)",
            [],
        )?;
        let cursor = cursor(conn)?;
        let epoch = self.new_epoch(None)?;
        let meta = [
            ("touch_seq", 0),
            ("feed_epoch", epoch),
            ("feed_event_cursor", cursor),
            ("fallbacks_materialized", empty),
        ];
        for (name, value) in meta {
            let text = "INSERT OR IGNORE INTO integration_meta(name,value) VALUES(?,?)";
            exec(conn, text, params![name, value])?;
        }
        if cursor > meta_value(conn, "feed_event_cursor")? {
            let reason = "the journal holds events of a program without the state feed";
            self.rotate_epoch(conn, reason)?;
            let text = "UPDATE integration_meta SET value=? WHERE name='feed_event_cursor'";
            exec(conn, text, [cursor])?;
        }
        Ok(())
    }

    /// `feed_epoch.new_epoch(previous)` over the store's random bits.
    fn new_epoch(&self, previous: Option<i64>) -> Result<FeedEpoch, PyError> {
        loop {
            let bits = (self.env.random_bits)().map_err(epoch_error)?;
            // 52 bits always fit in i64.
            let value = i64::try_from(bits | 1).unwrap_or(1);
            if Some(value) != previous {
                return Ok(value);
            }
        }
    }

    /// `_rotate_epoch`: `feed_epoch.rotate_feed_epoch(conn)` and the warning.
    fn rotate_epoch(&self, conn: &Connection, reason: &str) -> Result<Option<FeedEpoch>, PyError> {
        let found = first(
            conn,
            "SELECT value FROM integration_meta WHERE name='feed_epoch'",
            [],
            |r| r.get::<_, Value>(0),
        );
        let epoch = match found {
            Err(e) if e.class == "OperationalError" => None,
            Err(e) => return Err(e),
            Ok(None) => None,
            Ok(Some(previous)) => {
                let previous = match previous {
                    Value::Integer(i) => Some(i),
                    _ => None,
                };
                let epoch = self.new_epoch(previous)?;
                let text = "UPDATE integration_meta SET value=? WHERE name='feed_epoch'";
                exec(conn, text, [epoch])?;
                Some(epoch)
            }
        };
        let text = format!("State feed epoch rotated: {reason}; clients restart the feed");
        self.log(log::Level::Warn, &text);
        Ok(epoch)
    }

    /// `rotate_feed_epoch(reason)` (default reason `"operator request"`).
    pub fn rotate_feed_epoch(&self, reason: &str) -> Result<Option<FeedEpoch>, PyError> {
        self.db.transaction(|conn| self.rotate_epoch(conn, reason))
    }

    /// `grouped_journal_sources()`, sorted.
    pub fn grouped_journal_sources(&self) -> Result<BTreeSet<String>, PyError> {
        self.db.snapshot_read(|conn| self.grouped_sources_in(conn))
    }

    fn configured_grouped_sources(&self) -> BTreeSet<String> {
        self.settings()
            .grouped_journal_sources
            .into_iter()
            .collect()
    }

    pub(crate) fn grouped_sources_in(
        &self,
        conn: &Connection,
    ) -> Result<BTreeSet<String>, PyError> {
        let mut out = self.configured_grouped_sources();
        let text = "SELECT source_id FROM integration_grouped_journal_cutovers";
        out.extend(rows(conn, text, [], |r| r.get::<_, String>(0))?);
        Ok(out)
    }

    /// `_high_water_file`: `<database>.feed-hw`, `None` in memory.
    pub fn high_water_file(&self) -> Option<PathBuf> {
        let path = self.db.path.to_string_lossy();
        if path.is_empty() || path == ":memory:" {
            return None;
        }
        Some(PathBuf::from(format!("{path}.feed-hw")))
    }

    /// `_check_high_water`: a database whose counter is below the recorded high water went
    /// backwards (a file-level restore): a new epoch. Then the record is written again.
    fn check_high_water(&self) -> Result<(), PyError> {
        let Some(target) = self.high_water_file() else {
            return Ok(());
        };
        let saved = match py_io::read_text(&target.to_string_lossy(), py_io::Encoding::Utf8) {
            Err(e) if e.class == "FileNotFoundError" => None,
            Err(_) => self.unreadable(),
            Ok(text) => match py_value::loads(&text) {
                // RecursionError (nested past the JSON limit) included, as in the original.
                Err(_) => self.unreadable(),
                Ok(value) => match record(&value) {
                    Some(found) => Some(found),
                    None => self.unreadable(),
                },
            },
        };
        if let Some((epoch, high_water)) = saved {
            self.db.transaction(|conn| {
                let same = PyInt::Small(meta_value(conn, "feed_epoch")?) == epoch;
                if same && below(meta_value(conn, "touch_seq")?, &high_water) {
                    let reason = "the database is older than its recorded high water";
                    self.rotate_epoch(conn, reason)?;
                }
                Ok(())
            })?;
        }
        match self.write_feed_high_water() {
            Err(e) if is_os_error(e.class) => {
                self.log(
                    log::Level::Warn,
                    "State feed high-water record cannot be written",
                );
                Ok(())
            }
            Err(e) => Err(e),
            Ok(_) => Ok(()),
        }
    }

    fn unreadable<T>(&self) -> Option<T> {
        let text = "State feed high-water record is unreadable; it is rewritten";
        self.log(log::Level::Warn, text);
        None
    }

    /// `write_feed_high_water()`: records the epoch and counter next to the database.
    pub fn write_feed_high_water(&self) -> Result<Option<HighWater>, PyError> {
        let Some(target) = self.high_water_file() else {
            return Ok(None);
        };
        let _hw_guard = lock(&self.high_water_lock);
        let value = self.db.snapshot_read(|conn| {
            Ok(HighWater {
                epoch: meta_value(conn, "feed_epoch")?,
                high_water: meta_value(conn, "touch_seq")?,
            })
        })?;
        let mut temporary = target.clone().into_os_string();
        temporary.push(".tmp");
        let temporary = PathBuf::from(temporary);
        let text = format!(
            "{{\"epoch\": {}, \"high_water\": {}}}",
            value.epoch, value.high_water
        );
        let os = |e: py_os::OsError| PyError::new(e.class, e.to_string());
        let mut file = std::fs::File::create(&temporary)
            .map_err(|e| os(py_os::OsError::open(&e, &temporary)))?;
        std::io::Write::write_all(&mut file, text.as_bytes())
            .map_err(|e| os(py_os::OsError::open(&e, &temporary)))?;
        file.sync_all()
            .map_err(|e| os(py_os::OsError::open(&e, &temporary)))?;
        drop(file);
        py_os::replace(&temporary, &target).map_err(os)?;
        Ok(Some(value))
    }

    /// `_journal_encoder(conn, source_id)`.
    pub(crate) fn journal_encoder(
        &self,
        conn: &Connection,
        source_id: &str,
    ) -> Result<Encoder, PyError> {
        let zdict = match self.journal_codec {
            Codec::Text => return Ok(Encoder::Verbatim),
            Codec::Zlib => None,
            Codec::Zdict => {
                let text = "SELECT id,adler32,format FROM integration_codec_dicts WHERE source_id=?
                ORDER BY id DESC LIMIT 1";
                let newest = first(conn, text, [source_id], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Value>(2)?,
                    ))
                })?;
                match newest {
                    Some((id, key, format))
                        if format == Value::Integer(journal::FORMAT_PAYLOAD) =>
                    {
                        self.dictionary_bytes(conn, id, key)?
                    }
                    _ => None,
                }
            }
        };
        Ok(Encoder::Verified(zdict))
    }

    /// `_encode_verified`: a stream that does not decode to the same text is never stored;
    /// the text is stored instead and counted.
    fn encode_verified(
        &self,
        conn: &Connection,
        text: &str,
        zdict: Option<&[u8]>,
    ) -> Result<Value, PyError> {
        let value = journal::encode(text, zdict.filter(|d| !d.is_empty()));
        let back = journal::decode(
            journal::Stored::Bytes(&value),
            |_| zdict.map(<[u8]>::to_vec),
            journal::MAX_TEXT_BYTES,
        );
        if matches!(&back, Ok(Some(t)) if t == text) {
            return Ok(Value::Blob(value));
        }
        let fallback =
            "INSERT INTO integration_meta(name,value) VALUES('journal_codec_fallbacks',1)
            ON CONFLICT(name) DO UPDATE SET value=value+1";
        exec(conn, fallback, [])?;
        let count = {
            let mut inner = lock(&self.inner);
            inner.fallbacks += 1;
            inner.fallbacks
        };
        if count & (count - 1) == 0 {
            let message = format!(
                "Journal row stored as text: codec verification failed ({count} in this process)"
            );
            self.log(log::Level::Warn, &message);
        }
        Ok(Value::Text(text.to_string()))
    }

    pub(crate) fn encode(
        &self,
        encoder: &Encoder,
        conn: &Connection,
        text: String,
    ) -> Result<Value, PyError> {
        match encoder {
            Encoder::Verbatim => Ok(Value::Text(text)),
            Encoder::Verified(zdict) => self.encode_verified(conn, &text, zdict.as_deref()),
        }
    }

    /// `_dictionary_bytes(conn, dictionary_id, key)`.
    pub(crate) fn dictionary_bytes(
        &self,
        conn: &Connection,
        id: i64,
        key: i64,
    ) -> Result<Option<Vec<u8>>, PyError> {
        if let Some(found) = lock(&self.inner).dictionaries.get(&id) {
            return Ok(Some(found.clone()));
        }
        let text = "SELECT zdict FROM integration_codec_dicts WHERE id=?";
        let Some(zdict) = first(conn, text, [id], |r| r.get::<_, Value>(0))? else {
            return Ok(None);
        };
        let Value::Blob(zdict) = zdict else {
            let message = "a bytes-like object is required, not 'str'";
            return Err(PyError::new("TypeError", message));
        };
        if adler32(&zdict) != key {
            return Ok(None);
        }
        let mut inner = lock(&self.inner);
        if inner.dictionaries.len() >= DICTIONARY_CACHE {
            inner.dictionaries.clear();
        }
        inner.dictionaries.insert(id, zdict.clone());
        Ok(Some(zdict))
    }

    /// `_dictionary_for(conn, key)`: the live dictionary with this key in the caller's
    /// snapshot.
    pub(crate) fn dictionary_for(
        &self,
        conn: &Connection,
        key: u32,
    ) -> Result<Option<Vec<u8>>, PyError> {
        let text = "SELECT id,format FROM integration_codec_dicts WHERE adler32=?";
        let row = first(conn, text, [key], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Value>(1)?))
        })?;
        match row {
            Some((id, format)) if format == Value::Integer(journal::FORMAT_PAYLOAD) => {
                self.dictionary_bytes(conn, id, i64::from(key))
            }
            _ => Ok(None),
        }
    }

    /// `_address(row)`: the row as listings and event payloads show it.
    pub(crate) fn address(row: &AddressRow) -> Result<Dict, PyError> {
        let s = |v: &String| PyValue::Str(v.clone());
        Ok(IndexMap::from([
            ("address_id".to_string(), s(&row.address_id)),
            ("source_id".to_string(), s(&row.source_id)),
            ("settlement".to_string(), s(&row.settlement)),
            ("street".to_string(), s(&row.street)),
            ("building".to_string(), s(&row.building)),
            ("revision".to_string(), int(row.revision)),
            ("is_stale".to_string(), PyValue::Bool(row.is_stale != 0)),
            ("availability".to_string(), s(&row.availability)),
            (
                "last_checked_at".to_string(),
                opt_str(row.last_checked_at.as_deref()),
            ),
            ("updated_at".to_string(), s(&row.updated_at)),
            ("state".to_string(), state_value(&row.state_json)?),
        ]))
    }

    /// `_save`: one house's state, freshness, sequences, event and reference.
    fn save(
        &self,
        conn: &Connection,
        row: &AddressRow,
        state: Option<&PyValue>,
        o: Save<'_>,
    ) -> Result<bool, PyError> {
        let delta = match o.delta {
            Some(delta) => delta,
            None => delta::state_delta(&row.state_json, state, o.compress_state)?,
        };
        let changed = !delta.change_kinds.is_empty() || (row.revision == 0 && state.is_some());
        let revision = row.revision + i64::from(changed);
        let clears_reference = state.is_some() && confirmed_groups(state)?;
        let mut cleared = 0;
        if clears_reference {
            let text =
                "UPDATE integration_schedule_fallbacks SET payload_json=NULL,fingerprint=NULL
                WHERE address_id=? AND (payload_json IS NOT NULL OR fingerprint IS NOT NULL)";
            cleared = exec(conn, text, [&row.address_id])?;
        }
        let freshness = i64::from(o.is_stale) != row.is_stale
            || o.availability != row.availability
            || o.checked_at
                .is_some_and(|c| Some(c) != row.last_checked_at.as_deref());
        let old_shared = row.shared_schedule;
        let left_shared_graph =
            state.is_some() && old_shared.is_some() && o.shared_schedule.is_none();
        let stored_shared =
            if left_shared_graph || changed || (old_shared.is_some() && delta.rewritten) {
                o.shared_schedule
            } else {
                old_shared
            };
        let shared_only = o.regional_recompute
            && o.checked_at.is_none()
            && !freshness
            && cleared == 0
            && row.revision > 0
            && delta.shared_schedule_only
            && matches!((old_shared, stored_shared), (Some(old), Some(new)) if new > old);
        let untracked = row.touch_seq.is_none() || row.content_seq.is_none();
        let content = changed || cleared != 0 || delta.client_content_changed;
        if changed || delta.rewritten || freshness || cleared != 0 || untracked || left_shared_graph
        {
            let touch = if content || untracked || (freshness && !o.derived_only) {
                Some(next_touch(conn, 1)?)
            } else {
                None
            };
            let stored_value = if delta.rewritten {
                &delta.value
            } else {
                &row.state_json
            };
            let text = "UPDATE integration_addresses SET state_json=?,revision=?,is_stale=?,
                availability=?,last_checked_at=COALESCE(?,last_checked_at),updated_at=?,
                touch_seq=COALESCE(?,touch_seq),content_seq=CASE WHEN ? OR content_seq IS NULL THEN ? ELSE content_seq END,
                shared_schedule=?
                WHERE address_id=?";
            let updated = if changed { o.now } else { &row.updated_at };
            let p = params![
                stored_value,
                revision,
                i64::from(o.is_stale),
                o.availability,
                o.checked_at,
                updated,
                touch,
                i64::from(content),
                touch,
                stored_shared,
                row.address_id
            ];
            exec(conn, text, p)?;
        }
        if shared_only && o.suppress_shared_event {
            let text =
                "INSERT OR IGNORE INTO integration_grouped_journal_cutovers(source_id) VALUES(?)";
            exec(conn, text, [&row.source_id])?;
        } else if changed {
            let kind = if row.revision == 0 {
                "baseline"
            } else {
                "address_changed"
            };
            let checked = o.checked_at.filter(|c| !c.is_empty());
            let kinds = delta.change_kinds.iter().map(|k| PyValue::Str(k.clone()));
            let mut payload = row_identity(row);
            payload.extend([
                ("revision".to_string(), int(revision)),
                ("state".to_string(), state.cloned().unwrap_or(PyValue::Null)),
                ("is_stale".to_string(), PyValue::Bool(o.is_stale)),
                (
                    "availability".to_string(),
                    PyValue::Str(o.availability.into()),
                ),
                (
                    "last_checked_at".to_string(),
                    opt_str(checked.or(row.last_checked_at.as_deref())),
                ),
                ("updated_at".to_string(), PyValue::Str(o.now.into())),
                ("change_kinds".to_string(), PyValue::List(kinds.collect())),
            ]);
            if clears_reference {
                payload.insert("schedule_fallback".into(), PyValue::Null);
            }
            let event = Event {
                address_id: &row.address_id,
                source_id: &row.source_id,
                kind,
                revision,
                now: o.now,
                shared_schedule: stored_shared,
                shared_schedule_only: shared_only,
            };
            self.insert_event(conn, &event, &PyValue::Dict(payload), o.journal)?;
        } else if left_shared_graph {
            let payload = dict([
                ("address_id", PyValue::Str(row.address_id.clone())),
                ("source_id", PyValue::Str(row.source_id.clone())),
                ("revision", int(revision)),
                ("state", state.cloned().unwrap_or(PyValue::Null)),
            ]);
            let event = Event {
                address_id: &row.address_id,
                source_id: &row.source_id,
                kind: PROVENANCE_EVENT,
                revision,
                now: o.now,
                shared_schedule: None,
                shared_schedule_only: false,
            };
            self.insert_event(conn, &event, &payload, o.journal)?;
        }
        if delta.reference_inputs_changed {
            let key = row.key();
            let moment = parse_iso(o.now)?;
            if has_reference_or_hint(conn, &row.address_id, &key, &moment)? {
                let current = address_row(conn, &row.address_id)?.ok_or_else(none_subscript)?;
                let settings = self.settings();
                let reference =
                    reference_schedule(conn, &key, state, &settings.reference, &moment, None)?;
                self.store_reference(conn, &current, reference.as_ref(), o.now, o.journal)?;
            }
        }
        Ok(changed)
    }

    /// `_insert_event`: the journal stores the canonical text itself or its lossless
    /// encoding; the fence follows the newest cursor.
    pub(crate) fn insert_event(
        &self,
        conn: &Connection,
        event: &Event<'_>,
        payload: &PyValue,
        journal: Option<&Encoder>,
    ) -> Result<(), PyError> {
        let own;
        let encoder = match journal {
            Some(encoder) => encoder,
            None => {
                own = self.journal_encoder(conn, event.source_id)?;
                &own
            }
        };
        let event_id = self.token();
        let stored = self.encode(encoder, conn, canonical(payload))?;
        let text = "INSERT INTO integration_events(event_id,address_id,source_id,kind,revision,
            occurred_at,payload_json,shared_schedule,shared_schedule_only) VALUES(?,?,?,?,?,?,?,?,?)";
        let only = event.shared_schedule_only.then_some(1);
        let p = params![
            event_id,
            event.address_id,
            event.source_id,
            event.kind,
            event.revision,
            event.now,
            stored,
            event.shared_schedule,
            only
        ];
        exec(conn, text, p)?;
        self.db
            .change_signal()
            .pending
            .store(true, Ordering::SeqCst);
        let fence = "UPDATE integration_meta SET value=(SELECT seq FROM sqlite_sequence
            WHERE name='integration_events') WHERE name='feed_event_cursor'";
        exec(conn, fence, [])?;
        Ok(())
    }

    /// `_store_reference`: materialize one reference schedule; an event and a content touch
    /// only for a real change.
    fn store_reference(
        &self,
        conn: &Connection,
        row: &AddressRow,
        reference: Option<&PyValue>,
        now: &str,
        journal: Option<&Encoder>,
    ) -> Result<bool, PyError> {
        let text = "SELECT payload_json,fingerprint,revision FROM integration_schedule_fallbacks WHERE address_id=?";
        let old = first(conn, text, [&row.address_id], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        if old.is_none() && reference.is_none() {
            return Ok(false);
        }
        let fingerprint = reference_content_fingerprint(reference)?;
        let stored = old.as_ref().and_then(|o| o.1.clone());
        let changed = fingerprint != stored
            && match &old {
                None | Some((None, _, _)) => true,
                Some((Some(payload), _, _)) => {
                    let loaded = db::loads(payload)?;
                    let loaded = Some(&loaded).filter(|v| !matches!(v, PyValue::Null));
                    fingerprint != reference_content_fingerprint(loaded)?
                }
            };
        let revision = old.as_ref().map_or(0, |o| o.2) + i64::from(changed);
        let payload = reference.map(canonical);
        let differs = old.as_ref().is_none_or(|o| payload != o.0);
        if old.is_none() || changed || fingerprint != stored || differs {
            let text = "INSERT INTO integration_schedule_fallbacks VALUES(?,?,?,?,?)
                ON CONFLICT(address_id) DO UPDATE SET payload_json=excluded.payload_json,
                fingerprint=excluded.fingerprint,revision=excluded.revision,updated_at=excluded.updated_at";
            exec(
                conn,
                text,
                params![row.address_id, payload, fingerprint, revision, now],
            )?;
        }
        if changed {
            let touch = next_touch(conn, 1)?;
            let text =
                "UPDATE integration_addresses SET touch_seq=?,content_seq=? WHERE address_id=?";
            exec(conn, text, params![touch, touch, row.address_id])?;
            let mut payload = Self::address(row)?;
            let reference = reference.cloned().unwrap_or(PyValue::Null);
            payload.insert("schedule_fallback".into(), reference);
            payload.insert("fallback_revision".into(), int(revision));
            let event = Event {
                address_id: &row.address_id,
                source_id: &row.source_id,
                kind: "schedule_fallback_changed",
                revision: row.revision,
                now,
                shared_schedule: row.shared_schedule,
                shared_schedule_only: false,
            };
            self.insert_event(conn, &event, &PyValue::Dict(payload), journal)?;
        }
        Ok(changed)
    }

    /// `save_schedule_fallback(key, reference, create=...)`: journal a reference schedule
    /// separately; never promote a house baseline.
    pub fn save_schedule_fallback(
        &self,
        key: &Key,
        reference: Option<&PyValue>,
        create: bool,
    ) -> Result<bool, PyError> {
        let now = iso(self.now());
        self.db.transaction(|conn| {
            let row = match key_row(conn, key)? {
                Some(row) => row,
                None if reference.is_none() || !create => return Ok(false),
                None => self.insert_pending(conn, key, &now)?,
            };
            let state = state_value(&row.state_json)?;
            let state = Some(&state).filter(|s| !matches!(s, PyValue::Null));
            let reference = if confirmed_groups(state)? {
                None
            } else {
                reference
            };
            self.store_reference(conn, &row, reference, &now, None)
        })
    }

    /// `materialize_reference(key, create=..., now=...)`: compute and store a house's
    /// reference from its stored state in one transaction.
    pub fn materialize_reference(
        &self,
        key: &Key,
        create: bool,
        now: Option<When>,
    ) -> Result<bool, PyError> {
        let moment = now.unwrap_or_else(|| utc(self.now()));
        self.db.transaction(|conn| {
            let row = key_row(conn, key)?;
            let state = match &row {
                Some(row) => state_value(&row.state_json)?,
                None => PyValue::Null,
            };
            let state = Some(&state).filter(|s| !matches!(s, PyValue::Null));
            let settings = self.settings().reference;
            let reference = reference_schedule(conn, key, state, &settings, &moment, None)?;
            let now = iso_when(&moment);
            let row = match row {
                Some(row) => row,
                None if reference.is_none() || !create => return Ok(false),
                None => self.insert_pending(conn, key, &now)?,
            };
            self.store_reference(conn, &row, reference.as_ref(), &now, None)
        })
    }

    /// `refresh_references(source_ids, now=..., batch=..., budget=..., clock=...)`:
    /// re-materialize the references of existing houses with a hint or a stored reference, in
    /// time-boxed transactions. The number of changed references.
    pub fn refresh_references(
        &self,
        source_ids: &[String],
        now: Option<When>,
        batch: i64,
        budget: f64,
        clock: &mut dyn FnMut() -> f64,
    ) -> Result<i64, PyError> {
        let sources = sources(source_ids)?;
        if sources.is_empty() {
            return Ok(0);
        }
        let names: Vec<&str> = sources.iter().map(String::as_str).collect();
        let page = reference_candidates_rs::port::api::REFERENCE_PAGE_SIZE;
        let found =
            reference_candidates_rs::port::api::reference_candidates(&*self.db, &names, page);
        let mut pending: std::collections::VecDeque<String> = found.map_err(sql)?.into();
        let mut changed = 0;
        let mut regional = address_schedule_fallback_rs::port::api::RegionalMemo::default();
        while !pending.is_empty() {
            let moment = now.unwrap_or_else(|| utc(self.now()));
            self.db.transaction(|conn| {
                let (started, mut done) = (clock(), 0);
                while done < batch {
                    let Some(id) = pending.pop_front() else {
                        break;
                    };
                    done += 1;
                    let Some(row) = address_row(conn, &id)? else {
                        continue;
                    };
                    let state = state_value(&row.state_json)?;
                    let state = Some(&state).filter(|s| !matches!(s, PyValue::Null));
                    let settings = self.settings().reference;
                    let reference = reference_schedule(
                        conn,
                        &row.key(),
                        state,
                        &settings,
                        &moment,
                        Some(&mut regional),
                    )?;
                    let now = iso_when(&moment);
                    changed += i64::from(self.store_reference(
                        conn,
                        &row,
                        reference.as_ref(),
                        &now,
                        None,
                    )?);
                    if clock() - started >= budget {
                        break;
                    }
                }
                Ok(())
            })?;
        }
        Ok(changed)
    }

    /// `repair_untracked(limit=..., budget=..., chunk=..., clock=...)`: fresh sequences for
    /// rows without them, in one time-boxed transaction; the rows repaired (0: none left).
    pub fn repair_untracked(
        &self,
        limit_rows: Option<i64>,
        budget: f64,
        chunk: i64,
        clock: &mut dyn FnMut() -> f64,
    ) -> Result<i64, PyError> {
        let adaptive = limit_rows.is_none();
        let rows_limit = limit(
            limit_rows.unwrap_or_else(|| lock(&self.inner).repair_rows),
            1000,
        )?;
        let untracked = "SELECT EXISTS(SELECT 1 FROM integration_addresses
                    WHERE touch_seq IS NULL OR content_seq IS NULL)";
        if self.db.read(|conn| scalar::<i64>(conn, untracked, []))? == 0 {
            return Ok(0);
        }
        let mut repaired = 0;
        let mut started = 0.0;
        self.db.transaction(|conn| {
            started = clock();
            let text = "SELECT rowid FROM integration_addresses
                WHERE touch_seq IS NULL OR content_seq IS NULL LIMIT ?";
            let rowids = rows(conn, text, [rows_limit], |r| r.get::<_, i64>(0))?;
            if chunk == 0 {
                return Err(value_error("range() arg 3 must not be zero"));
            }
            let step = usize::try_from(chunk).unwrap_or(0);
            if step == 0 {
                return Ok(());
            }
            for part in rowids.chunks(step) {
                let n = i64::try_from(part.len()).unwrap_or(i64::MAX);
                let last = next_touch(conn, n)?;
                let update =
                    "UPDATE integration_addresses SET touch_seq=?,content_seq=? WHERE rowid=?";
                for (value, rowid) in (last - n + 1..=last).zip(part) {
                    exec(conn, update, params![value, value, rowid])?;
                }
                repaired += n;
                if clock() - started >= budget {
                    break;
                }
            }
            Ok(())
        })?;
        let elapsed = clock() - started;
        if adaptive && repaired != 0 {
            let target = repaired as f64 * budget / elapsed.max(1e-6);
            if target.is_nan() {
                return Err(value_error("cannot convert float NaN to integer"));
            }
            if target.is_infinite() {
                return Err(overflow("cannot convert float infinity to integer"));
            }
            // Saturating: the result is bounded by 1000 below.
            let target = target as i64;
            let size = 16.max(1000.min(repaired * 2).min((repaired / 2).max(target)));
            lock(&self.inner).repair_rows = size;
        }
        Ok(repaired)
    }

    /// `set_references_materialized()`: every hinted house has been materialized once.
    pub fn set_references_materialized(&self) -> Result<(), PyError> {
        self.db.transaction(|conn| {
            let text = "UPDATE integration_meta SET value=1 WHERE name='fallbacks_materialized' AND value<>1";
            exec(conn, text, []).map(|_| ())
        })
    }

    fn insert_pending(
        &self,
        conn: &Connection,
        key: &Key,
        now: &str,
    ) -> Result<AddressRow, PyError> {
        let address_id = self.token();
        let text = "INSERT INTO integration_addresses
            (address_id,source_id,settlement,street,building,is_stale,availability,updated_at)
            VALUES(?,?,?,?,?,1,'pending',?)";
        let [a, b, c, d] = key;
        exec(conn, text, params![address_id, a, b, c, d, now])?;
        address_row(conn, &address_id)?.ok_or_else(none_subscript)
    }

    /// `project_street(source_id, settlement, street, states, ...)`: every house state and
    /// its event in the same transaction; the number of houses whose revision changed.
    pub fn project_street(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
        states: &IndexMap<String, PyValue>,
        p: &Projection<'_>,
    ) -> Result<i64, PyError> {
        let source_id = text(source_id, "source_id", false)?;
        let settlement = text(settlement, "settlement", true)?;
        let street = text(street, "street", !settlement.is_empty())?;
        let set = |v: &[String]| v.iter().cloned().collect::<BTreeSet<String>>();
        let invalid = set(&p.invalid_buildings);
        let observed = p.checked_buildings.as_deref().map(set);
        let aged = set(&p.stale_buildings);
        let waiting_houses = set(&p.waiting_buildings);
        let scope = p.checked_scope.as_deref().map(set);
        let shared_buildings = set(&p.shared_schedule_buildings);
        let shared_snapshot = p.expected_region.and_then(|r| r.0);
        let grouping = p.regional_recompute
            && !p.checked
            && self.configured_grouped_sources().contains(source_id);
        let place = [source_id, settlement, street];
        let (mode, old_values) = self.db.snapshot_read(|conn| {
            let mode = state_codec::enabled(conn).map_err(sql)?;
            let text = "SELECT building,state_json FROM integration_addresses
                WHERE source_id=? AND settlement=? AND street=?";
            let old = rows(conn, text, place, |r| {
                Ok((r.get::<_, String>(0)?, r.get(1)?))
            })?;
            Ok((mode, old.into_iter().collect::<IndexMap<String, Value>>()))
        })?;
        let mut deltas = IndexMap::new();
        for (building, state) in states {
            text(building, "building", false)?;
            if !matches!(state, PyValue::Dict(_)) {
                return Err(value_error("state must be a normalized object"));
            }
            let old = old_values.get(building).unwrap_or(&Value::Null);
            deltas.insert(
                building.clone(),
                delta::state_delta(old, Some(state), mode)?,
            );
        }
        for (building, value) in &old_values {
            if !states.contains_key(building) && (p.mark_missing || invalid.contains(building)) {
                deltas.insert(building.clone(), delta::state_delta(value, None, mode)?);
            }
        }
        self.db.transaction(|conn| {
            if let Some(expected) = p.expected_region
                && regional_version(conn, source_id)? != expected
            {
                return Err(PyError::new(REGIONAL_VERSION_CHANGED, source_id));
            }
            let now = iso(self.now());
            let text = "SELECT * FROM integration_addresses WHERE source_id=? AND settlement=? AND street=?";
            let existing = rows(conn, text, place, AddressRow::read)?;
            let existing: IndexMap<String, AddressRow> =
                existing.into_iter().map(|r| (r.building.clone(), r)).collect();
            let journal = self.journal_encoder(conn, source_id)?;
            let compress_state = state_codec::enabled(conn).map_err(sql)?;
            let subscribed = if grouping {
                subscribed_buildings(conn, source_id, settlement, street)?
            } else {
                BTreeSet::new()
            };
            let mut valid_delta = |row: &AddressRow| {
                let old = old_values.get(&row.building).unwrap_or(&Value::Null);
                if mode == compress_state && *old == row.state_json {
                    deltas.shift_remove(&row.building)
                } else {
                    None
                }
            };
            let mut count = 0;
            for (building, state) in states {
                let row = match existing.get(building) {
                    Some(row) => row.clone(),
                    None => {
                        let address_id = self.token();
                        let text = "INSERT INTO integration_addresses(address_id,source_id,settlement,street,building,updated_at)
                        VALUES(?,?,?,?,?,?)";
                        let p = params![address_id, source_id, settlement, street, building, now];
                        exec(conn, text, p)?;
                        address_row(conn, &address_id)?.ok_or_else(none_subscript)?
                    }
                };
                let in_scope = scope.as_ref().is_none_or(|s| s.contains(building));
                let actually_checked =
                    p.checked && in_scope && observed.as_ref().is_none_or(|o| o.contains(building));
                let waiting = waiting_houses.contains(building)
                    || (p.checked && in_scope && observed.as_ref().is_some_and(|o| !o.contains(building)));
                let existing_stale = row.is_stale != 0 && !actually_checked;
                let old_cache = p.stale_cache || aged.contains(building);
                let availability = if waiting {
                    "waiting"
                } else if existing_stale {
                    row.availability.as_str()
                } else if old_cache {
                    "stale"
                } else {
                    "available"
                };
                let successful_check = match p.checked_at_by_building.as_ref().and_then(|m| m.get(building)) {
                    Some(at) => at.as_deref(),
                    None => p.checked_at,
                };
                let checked_at = if actually_checked || row.revision == 0 {
                    successful_check
                } else {
                    None
                };
                let shared = shared_buildings.contains(building).then_some(shared_snapshot).flatten();
                let save = Save {
                    checked_at,
                    journal: Some(&journal),
                    compress_state,
                    delta: valid_delta(&row),
                    shared_schedule: shared,
                    regional_recompute: p.regional_recompute && !p.checked,
                    suppress_shared_event: grouping && !subscribed.contains(building),
                    ..Save::new(&now, waiting || existing_stale || old_cache, availability)
                };
                count += i64::from(self.save(conn, &row, Some(state), save)?);
            }
            for (building, row) in &existing {
                if states.contains_key(building) || (!p.mark_missing && !invalid.contains(building)) {
                    continue;
                }
                let availability = if observed.is_some() {
                    "waiting"
                } else if invalid.contains(building) {
                    "invalid"
                } else {
                    "missing"
                };
                let save = Save {
                    journal: Some(&journal),
                    delta: valid_delta(row),
                    ..Save::new(&now, true, availability)
                };
                count += i64::from(self.save(conn, row, None, save)?);
            }
            Ok(count)
        })
    }

    /// `expire_states(max_age_seconds, limit=...)`: mark aged observations once without
    /// advancing their real check time.
    pub fn expire_states(&self, max_age_seconds: f64, rows_limit: i64) -> Result<i64, PyError> {
        if !max_age_seconds.is_finite() || max_age_seconds <= 0.0 {
            return Err(value_error(
                "Observation age must be a positive finite number",
            ));
        }
        limit(rows_limit, 1000)?;
        let now = self.now();
        let cutoff = iso(minus(now, timedelta_us(max_age_seconds)?)?);
        let observed_at = iso(now);
        self.db.transaction(|conn| {
            let text = "SELECT * FROM integration_addresses WHERE is_stale=0
                AND (last_checked_at IS NULL OR last_checked_at<?)
                ORDER BY last_checked_at,address_id LIMIT ?";
            let found = rows(conn, text, params![cutoff, rows_limit], AddressRow::read)?;
            for row in &found {
                let save = Save {
                    derived_only: true,
                    ..Save::new(&observed_at, true, "stale")
                };
                self.save(conn, row, None, save)?;
            }
            Ok(i64::try_from(found.len()).unwrap_or(i64::MAX))
        })
    }

    /// `mark_street_stale(source_id, settlement, street, checked=...)` (`checked` is unused).
    pub fn mark_street_stale(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> Result<i64, PyError> {
        let now = iso(self.now());
        self.db.transaction(|conn| {
            let text = "SELECT * FROM integration_addresses WHERE source_id=? AND settlement=? AND street=?";
            let found = rows(conn, text, [source_id, settlement, street], AddressRow::read)?;
            let changed = found
                .iter()
                .filter(|r| r.is_stale == 0 || r.availability != "unavailable")
                .count();
            for row in &found {
                self.save(conn, row, None, Save::new(&now, true, "unavailable"))?;
            }
            Ok(i64::try_from(changed).unwrap_or(i64::MAX))
        })
    }

    /// `addresses(source_ids, source_id=..., settlement=..., street=..., limit=...,
    /// offset=..., current_catalog_only=..., with_states=...)`.
    pub fn addresses(
        &self,
        source_ids: &[String],
        q: &AddressQuery<'_>,
    ) -> Result<AddressPage, PyError> {
        let sources = sources(source_ids)?;
        limit(q.limit, 100)?;
        if q.offset < 0 {
            return Err(value_error("Invalid offset"));
        }
        let mut clauses = vec![if sources.is_empty() {
            "0".to_string()
        } else {
            format!("source_id IN ({})", placeholders(sources.len()))
        }];
        let mut values = texts(&sources);
        if q.current_catalog_only {
            clauses.push("EXISTS(SELECT 1 FROM streets AS current_street
                WHERE current_street.source_id=integration_addresses.source_id
                  AND current_street.name=CASE WHEN integration_addresses.settlement=''
                      THEN integration_addresses.street ELSE integration_addresses.settlement || ', ' || integration_addresses.street END)".to_string());
        }
        let fields = [
            ("source_id", q.source_id),
            ("settlement", q.settlement),
            ("street", q.street),
        ];
        for (field, value) in fields {
            if let Some(value) = value {
                clauses.push(format!("{field}=?"));
                values.push(Value::Text(value.to_string()));
            }
        }
        let filter = clauses.join(" AND ");
        let columns = if q.with_states {
            "*"
        } else {
            "address_id,source_id,settlement,street,building"
        };
        let now = self.now();
        self.db.snapshot_read(|conn| {
            let count = format!("SELECT COUNT(*) FROM integration_addresses WHERE {filter}");
            let total: i64 = scalar(conn, &count, params_from_iter(&values))?;
            let text = format!(
                "SELECT {columns} FROM integration_addresses WHERE {filter} ORDER BY source_id,settlement,street,building,address_id LIMIT ? OFFSET ?"
            );
            let mut all = values.clone();
            all.extend([Value::Integer(q.limit), Value::Integer(q.offset)]);
            let addresses = if q.with_states {
                let found = rows(conn, &text, params_from_iter(&all), AddressRow::read)?;
                let mut out = Vec::new();
                for row in &found {
                    let mut item = Self::address(row)?;
                    let state = item.get("state").cloned().unwrap_or(PyValue::Null);
                    item.insert("state".into(), current_state(&state, now)?);
                    out.push(PyValue::Dict(item));
                }
                out
            } else {
                let names = ["address_id", "source_id", "settlement", "street", "building"];
                rows(conn, &text, params_from_iter(&all), |r| {
                    let mut item = Dict::new();
                    for (i, name) in names.iter().enumerate() {
                        item.insert(name.to_string(), PyValue::Str(r.get(i)?));
                    }
                    Ok(PyValue::Dict(item))
                })?
            };
            // A Python int: past i64 (the routes' offset reaches MAX_SQL_INT) it is past the total.
            let end = q.offset.checked_add(q.limit);
            Ok(AddressPage {
                addresses,
                total,
                next_offset: end.filter(|end| *end < total),
                cursor: cursor(conn)?,
            })
        })
    }

    /// `states(address_ids, source_ids, reference_settings=...)`: the current states of up
    /// to 100 houses with their reference schedules, in the requested order.
    pub fn states(
        &self,
        address_ids: &[String],
        source_ids: &[String],
        reference_settings: &ReferenceSettings,
    ) -> Result<StatesPage, PyError> {
        let sources = sources(source_ids)?;
        if address_ids.len() > 100 {
            return Err(value_error("At most 100 addresses per request"));
        }
        let mut ids: Vec<String> = Vec::new();
        for value in address_ids {
            let value = text(value, "address_id", false)?;
            if !ids.iter().any(|i| i == value) {
                ids.push(value.to_string());
            }
        }
        let lookup = format!(
            "SELECT * FROM integration_addresses WHERE address_id=? AND +source_id IN ({})",
            placeholders(sources.len())
        );
        let now = self.now();
        self.db.snapshot_read(|conn| {
            let mut found = Vec::new();
            if !sources.is_empty() {
                for id in &ids {
                    let mut values = vec![Value::Text(id.clone())];
                    values.extend(texts(&sources));
                    found.extend(rows(
                        conn,
                        &lookup,
                        params_from_iter(&values),
                        AddressRow::read,
                    )?);
                }
            }
            let mut mapping: HashMap<String, PyValue> = HashMap::new();
            for row in &found {
                let mut item = Self::address(row)?;
                if let (Some(touch), Some(content)) = (row.touch_seq, row.content_seq) {
                    item.insert("touch_seq".into(), int(touch));
                    item.insert("content_seq".into(), int(content));
                }
                let state = item.get("state").cloned().unwrap_or(PyValue::Null);
                let state = current_state(&state, now)?;
                let given = Some(&state).filter(|s| !matches!(s, PyValue::Null));
                let reference = reference_schedule(
                    conn,
                    &row.key(),
                    given,
                    reference_settings,
                    &utc(now),
                    None,
                )?;
                item.insert("state".into(), state);
                if let Some(reference) = reference {
                    item.insert("schedule_fallback".into(), reference);
                }
                mapping.insert(row.address_id.clone(), PyValue::Dict(item));
            }
            let states = ids.iter().filter_map(|id| mapping.remove(id)).collect();
            Ok(StatesPage {
                states,
                cursor: cursor(conn)?,
            })
        })
    }
}

/// A journal row to insert.
pub(crate) struct Event<'a> {
    pub address_id: &'a str,
    pub source_id: &'a str,
    pub kind: &'a str,
    pub revision: i64,
    pub now: &'a str,
    pub shared_schedule: Option<i64>,
    pub shared_schedule_only: bool,
}

fn epoch_error(e: FeedEpochError) -> PyError {
    match e {
        FeedEpochError::Random(e) => PyError::new("OSError", e.to_string()),
        FeedEpochError::Sqlite(e) => PyError::new(sqlite_error_class(&e), e.to_string()),
    }
}

/// The identity fields of an event payload.
fn row_identity(row: &AddressRow) -> Dict {
    let s = |v: &String| PyValue::Str(v.clone());
    IndexMap::from([
        ("address_id".to_string(), s(&row.address_id)),
        ("source_id".to_string(), s(&row.source_id)),
        ("settlement".to_string(), s(&row.settlement)),
        ("street".to_string(), s(&row.street)),
        ("building".to_string(), s(&row.building)),
    ])
}

/// `current_schedule_state(state)` (at=None: the view date from the clock).
fn current_state(state: &PyValue, now: Naive) -> Result<PyValue, PyError> {
    static NONE: PyValue = PyValue::Null;
    let at = address_model_rs::port::api::At::Value(&NONE);
    let instant =
        jiff::Timestamp::from_microsecond(now.unix_us()).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    address_model_rs::port::api::current_schedule_state(state, &at, instant)
}

/// `datetime.fromisoformat(text)` of an `iso()` text.
pub(crate) fn parse_iso(text: &str) -> Result<When, PyError> {
    let (local, offset) = py_datetime::fromisoformat_checked(text).map_err(value_error)?;
    Ok(match offset {
        Some(0) => When::at(local, 0, Tz::Utc),
        Some(offset) => When::at(local, offset, Tz::Fixed),
        None => When::at(local, 0, Tz::Utc),
    })
}

/// The names of a table's columns (`PRAGMA table_info`).
fn columns(conn: &Connection, table: &str) -> Result<BTreeSet<String>, PyError> {
    let text = format!("PRAGMA table_info({table})");
    Ok(rows(conn, &text, [], |r| r.get::<_, String>("name"))?
        .into_iter()
        .collect())
}

/// `_migrate_grouped_journal`.
fn migrate_grouped_journal(conn: &Connection) -> Result<(), PyError> {
    let tables: [(&str, &[&str]); 2] = [
        ("integration_addresses", &["shared_schedule"]),
        (
            "integration_events",
            &["shared_schedule", "shared_schedule_only"],
        ),
    ];
    for (table, names) in tables {
        let existing = columns(conn, table)?;
        for name in names {
            if !existing.contains(*name) {
                exec(
                    conn,
                    &format!("ALTER TABLE {table} ADD COLUMN {name} INTEGER"),
                    [],
                )?;
            }
        }
    }
    Ok(())
}

/// `_meta(conn, name)`.
pub(crate) fn meta_value(conn: &Connection, name: &str) -> Result<i64, PyError> {
    scalar(
        conn,
        "SELECT value FROM integration_meta WHERE name=?",
        [name],
    )
}

/// `_cursor(conn)`: the newest journal cursor ever assigned (0 before the first).
pub fn cursor(conn: &Connection) -> Result<i64, PyError> {
    let text = "SELECT seq FROM sqlite_sequence WHERE name='integration_events'";
    Ok(first(conn, text, [], |r| r.get::<_, i64>(0))?.unwrap_or(0))
}

/// `_next_touch(conn, count)`: allocate `count` sequence values; the last one.
pub(crate) fn next_touch(conn: &Connection, count: i64) -> Result<i64, PyError> {
    let text = "UPDATE integration_meta SET value=value+? WHERE name='touch_seq' RETURNING value";
    scalar(conn, text, [count])
}

fn address_row(conn: &Connection, address_id: &str) -> Result<Option<AddressRow>, PyError> {
    let text = "SELECT * FROM integration_addresses WHERE address_id=?";
    first(conn, text, [address_id], AddressRow::read)
}

/// `_key_row(conn, key)`.
fn key_row(conn: &Connection, key: &Key) -> Result<Option<AddressRow>, PyError> {
    let text = "SELECT * FROM integration_addresses
            WHERE source_id=? AND settlement=? AND street=? AND building=?";
    first(conn, text, params_from_iter(key.iter()), AddressRow::read)
}

/// `_has_reference_or_hint(conn, address_id, key, now)`.
fn has_reference_or_hint(
    conn: &Connection,
    address_id: &str,
    key: &Key,
    now: &When,
) -> Result<bool, PyError> {
    let text = "SELECT 1 FROM integration_schedule_fallbacks
                WHERE address_id=? AND payload_json IS NOT NULL";
    if first(conn, text, [address_id], |_| Ok(()))?.is_some() {
        return Ok(true);
    }
    let at = Some(now.instant());
    Ok(group_lookup_rs::port::api::cached_group(conn, key, at)?.is_some())
}

/// `_subscribed_buildings(conn, source_id, settlement, street)`.
fn subscribed_buildings(
    conn: &Connection,
    source_id: &str,
    settlement: &str,
    street: &str,
) -> Result<BTreeSet<String>, PyError> {
    let exists = "SELECT 1 FROM sqlite_schema
                WHERE type='table' AND name='address_subscriptions'";
    if first(conn, exists, [], |_| Ok(()))?.is_none() {
        return Ok(BTreeSet::new());
    }
    let text = "SELECT building FROM address_subscriptions
            WHERE source_id=? AND settlement=? AND street=? AND enabled=1 AND archived=0";
    Ok(rows(conn, text, [source_id, settlement, street], |r| {
        r.get::<_, String>(0)
    })?
    .into_iter()
    .collect())
}

/// The `(epoch, high_water)` of a parsed high-water record: two ints (not bools).
fn record(value: &PyValue) -> Option<(PyInt, PyInt)> {
    let PyValue::Dict(map) = value else {
        return None;
    };
    match (map.get("epoch")?, map.get("high_water")?) {
        (PyValue::Int(epoch), PyValue::Int(high)) => Some((epoch.clone(), high.clone())),
        _ => None,
    }
}

/// Whether an exception class is `OSError` or one of its subclasses.
fn is_os_error(class: &str) -> bool {
    const NAMES: &str = "OSError FileNotFoundError PermissionError IsADirectoryError NotADirectoryError FileExistsError BlockingIOError InterruptedError TimeoutError ConnectionError BrokenPipeError";
    NAMES.split(' ').any(|n| n == class)
}

/// `value < high_water` of Python ints.
fn below(value: i64, high_water: &PyInt) -> bool {
    py_ops::cmp_int(&PyInt::Small(value), high_water).is_lt()
}

/// Whether two tuples of `_reference_inputs` are equal.
pub(crate) fn same_inputs(a: &(bool, bool, PyValue), b: &(bool, bool, PyValue)) -> bool {
    a.0 == b.0 && a.1 == b.1 && py_eq_item(&a.2, &b.2)
}

/// `a == b` of two client views or address-only states.
pub(crate) fn equal(a: &PyValue, b: &PyValue) -> bool {
    py_eq(a, b)
}
