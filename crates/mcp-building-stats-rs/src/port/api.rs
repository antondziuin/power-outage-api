//! Exact bounded aggregates over the canonical cached house inventory (`app/mcp_building_stats.py`,
//! GLOSSARY: cached building statistics).
//!
//! The scan follows `AddressStore.stored_address_inventory`'s precedence over one read-only
//! snapshot of the power database: validated house heads win; a missing house comes from the
//! explicit street head, then historical successful street responses in last-check/ID order.
//! It succeeds only with a complete aggregate; every bound it meets is a
//! `BuildingStatsUnavailable` error, never a partial count.

use indexmap::IndexMap;
use mcp_data_rs::port::api::{Authorizer, McpReader, query_slot, schema};
use py_datetime::{Aware, Naive, fromisoformat};
use py_sqlite_rows::{Cell, SqlError, each, error_name, repr_tuple};
use py_value::{PyError, PyValue};
use rusqlite::limits::Limit;
use rusqlite::{Connection, OpenFlags, ToSql};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use zlib_rs::{Inflate, InflateFlush, Status};

pub const MAX_SCAN_SECONDS: f64 = 10.0;
/// A scoped catalogue scan needs headroom under live ingestion; the all-source report keeps
/// its total deadline and every size bound.
pub const MAX_SINGLE_SOURCE_SCAN_SECONDS: f64 = 20.0;
pub const MAX_SCAN_BYTES: i64 = 512 * 1024 * 1024;
pub const MAX_SCAN_RESPONSES: i64 = 50_000;
pub const MAX_SCAN_BUILDINGS: i64 = 250_000;
pub const MAX_GROUPS: i64 = 256;
/// Only compact candidates awaiting validation of their pinned house head are retained.
pub const MAX_PENDING_BYTES: i64 = 16 * 1024 * 1024;
pub const FRESH_SECONDS: i64 = 600;
/// `mcp_data.MAX_RESULT_BYTES`: the decoded size of one cached response.
pub const MAX_RESULT_BYTES: usize = mcp_data_rs::port::api::MAX_RESULT_BYTES as usize;
/// The exception class of a scan that could not establish a complete aggregate.
pub const BUILDING_STATS_UNAVAILABLE: &str = "BuildingStatsUnavailable";
pub const CAPACITY_ERROR: &str = "MCP query capacity reached; retry shortly";
pub const DEFINITION: &str = "Unique cached houses identified by source, settlement, street and building, including houses without a known group. Validated house heads take precedence; missing houses use the explicit street head and then the newest successful historical street response. Counts describe stored provider information, not all houses in the region, current outages, electricity availability, saved subscriptions or integration projections. A multi-feed house counts once in total and once in each distinct known group; group counts can overlap. Street-wide '-' records are excluded from house totals.";
const BASIS: &str = "Last successful cached house/street observation and later failed street checks; not current electricity availability.";
const SCAN_LIMIT: &str = "Exact cached-house statistics exceeded the read-only scan limit. Retry for one source; no partial count was returned.";
const RESPONSE_SIZE: &str =
    "A cached response exceeds the exact-statistics read limit; no partial count was returned.";
const UNREADABLE: &str =
    "A cached response could not be read completely; no partial count was returned.";
const GROUP_LABELS: &str =
    "Cached group labels exceed the exact-statistics read limit; no partial count was returned.";
const STREETS: &str =
    "Too many cached streets to aggregate completely; no partial count was returned.";
const HEADS: &str =
    "Too many cached house heads to aggregate completely; no partial count was returned.";
const GROUPS: &str =
    "Too many cached groups to aggregate completely; no partial count was returned.";
const INVENTORY: &str = "The cached-house inventory is unavailable; no partial count was returned.";
const SCAN_FAILED: &str = "The exact read-only cached-house scan could not finish. Retry for one source; no partial count was returned.";
const REQUIRED: [&str; 4] = [
    "address_building_heads",
    "address_street_heads",
    "address_street_responses",
    "address_street_checks",
];
const CHECKS_SQL: &str = "SELECT settlement,street,last_attempted_at,last_error
            FROM address_street_checks WHERE source_id=?";
const HEADS_SQL: &str = "SELECT h.response_id,h.settlement,h.street,h.building,h.last_checked_at
            FROM address_building_heads h JOIN address_street_responses r ON r.id=h.response_id
                AND r.source_id=h.source_id AND r.settlement=h.settlement AND r.street=h.street
            WHERE h.source_id=?";
const RAW_SQL: &str = "SELECT raw_json FROM address_street_responses WHERE source_id=? AND id=?";
const HISTORY_SQL: &str = "SELECT r.id,r.settlement,r.street,r.last_checked_at
            FROM address_street_heads h JOIN address_street_responses r
                ON r.source_id=h.source_id AND r.settlement=h.settlement AND r.street=h.street
            WHERE h.source_id=? ORDER BY r.settlement,r.street,(r.id=h.response_id) DESC,r.last_checked_at DESC,r.id DESC";

fn unavailable(message: &str) -> PyError {
    PyError::new(BUILDING_STATS_UNAVAILABLE, message)
}

/// A JSON object of a cached response (`dict` with insertion order).
pub type Dict = IndexMap<String, PyValue>;

/// A house: (settlement, street, building) as the cache stores them.
pub type Key = (Cell, Cell, Cell);

/// `_instant`: an ISO time with an offset (`Z` included) as a UTC time; `None` for anything else.
pub fn instant(value: &Cell) -> Option<Naive> {
    let Cell::Text(value) = value else {
        return None;
    };
    let (local, offset) = fromisoformat(&value.replace('Z', "+00:00"))?;
    Aware {
        local,
        offset: offset?,
    }
    .utc()
}

/// `isoformat()` of a UTC time.
pub fn iso(at: Naive) -> String {
    Aware {
        local: at,
        offset: 0,
    }
    .iso()
}

/// `_groups`: the distinct stripped group codes of an entry and whether some items are not codes.
pub fn groups(entry: &Dict) -> Result<(BTreeSet<String>, bool), PyError> {
    let Some(PyValue::List(values)) = entry.get("sub_type_reason") else {
        return Ok((BTreeSet::new(), false));
    };
    fn code(value: &PyValue) -> Option<&str> {
        match value {
            PyValue::Str(s) => Some(py_text::strip(s)).filter(|s| !s.is_empty()),
            _ => None,
        }
    }
    let codes: BTreeSet<String> = values.iter().filter_map(code).map(str::to_string).collect();
    if codes.iter().any(|c| c.chars().count() > 128) {
        return Err(unavailable(GROUP_LABELS));
    }
    let partial = !codes.is_empty() && values.iter().any(|v| code(v).is_none());
    Ok((codes, partial))
}

/// `_deferred_groups`: what a pending candidate keeps of its entry (the sorted codes and the
/// partial flag); `None` when its labels are too long, an error deferred until it wins.
pub fn deferred_groups(entry: &Dict) -> Option<(Vec<String>, bool)> {
    let (codes, partial) = groups(entry).ok()?;
    Some((codes.into_iter().collect(), partial))
}

/// The compact text `_deferred_groups` keeps: `json.dumps([codes, partial])`, ASCII.
pub fn compact(codes: &[String], partial: bool) -> String {
    let codes = codes.iter().cloned().map(PyValue::Str).collect();
    py_codecs::json::dumps(&PyValue::List(vec![
        PyValue::List(codes),
        PyValue::Bool(partial),
    ]))
}

/// `_deferred_entry`: the entry a winning candidate stands for.
fn deferred_entry(compact: Option<(Vec<String>, bool)>) -> Result<Dict, PyError> {
    let (codes, partial) = compact.ok_or_else(|| unavailable(GROUP_LABELS))?;
    let mut items: Vec<PyValue> = codes.into_iter().map(PyValue::Str).collect();
    if partial {
        items.push(PyValue::Str(String::new()));
    }
    Ok(Dict::from([(
        "sub_type_reason".to_string(),
        PyValue::List(items),
    )]))
}

/// The label of a group code: `Черга 1.1` for `GPV1.1` (`GPV\d+(?:\.\d+)?`, `\d` of a str
/// pattern), else the code.
pub fn group_label(code: &str) -> String {
    let digits = |part: &str| !part.is_empty() && part.chars().all(py_text::is_decimal);
    let matched = code
        .strip_prefix("GPV")
        .is_some_and(|rest| match rest.split_once('.') {
            Some((major, minor)) => digits(major) && digits(minor),
            None => digits(rest),
        });
    match matched {
        true => format!("Черга {}", &code[3..]),
        false => code.to_string(),
    }
}

/// A module limit as the original holds it: diagnostics show an `int` and a `float` apart.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Seconds {
    Int(i64),
    Float(f64),
}

impl Seconds {
    pub fn as_f64(self) -> f64 {
        match self {
            Seconds::Int(i) => i as f64,
            Seconds::Float(x) => x,
        }
    }
}

/// The module limits (`MAX_SCAN_SECONDS`, ...), which the original's tests patch.
#[derive(Clone, Debug, PartialEq)]
pub struct Limits {
    pub scan_seconds: Seconds,
    pub single_source_seconds: Seconds,
    pub bytes: i64,
    pub responses: i64,
    pub buildings: i64,
    pub groups: i64,
    pub pending_bytes: i64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            scan_seconds: Seconds::Float(MAX_SCAN_SECONDS),
            single_source_seconds: Seconds::Float(MAX_SINGLE_SOURCE_SCAN_SECONDS),
            bytes: MAX_SCAN_BYTES,
            responses: MAX_SCAN_RESPONSES,
            buildings: MAX_SCAN_BUILDINGS,
            groups: MAX_GROUPS,
            pending_bytes: MAX_PENDING_BYTES,
        }
    }
}

/// `time.monotonic` in seconds.
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;
/// A step the original's tests put between the scan's steps (`Err` aborts the scan with it).
pub type Hook = Box<dyn Fn() -> Result<(), PyError> + Send + Sync>;

/// The clocks of a scan and the seams the original's tests patch.
pub struct Probes {
    /// `time.monotonic`.
    pub monotonic: Clock,
    /// `datetime.now(timezone.utc)` as a UTC time.
    pub now: Box<dyn Fn() -> Naive + Send + Sync>,
    /// Runs when a source's scan starts (`_source_stats`).
    pub before_source: Option<Hook>,
    /// Runs after each cached response is decoded (`_Budget.parsed`).
    pub after_parse: Option<Hook>,
}

impl Default for Probes {
    fn default() -> Self {
        static START: OnceLock<Instant> = OnceLock::new();
        let start = *START.get_or_init(Instant::now);
        let now = || {
            let since = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            Naive::from_unix_us(i64::try_from(since.as_micros()).unwrap_or(i64::MAX))
                .unwrap_or(Naive(0))
        };
        Self {
            monotonic: Arc::new(move || start.elapsed().as_secs_f64()),
            now: Box::new(now),
            before_source: None,
            after_parse: None,
        }
    }
}

/// The bounded metrics of one scan (`_Budget.diagnostics`): never cached data or error text.
/// Serializes to the original's dict.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Diagnostics {
    pub ok: bool,
    pub elapsed_ms: f64,
    pub decoded_bytes: i64,
    pub decoded_responses: i64,
    pub building_keys: i64,
    pub phase: &'static str,
    pub limit_reason: Option<&'static str>,
    pub sqlite_error: Option<String>,
    pub limits: DiagnosticLimits,
}

/// The bounds a scan ran with, as diagnostics name them.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DiagnosticLimits {
    pub seconds: Seconds,
    pub bytes: i64,
    pub responses: i64,
    pub building_keys: i64,
    pub pending_bytes: i64,
}

/// Python's `round(x, 3)`: the correctly rounded decimal, ties to even.
fn round3(x: f64) -> f64 {
    format!("{x:.3}").parse().unwrap_or(x)
}

/// `_Budget`: the scan's bounds and counters.
struct Budget<'l> {
    seconds: Seconds,
    started: f64,
    deadline: f64,
    bytes: i64,
    responses: i64,
    buildings: i64,
    phase: &'static str,
    /// Shared with the progress handler, which sets `time`.
    reason: Arc<Mutex<Option<&'static str>>>,
    sqlite_error: Option<String>,
    clock: Clock,
    limits: &'l Limits,
}

impl Budget<'_> {
    fn reason(&self) -> Option<&'static str> {
        *self.reason.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records why the scan stops and gives its error.
    fn limit(&self, reason: &'static str, message: &str) -> PyError {
        *self.reason.lock().unwrap_or_else(PoisonError::into_inner) = Some(reason);
        unavailable(message)
    }

    fn check(&self) -> Result<(), PyError> {
        let l = self.limits;
        let reason = if (self.clock)() > self.deadline {
            "time"
        } else if self.bytes > l.bytes {
            "bytes"
        } else if self.responses > l.responses {
            "responses"
        } else if self.buildings > l.buildings {
            "buildings"
        } else {
            return Ok(());
        };
        Err(self.limit(reason, SCAN_LIMIT))
    }

    fn diagnostics(&self, ok: bool) -> Diagnostics {
        Diagnostics {
            ok,
            elapsed_ms: round3(((self.clock)() - self.started) * 1000.0),
            decoded_bytes: self.bytes,
            decoded_responses: self.responses,
            building_keys: self.buildings,
            phase: self.phase,
            limit_reason: self.reason(),
            sqlite_error: self.sqlite_error.clone(),
            limits: DiagnosticLimits {
                seconds: self.seconds,
                bytes: self.limits.bytes,
                responses: self.limits.responses,
                building_keys: self.limits.buildings,
                pending_bytes: self.limits.pending_bytes,
            },
        }
    }

    /// `parsed`: one cached response (TEXT, or a zlib stream of JSON in any UTF), charged to the
    /// budget; a JSON value that is not an object counts as `{}`.
    fn parsed(&mut self, value: Cell) -> Result<Dict, PyError> {
        self.responses += 1;
        self.check()?;
        let unreadable = |_| unavailable(UNREADABLE);
        let result = match value {
            Cell::Blob(blob) => {
                let (decoded, eof) = inflate(&blob, MAX_RESULT_BYTES + 1).map_err(unreadable)?;
                if decoded.len() > MAX_RESULT_BYTES || !eof {
                    return Err(self.limit("response_size", RESPONSE_SIZE));
                }
                self.bytes += decoded.len() as i64;
                self.check()?;
                py_codecs::json::loads_bytes(&decoded).map_err(|_| unavailable(UNREADABLE))?
            }
            Cell::Text(value) => {
                // `json.loads(bytes)` accepted one UTF-8 BOM in an earlier version; keep that.
                self.bytes += value.len() as i64;
                self.check()?;
                let decoded = value.strip_prefix('\u{feff}').unwrap_or(&value);
                py_value::loads(decoded).map_err(|_| unavailable(UNREADABLE))?
            }
            _ => return Err(unavailable(UNREADABLE)),
        };
        self.check()?;
        Ok(result.into_dict().unwrap_or_default())
    }
}

/// `zlib.decompressobj().decompress(value, limit)`: the output and whether the stream ended;
/// `Err` where CPython raises `zlib.error` (a preset dictionary included).
fn inflate(value: &[u8], limit: usize) -> Result<(Vec<u8>, bool), ()> {
    let mut stream = Inflate::new(true, 15);
    let (mut out, mut chunk) = (Vec::new(), vec![0; 64 * 1024]);
    while out.len() < limit {
        let consumed = usize::try_from(stream.total_in()).map_err(|_| ())?;
        let room = (limit - out.len()).min(chunk.len());
        let before = stream.total_out();
        let status = stream.decompress(
            &value[consumed..],
            &mut chunk[..room],
            InflateFlush::SyncFlush,
        );
        let produced = usize::try_from(stream.total_out() - before).map_err(|_| ())?;
        out.extend_from_slice(&chunk[..produced]);
        match status {
            Ok(Status::StreamEnd) => return Ok((out, true)),
            Err(_) => return Err(()),
            Ok(_) if produced == 0 && stream.total_in() == consumed as u64 => break,
            Ok(_) => {}
        }
    }
    Ok((out, false))
}

/// A failure inside the scan: an exception of the original, or a `sqlite3.Error`.
enum Fail {
    Py(PyError),
    Sql(SqlError),
}

impl From<PyError> for Fail {
    fn from(error: PyError) -> Self {
        Fail::Py(error)
    }
}

impl From<SqlError> for Fail {
    fn from(error: SqlError) -> Self {
        Fail::Sql(error)
    }
}

impl From<rusqlite::Error> for Fail {
    fn from(error: rusqlite::Error) -> Self {
        Fail::Sql(error.into())
    }
}

/// `for row in conn.execute(sql, params)` (py_sqlite_rows::each) inside the scan.
fn rows<const N: usize>(
    conn: &Connection,
    sql: &str,
    params: &[&dyn ToSql],
    row: impl FnMut([Cell; N]) -> Result<bool, Fail>,
) -> Result<(), Fail> {
    each(conn, sql, params, row)
}

const HEAD: usize = 0;
const FALLBACK: usize = 1;

/// A candidate awaiting validation of its pinned house head.
struct Pending {
    checked_at: Cell,
    compact: Option<(Vec<String>, bool)>,
    size: i64,
}

/// One source's scan (`_source_stats`).
struct SourceScan<'b, 'l> {
    conn: &'b Connection,
    source_id: &'b str,
    budget: &'b mut Budget<'l>,
    probes: &'b Probes,
    now: Naive,
    seen: HashSet<Key>,
    street_scope: HashSet<Key>,
    streets: HashSet<(Cell, Cell)>,
    /// Accepted buildings only, by street.
    seen_by_street: HashMap<(Cell, Cell), HashSet<String>>,
    groups: BTreeMap<String, i64>,
    /// fresh, stale, unknown check time.
    freshness: [i64; 3],
    coverage: [i64; 2],
    unknown: i64,
    multi: i64,
    partial: i64,
    oldest: Option<Naive>,
    newest: Option<Naive>,
    checks: HashMap<(Cell, Cell), (Option<Naive>, bool)>,
    /// Pinned house heads by response, in discovery order; `None` once processed.
    heads: IndexMap<Cell, Option<Vec<[Cell; 4]>>>,
    unresolved: HashSet<Key>,
    pending: HashMap<Key, Pending>,
    pending_bytes: i64,
}

impl SourceScan<'_, '_> {
    fn add(
        &mut self,
        key: &Key,
        checked_at: &Cell,
        entry: &Dict,
        origin: usize,
    ) -> Result<(), PyError> {
        self.budget.check()?;
        // INFALLIBLE: a house is added only for an entry found under a str key of a body.
        let Cell::Text(building) = &key.2 else {
            return Ok(());
        };
        if !self.seen.insert(key.clone()) {
            return Ok(());
        }
        let street = (key.0.clone(), key.1.clone());
        let known = self.seen_by_street.entry(street.clone()).or_default();
        known.insert(building.clone());
        self.budget.buildings += 1;
        self.budget.check()?;
        let stripped = py_text::strip(building);
        if stripped.is_empty() || stripped == "-" {
            self.street_scope.insert(key.clone());
            return Ok(());
        }
        self.streets.insert(street.clone());
        let (codes, partially_known) = groups(entry)?;
        self.unknown += i64::from(codes.is_empty());
        self.multi += i64::from(codes.len() > 1);
        self.partial += i64::from(partially_known);
        for code in codes {
            *self.groups.entry(code).or_default() += 1;
        }
        if self.groups.len() as i64 > self.budget.limits.groups {
            return Err(unavailable(GROUPS));
        }
        self.coverage[origin] += 1;
        let checked = match instant(checked_at) {
            Some(checked) if checked.0 - self.now.0 <= 60_000_000 => checked,
            _ => {
                self.freshness[2] += 1;
                return Ok(());
            }
        };
        self.oldest = Some(self.oldest.map_or(checked, |o| o.min(checked)));
        self.newest = Some(self.newest.map_or(checked, |n| n.max(checked)));
        let (attempted, error) = self.checks.get(&street).cloned().unwrap_or((None, false));
        let failed_after_check = error && attempted.is_none_or(|a| a >= checked);
        let stale = failed_after_check || self.now.0 - checked.0 > FRESH_SECONDS * 1_000_000;
        self.freshness[usize::from(stale)] += 1;
        Ok(())
    }

    /// `process`: decode one response, resolve the house heads pinned to it, then (for a
    /// history row of a street) take its fallback houses.
    fn process(&mut self, response_id: &Cell, history: Option<[&Cell; 3]>) -> Result<(), Fail> {
        let mut raw = None;
        let params: [&dyn ToSql; 2] = [&self.source_id, response_id];
        rows(self.conn, RAW_SQL, &params, |[value]| {
            raw = Some(value);
            Ok(false)
        })?;
        let raw = raw.ok_or_else(|| unavailable(INVENTORY))?;
        let response = self.budget.parsed(raw)?;
        if let Some(hook) = &self.probes.after_parse {
            hook()?;
        }
        let data = match response.get("data") {
            Some(PyValue::Dict(data)) => Some(data),
            _ => None,
        };
        let pinned = self.heads.get_mut(response_id).and_then(Option::take);
        for [settlement, street, building, head_checked] in pinned.unwrap_or_default() {
            let key = (settlement, street, building);
            if !self.unresolved.remove(&key) {
                let text = repr_tuple(&[&key.0, &key.1, &key.2]);
                return Err(PyError::new("KeyError", text).into());
            }
            let candidate = self.pending.remove(&key);
            if let Some(candidate) = &candidate {
                self.pending_bytes -= candidate.size;
            }
            let entry = match (&key.2, data) {
                (Cell::Text(building), Some(data)) => data.get(building),
                _ => None,
            };
            if let Some(PyValue::Dict(entry)) = entry {
                // Pinned heads deliberately do not require root result=True.
                self.add(&key, &head_checked, entry, HEAD)?;
            } else if let Some(candidate) = candidate {
                let entry = deferred_entry(candidate.compact)?;
                self.add(&key, &candidate.checked_at, &entry, FALLBACK)?;
            }
        }
        let (Some([settlement, street, checked_at]), Some(data)) = (history, data) else {
            return Ok(());
        };
        if !matches!(response.get("result"), Some(PyValue::Bool(true))) {
            return Ok(());
        }
        // Once pinned heads are resolved, an entirely covered body cannot add fallback houses.
        let street_key = (settlement.clone(), street.clone());
        if let Some(known) = self.seen_by_street.get(&street_key)
            && data.keys().all(|b| known.contains(b))
        {
            return Ok(());
        }
        for (building, entry) in data {
            self.budget.check()?;
            let key = (
                settlement.clone(),
                street.clone(),
                Cell::Text(building.clone()),
            );
            let PyValue::Dict(entry) = entry else {
                continue;
            };
            if self.seen.contains(&key) {
                continue;
            }
            if !self.unresolved.contains(&key) {
                self.add(&key, checked_at, entry, FALLBACK)?;
                continue;
            }
            // The first successful candidate is already the highest ranked fallback.
            if self.pending.contains_key(&key) {
                continue;
            }
            let stripped = py_text::strip(building);
            let compact = match stripped.is_empty() || stripped == "-" {
                true => Some((Vec::new(), false)),
                false => deferred_groups(entry),
            };
            let mut size = 512 + 4 * (key.0.py_len()? + key.1.py_len()? + key.2.py_len()?) as i64;
            if let Cell::Text(at) = checked_at {
                size += 4 * at.chars().count() as i64;
            }
            size += compact.as_ref().map_or(0, |(c, p)| compact_len(c, *p));
            if self.pending_bytes + size > self.budget.limits.pending_bytes {
                return Err(self.budget.limit("pending_bytes", SCAN_LIMIT).into());
            }
            let checked_at = checked_at.clone();
            self.pending.insert(
                key,
                Pending {
                    checked_at,
                    compact,
                    size,
                },
            );
            self.pending_bytes += size;
        }
        Ok(())
    }

    fn run(mut self) -> Result<SourceStats, Fail> {
        let (conn, source_id) = (self.conn, self.source_id);
        let id: &dyn ToSql = &source_id;
        self.budget.phase = "street_checks";
        rows(
            conn,
            CHECKS_SQL,
            &[id],
            |[settlement, street, attempted, error]| {
                self.budget.check()?;
                let check = (instant(&attempted), error.truthy());
                self.checks.insert((settlement, street), check);
                if self.checks.len() as i64 > self.budget.limits.buildings {
                    return Err(self.budget.limit("streets", STREETS).into());
                }
                Ok(true)
            },
        )?;
        // Discover pinned heads without loading raw responses.
        self.budget.phase = "house_heads";
        let mut count = 0;
        rows(
            conn,
            HEADS_SQL,
            &[id],
            |[response_id, settlement, street, building, checked]| {
                self.budget.check()?;
                let key = (settlement.clone(), street.clone(), building.clone());
                let row = [settlement, street, building, checked];
                let heads = self
                    .heads
                    .entry(response_id)
                    .or_insert_with(|| Some(Vec::new()));
                heads.get_or_insert_default().push(row);
                self.unresolved.insert(key);
                count += 1;
                if count > self.budget.limits.buildings {
                    return Err(self.budget.limit("heads", HEADS).into());
                }
                Ok(true)
            },
        )?;
        // History in its canonical fallback order, one response at a time.
        self.budget.phase = "history_metadata";
        rows(
            conn,
            HISTORY_SQL,
            &[id],
            |[response_id, settlement, street, checked_at]| {
                self.budget.phase = "history_body";
                self.process(&response_id, Some([&settlement, &street, &checked_at]))?;
                Ok(true)
            },
        )?;
        // A validated house head can outlive its street head: its response still contributes
        // its pinned houses, but no other fallback houses.
        let orphans: Vec<Cell> = (self.heads.iter())
            .filter_map(|(id, rows)| rows.as_ref().map(|_| id.clone()))
            .collect();
        for response_id in orphans {
            self.budget.phase = "orphan_head_body";
            self.process(&response_id, None)?;
        }
        let groups = self.groups.into_iter().map(|(code, count)| GroupCount {
            group_label: group_label(&code),
            group: code,
            count,
        });
        let [fresh, stale, unknown_time] = self.freshness;
        Ok(SourceStats {
            source_id: self.source_id.to_string(),
            total_buildings: (self.seen.len() - self.street_scope.len()) as i64,
            unknown_group_buildings: self.unknown,
            multi_group_buildings: self.multi,
            partially_known_group_buildings: self.partial,
            group_counts_overlap: true,
            groups: groups.collect(),
            freshness: Freshness {
                fresh_buildings: fresh,
                stale_buildings: stale,
                unknown_check_time_buildings: unknown_time,
                maximum_age_seconds: FRESH_SECONDS,
                oldest_checked_at: self.oldest.map(iso),
                newest_checked_at: self.newest.map(iso),
                basis: BASIS,
            },
            coverage: Coverage {
                building_head_buildings: self.coverage[HEAD],
                historical_fallback_buildings: self.coverage[FALLBACK],
                street_scope_records: self.street_scope.len() as i64,
                streets_with_house_information: self.streets.len() as i64,
            },
        })
    }
}

/// The length of [`compact`]'s text.
fn compact_len(codes: &[String], partial: bool) -> i64 {
    compact(codes, partial).len() as i64
}

/// One group's count of houses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GroupCount {
    pub group: String,
    pub group_label: String,
    pub count: i64,
}

/// How recent the cached information of the counted houses is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Freshness {
    pub fresh_buildings: i64,
    pub stale_buildings: i64,
    pub unknown_check_time_buildings: i64,
    /// `FRESH_SECONDS`.
    pub maximum_age_seconds: i64,
    pub oldest_checked_at: Option<String>,
    pub newest_checked_at: Option<String>,
    pub basis: &'static str,
}

/// Where the counted houses came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Coverage {
    pub building_head_buildings: i64,
    pub historical_fallback_buildings: i64,
    pub street_scope_records: i64,
    pub streets_with_house_information: i64,
}

/// The exact statistics of one source; serializes to `_source_stats`' dict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SourceStats {
    pub source_id: String,
    pub total_buildings: i64,
    pub unknown_group_buildings: i64,
    pub multi_group_buildings: i64,
    pub partially_known_group_buildings: i64,
    /// Always true: a multi-feed house counts once in each of its groups.
    pub group_counts_overlap: bool,
    pub groups: Vec<GroupCount>,
    pub freshness: Freshness,
    pub coverage: Coverage,
}

/// `_REPORT_SLOT`: one heavy report at a time in the process.
static REPORT_SLOT: AtomicBool = AtomicBool::new(false);

/// The held report slot; dropping it releases the slot.
pub struct ReportSlot(());

impl Drop for ReportSlot {
    fn drop(&mut self) {
        REPORT_SLOT.store(false, Ordering::SeqCst);
    }
}

/// The report slot, or `None` at once when another report holds it (never waits).
pub fn report_slot() -> Option<ReportSlot> {
    let free = REPORT_SLOT.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst);
    free.ok().map(|_| ReportSlot(()))
}

/// `reader._connection("power")`: a read-only handle with the MCP limits and the reader's
/// deadline.
fn connection(reader: &McpReader) -> Result<Connection, Fail> {
    let value_error = |m: &str| Fail::Py(PyError::new("ValueError", m));
    let path = (reader.paths.get("power"))
        .ok_or_else(|| value_error("Unknown database; use list_databases"))?;
    let path = std::path::absolute(path).unwrap_or_else(|_| path.clone());
    if !path.is_file() {
        return Err(value_error("Database is not available yet"));
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&path, flags)?;
    conn.busy_timeout(Duration::from_secs(1))?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF")?;
    conn.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, 16384)?;
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_RESULT_BYTES as i32)?;
    conn.set_limit(Limit::SQLITE_LIMIT_LIKE_PATTERN_LENGTH, 256)?;
    conn.set_limit(
        Limit::SQLITE_LIMIT_COLUMN,
        mcp_data_rs::port::api::MAX_COLUMNS as i32,
    )?;
    conn.set_limit(Limit::SQLITE_LIMIT_EXPR_DEPTH, 50)?;
    conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?;
    let now = Instant::now();
    let deadline = match Duration::try_from_secs_f64(reader.query_seconds) {
        Ok(seconds) => now.checked_add(seconds),
        Err(_) if reader.query_seconds > 0.0 => None,
        Err(_) => Some(now),
    };
    conn.progress_handler(
        1000,
        Some(move || deadline.is_some_and(|d| Instant::now() > d)),
    );
    Ok(conn)
}

/// A scan with its limits and clocks; `Scan::default()` is the original's.
#[derive(Default)]
pub struct Scan {
    pub limits: Limits,
    pub probes: Probes,
}

impl Scan {
    /// `cached_building_stats`: one consistent snapshot of the power database; it succeeds only
    /// with a complete aggregate. `single_source` is the caller's `single_source is True`;
    /// `diagnostics` gets the bounded metrics, also of a failed scan.
    pub fn cached_building_stats(
        &self,
        reader: &McpReader,
        source_ids: &[String],
        single_source: bool,
        diagnostics: Option<&mut dyn FnMut(&Diagnostics)>,
    ) -> Result<Vec<SourceStats>, PyError> {
        let l = &self.limits;
        let seconds = match single_source && source_ids.len() == 1 {
            true => l.single_source_seconds,
            false => l.scan_seconds,
        };
        let clock = Arc::clone(&self.probes.monotonic);
        let started = clock();
        let mut budget = Budget {
            seconds,
            started,
            deadline: started + seconds.as_f64(),
            bytes: 0,
            responses: 0,
            buildings: 0,
            phase: "snapshot",
            reason: Arc::default(),
            sqlite_error: None,
            clock,
            limits: l,
        };
        let now = (self.probes.now)();
        let result = match self.scan(reader, source_ids, &mut budget, now) {
            Ok(sources) => Ok(sources),
            Err(Fail::Py(error)) => Err(error),
            Err(Fail::Sql(SqlError { code })) => {
                let name = code.and_then(error_name);
                budget.sqlite_error = Some(name.unwrap_or_else(|| "SQLITE_ERROR".to_string()));
                if budget.reason().is_none() && code == Some(9) {
                    budget.limit("sqlite_interrupt", "");
                }
                Err(unavailable(SCAN_FAILED))
            }
        };
        if let Some(diagnostics) = diagnostics {
            diagnostics(&budget.diagnostics(result.is_ok()));
        }
        result
    }

    fn scan(
        &self,
        reader: &McpReader,
        source_ids: &[String],
        budget: &mut Budget<'_>,
        now: Naive,
    ) -> Result<Vec<SourceStats>, Fail> {
        // A second heavy report is refused before it can take the other ordinary query slot.
        let _report = report_slot().ok_or_else(|| budget.limit("capacity", CAPACITY_ERROR))?;
        let _slot = query_slot().map_err(|e| match e.message == CAPACITY_ERROR {
            true => budget.limit("capacity", CAPACITY_ERROR),
            false => e,
        })?;
        let conn = connection(reader)?;
        conn.execute_batch("BEGIN")?;
        let mut schema = schema(&conn, "power")?;
        if !REQUIRED.iter().all(|t| schema.contains_key(*t)) {
            return Err(unavailable(INVENTORY).into());
        }
        let mut views = Vec::new();
        rows(
            &conn,
            "SELECT name FROM sqlite_master WHERE type='view'",
            &[],
            |[name]| {
                // INFALLIBLE: sqlite_master.name is TEXT.
                if let Cell::Text(name) = name {
                    views.push(name);
                }
                Ok(true)
            },
        )?;
        schema.retain(|table, _| REQUIRED.contains(&table.as_str()));
        Authorizer::new(&schema, &views).install(&conn)?;
        let (clock, deadline, reason) = (
            Arc::clone(&budget.clock),
            budget.deadline,
            Arc::clone(&budget.reason),
        );
        conn.progress_handler(
            1000,
            Some(move || {
                let expired = clock() > deadline;
                if expired {
                    *reason.lock().unwrap_or_else(PoisonError::into_inner) = Some("time");
                }
                expired
            }),
        );
        let mut sources = Vec::with_capacity(source_ids.len());
        for source_id in source_ids {
            if let Some(hook) = &self.probes.before_source {
                hook()?;
            }
            let scan = SourceScan {
                conn: &conn,
                source_id,
                budget: &mut *budget,
                probes: &self.probes,
                now,
                seen: HashSet::new(),
                street_scope: HashSet::new(),
                streets: HashSet::new(),
                seen_by_street: HashMap::new(),
                groups: BTreeMap::new(),
                freshness: [0; 3],
                coverage: [0; 2],
                unknown: 0,
                multi: 0,
                partial: 0,
                oldest: None,
                newest: None,
                checks: HashMap::new(),
                heads: IndexMap::new(),
                unresolved: HashSet::new(),
                pending: HashMap::new(),
                pending_bytes: 0,
            };
            sources.push(scan.run()?);
        }
        budget.phase = "result";
        budget.check()?;
        Ok(sources)
    }
}

/// `cached_building_stats` with the original's limits and clocks.
pub fn cached_building_stats(
    reader: &McpReader,
    source_ids: &[String],
    single_source: bool,
    diagnostics: Option<&mut dyn FnMut(&Diagnostics)>,
) -> Result<Vec<SourceStats>, PyError> {
    Scan::default().cached_building_stats(reader, source_ids, single_source, diagnostics)
}
