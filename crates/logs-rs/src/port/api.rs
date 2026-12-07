//! The Rust API of `app/logs.py`: source inference from provider URLs, error classification,
//! the provider request log of the admin view (`ProviderRequestLog`), the application log line
//! (`logging.Formatter(FORMAT)`) and the handler setup of `configure_logging` as a model.
//!
//! The Python logging handlers stay Python-shaped until the lift: [`Logging`] is what
//! `configure_logging` leaves on the root and `uvicorn` loggers, so rust/app can build the same
//! outputs (stderr, a rotating file, the shared problems log of `shared-problems-rs`).

use indexmap::IndexMap;
use jiff::Timestamp;
use jiff::civil::{DateTime, date};
use jiff::tz::Offset;
use jiff::tz::TimeZone;
use py_value::{PyError, PyInt, PyValue};
use shared_problems_rs::port::api::{BACKUP_COUNT, MAX_FILE_BYTES, ProblemRecord, SharedProblems};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::task::{Context, Poll};

/// `FORMAT`: the application log line.
pub const FORMAT: &str = "%(asctime)s %(levelname)s %(name)s: %(message)s";
/// `MAX_PROVIDER_LOGS`: the size of the provider request log and the largest `limit`.
pub const MAX_PROVIDER_LOGS: usize = 1000;
/// The source of a request whose URLs name no known host.
pub const DEFAULT_SOURCE: &str = "dtek-kyiv";
pub const WARNING: i64 = 30;

/// `HOST_TO_SOURCE`: provider hosts and the source they belong to.
#[rustfmt::skip]
pub const HOST_TO_SOURCE: [(&str, &str); 14] = [
    ("www.dtek-kem.com.ua", "dtek-kyiv"), ("dtek-kem.com.ua", "dtek-kyiv"),
    ("www.dtek-krem.com.ua", "dtek-kyiv-oblast"), ("dtek-krem.com.ua", "dtek-kyiv-oblast"),
    ("www.dtek-dnem.com.ua", "dtek-dnipro"), ("dtek-dnem.com.ua", "dtek-dnipro"),
    ("www.dtek-oem.com.ua", "dtek-odesa"), ("dtek-oem.com.ua", "dtek-odesa"),
    ("www.dtek-dem.com.ua", "dtek-donetsk"), ("dtek-dem.com.ua", "dtek-donetsk"),
    ("off.energy.mk.ua", "mykolaiv"), ("api.ipify.org", "proxy"),
    ("raw.githubusercontent.com", "fallback"), ("getnubergroupproxy.onrender.com", "dtek-kyiv"),
];

/// `HOST_TO_SOURCE.get(host)`.
pub fn source_for_host(host: &str) -> Option<&'static str> {
    let found = HOST_TO_SOURCE.iter().find(|(h, _)| *h == host);
    found.map(|(_, s)| *s)
}

/// `(urlsplit(url).hostname or "").lower()`; `None` where urlsplit raises ValueError.
fn host_of(url: &str) -> Option<String> {
    let split = py_net::urlsplit::urlsplit(url).ok()?;
    Some(split.hostname().unwrap_or_default().to_lowercase())
}

/// The first loop of `infer_source_id`: the source of the first URL on a known host. The
/// original skips URLs that are empty or not a `str`; pass only the others.
pub fn known_source<'a>(urls: impl IntoIterator<Item = &'a str>) -> Option<&'static str> {
    urls.into_iter()
        .filter(|url| !url.is_empty())
        .find_map(|url| source_for_host(&host_of(url).unwrap_or_default()))
}

/// The last loop of `infer_source_id`: the host of the first URL that has one.
pub fn first_host<'a>(urls: impl IntoIterator<Item = &'a str>) -> Option<String> {
    urls.into_iter()
        .filter(|url| !url.is_empty())
        .find_map(|url| host_of(url).filter(|host| !host.is_empty()))
}

/// `infer_source_id(*urls, fallback=fallback)`.
pub fn infer_source_id(urls: &[&str], fallback: &str) -> String {
    if let Some(source) = known_source(urls.iter().copied()) {
        return source.to_string();
    }
    if !fallback.is_empty() {
        return fallback.to_string();
    }
    first_host(urls.iter().copied()).unwrap_or_else(|| DEFAULT_SOURCE.to_string())
}

/// The `error` of a provider request: a text, or an exception (its class name, `str(exc)` and
/// its `error_code` attribute).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestError {
    Text(String),
    Exception {
        name: String,
        message: String,
        error_code: Option<String>,
    },
}

/// The reason codes `classify_error` looks for, in its order: the first rule with a marker (the
/// markers are separated by `|`) in the lower-cased text wins.
#[rustfmt::skip]
const REASONS: [(&str, &str); 12] = [
    ("incapsula|imperva|captcha|заглушк|перевірк", "PROTECTION_STUB"),
    ("browsertimeout|браузер не відповів", "BROWSER_TIMEOUT"),
    ("http 403|status 403|403 forbidden", "HTTP_403"), ("http 400|status 400", "HTTP_400"),
    ("502|bad gateway", "HTTP_502_BAD_GATEWAY"),
    ("0x04|host unreachable", "SOCKS5_0x04_HOST_UNREACHABLE"),
    ("0x03|network unreachable", "SOCKS5_0x03_UNREACHABLE"), ("0x5b", "SOCKS4_0x5B_REJECTED"),
    ("socks4", "SOCKS4_ERROR"), ("підозріло мало даних|suspiciousdata", "SUSPICIOUS_DATA"),
    ("timeout|таймаут|не завершилося за", "TIMEOUT"), ("connect", "CONNECT_ERROR"),
];

/// The reason code of the lower-cased text; otherwise the exception's class name, or `ERROR`.
fn reason_code(lower: &str, exception: Option<&str>) -> String {
    let rule = REASONS
        .iter()
        .find(|(markers, _)| markers.split('|').any(|m| lower.contains(m)));
    rule.map_or(exception.unwrap_or("ERROR"), |(_, code)| code)
        .to_string()
}

/// `classify_error(exc)`: `(code, text)`, both `None` for no error.
pub fn classify_error(exc: Option<&RequestError>) -> (Option<String>, Option<String>) {
    let Some(exc) = exc else {
        return (None, None);
    };
    let (text, code, exception) = match exc {
        RequestError::Text(text) => (py_text::strip(text).to_string(), None, None),
        RequestError::Exception {
            name,
            message,
            error_code,
        } => {
            let msg = py_text::strip(message);
            let text = if !msg.is_empty() && !msg.starts_with(name.as_str()) {
                format!("{name}: {msg}")
            } else if msg.is_empty() {
                name.clone()
            } else {
                msg.to_string()
            };
            (text, error_code.clone(), Some(name.as_str()))
        }
    };
    let code = match code {
        Some(code) if !code.is_empty() => code,
        _ => reason_code(&text.to_lowercase(), exception),
    };
    (Some(code), Some(text))
}

/// The keyword arguments of `ProviderRequestLog.record`; [`ProviderRequest::new`] fills the
/// original's defaults.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderRequest {
    pub source_id: String,
    pub operation: String,
    pub transport: String,
    pub channel: String,
    pub status: String,
    pub target: String,
    pub attempt: Option<String>,
    pub duration_ms: Option<f64>,
    pub proxy_protocol: Option<String>,
    pub proxy_server: Option<String>,
    pub reason: Option<String>,
    pub error: Option<RequestError>,
    pub error_code: Option<String>,
    pub timestamp: Option<String>,
    pub purpose: Option<String>,
}

impl ProviderRequest {
    pub fn new(source_id: &str, operation: &str, transport: &str) -> Self {
        let [source_id, operation, transport, channel, status] =
            [source_id, operation, transport, "direct", "ok"].map(String::from);
        let request = Self::default();
        Self {
            source_id,
            operation,
            transport,
            channel,
            status,
            ..request
        }
    }
}

/// One entry of the provider request log, in the original's key order.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Entry {
    pub id: i64,
    pub timestamp: String,
    pub source_id: String,
    pub operation: String,
    pub transport: String,
    pub channel: String,
    pub proxy_protocol: Option<String>,
    pub proxy_server: Option<String>,
    pub attempt: Option<String>,
    pub status: String,
    pub duration_ms: Option<f64>,
    pub target: String,
    pub reason: Option<String>,
    pub error: Option<String>,
    pub error_code: Option<String>,
    pub purpose: Option<String>,
}

/// A log item as `query` returns it: a dict in insertion order.
pub type Item = IndexMap<String, PyValue>;

impl Entry {
    /// `dict(entry)`.
    pub fn to_item(&self) -> Item {
        let s = |v: &str| PyValue::Str(v.to_string());
        let o = |v: &Option<String>| v.as_deref().map_or(PyValue::Null, s);
        let duration = self.duration_ms.map_or(PyValue::Null, PyValue::Float);
        [
            ("id", PyValue::Int(PyInt::Small(self.id))),
            ("timestamp", s(&self.timestamp)),
            ("source_id", s(&self.source_id)),
            ("operation", s(&self.operation)),
            ("transport", s(&self.transport)),
            ("channel", s(&self.channel)),
            ("proxy_protocol", o(&self.proxy_protocol)),
            ("proxy_server", o(&self.proxy_server)),
            ("attempt", o(&self.attempt)),
            ("status", s(&self.status)),
            ("duration_ms", duration),
            ("target", s(&self.target)),
            ("reason", o(&self.reason)),
            ("error", o(&self.error)),
            ("error_code", o(&self.error_code)),
            ("purpose", o(&self.purpose)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
    }
}

/// Python's `round(x, 1)`: correctly rounded, ties to even on the exact binary value.
pub fn round1(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.1}").parse().unwrap_or(x)
}

/// `datetime.isoformat(timespec="milliseconds")` of a UTC time: `2026-11-23T08:00:00.123+00:00`.
pub fn iso_millis(dt: DateTime) -> String {
    let millis = dt.subsec_nanosecond() / 1_000_000;
    format!("{}.{millis:03}+00:00", dt.strftime("%Y-%m-%dT%H:%M:%S"))
}

/// Where the log reads the time (`datetime.now(timezone.utc)`), as the UTC wall time.
pub type Clock = Arc<dyn Fn() -> DateTime + Send + Sync>;

/// The wall clock in UTC.
pub fn utc_now() -> DateTime {
    Timestamp::now().to_zoned(TimeZone::UTC).datetime()
}

#[derive(Default)]
struct LogState {
    entries: VecDeque<Entry>,
    seq: i64,
    cleared_at: Option<String>,
    cleared_by_source: HashMap<String, String>,
}

/// `maxlen` was negative (deque's ValueError).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NegativeMaxlen;

impl std::fmt::Display for NegativeMaxlen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ValueError: maxlen must be non-negative")
    }
}

/// `ProviderRequestLog`: the ring buffer of every provider request (direct, through a proxy,
/// fallback) that the admin view shows.
pub struct ProviderRequestLog {
    maxlen: Option<usize>,
    clock: Clock,
    state: Mutex<LogState>,
}

/// The filters of `query`; `limit` applies afterwards ([`QueryResult::capped`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct Query<'a> {
    pub source_id: Option<&'a str>,
    pub channel: Option<&'a str>,
    pub status: Option<&'a str>,
    pub operation: Option<&'a str>,
    pub fallback_entries: Option<&'a [Item]>,
}

/// The `summary` of a query, in the original's key order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Summary {
    pub total: usize,
    pub ok_count: usize,
    pub retry_count: usize,
    pub error_count: usize,
    pub direct_count: usize,
    pub proxy_count: usize,
    pub proxy_ok_count: usize,
    pub proxy_error_count: usize,
    pub fallback_count: usize,
}

/// What `query` returns: the matching items, newest first, and their summary. Before
/// [`Self::capped`], `logs` holds every match.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryResult {
    pub count: usize,
    pub total_matching: usize,
    pub summary: Summary,
    pub logs: Vec<Item>,
}

impl QueryResult {
    /// `filtered[: max(1, min(int(limit), MAX_PROVIDER_LOGS))]`.
    pub fn capped(mut self, limit: i64) -> Self {
        let cap = limit.clamp(1, MAX_PROVIDER_LOGS as i64).unsigned_abs();
        self.logs
            .truncate(usize::try_from(cap).unwrap_or(MAX_PROVIDER_LOGS));
        self.count = self.logs.len();
        self
    }
}

fn unhashable(value: &PyValue) -> PyError {
    PyError::new(
        "TypeError",
        format!("unhashable type: '{}'", value.type_name()),
    )
}

/// `value in <set of str>`; a missing key is `None`.
fn in_set(value: Option<&PyValue>, set: &[&str]) -> Result<bool, PyError> {
    match value {
        Some(PyValue::Str(s)) => Ok(set.contains(&s.as_str())),
        Some(v @ (PyValue::List(_) | PyValue::Dict(_))) => Err(unhashable(v)),
        _ => Ok(false),
    }
}

/// `{s.strip() for s in (text or "").split(",") if s.strip()}`.
fn split_set(text: Option<&str>) -> Vec<&str> {
    text.unwrap_or_default()
        .split(',')
        .map(py_text::strip)
        .filter(|s| !s.is_empty())
        .collect()
}

/// `item.get(key) or default`.
fn get_or<'a>(item: &'a Item, key: &str, default: &'a PyValue) -> &'a PyValue {
    item.get(key).filter(|v| v.truthy()).unwrap_or(default)
}

/// A number for Python's mixed int/float/bool comparisons.
fn number(value: &PyValue) -> Option<f64> {
    match value {
        PyValue::Bool(b) => Some(f64::from(u8::from(*b))),
        PyValue::Int(PyInt::Small(i)) => Some(*i as f64),
        PyValue::Int(PyInt::Big(text)) => text.parse().ok(),
        PyValue::Float(x) => Some(*x),
        _ => None,
    }
}

fn type_error(op: &str, a: &PyValue, b: &PyValue) -> PyError {
    PyError::new(
        "TypeError",
        format!(
            "'{op}' not supported between instances of '{}' and '{}'",
            a.type_name(),
            b.type_name()
        ),
    )
}

/// `a <op> b` as a tuple comparison reaches it: equal values (`==`) are never ordered, otherwise
/// two `str` or two numbers (a NaN, which Python finds neither smaller nor larger, sorts after
/// the other numbers here).
fn py_cmp(a: &PyValue, b: &PyValue, op: &str) -> Result<Ordering, PyError> {
    match (a, b) {
        _ if a == b => Ok(Ordering::Equal),
        (PyValue::Str(x), PyValue::Str(y)) => Ok(x.cmp(y)),
        (PyValue::Int(PyInt::Small(x)), PyValue::Int(PyInt::Small(y))) => Ok(x.cmp(y)),
        _ => match (number(a), number(b)) {
            (Some(x), Some(y)) => Ok(x.partial_cmp(&y).unwrap_or(x.is_nan().cmp(&y.is_nan()))),
            _ => Err(type_error(op, a, b)),
        },
    }
}

/// A total preorder for sorting: Python's order, and values that Python cannot compare grouped
/// by kind (`str`, numbers, the rest).
fn order(a: &PyValue, b: &PyValue) -> Ordering {
    let kind = |v: &PyValue| match v {
        PyValue::Str(_) => 0,
        _ if number(v).is_some() => 1,
        _ => 2,
    };
    py_cmp(a, b, "<").unwrap_or_else(|_| kind(a).cmp(&kind(b)))
}

/// `items.sort(key=lambda item: (item.get("timestamp") or "", item.get("id") or 0),
/// reverse=True)`: stable, and a TypeError when two keys cannot be ordered. Python compares
/// every pair that ends up adjacent, and grouped by kind a pair that cannot be ordered ends up
/// adjacent, so checking the neighbours finds what Python raises on.
fn sort_items(items: Vec<Item>) -> Result<Vec<Item>, PyError> {
    let (empty, zero) = (PyValue::Str(String::new()), PyValue::Int(PyInt::Small(0)));
    let key = |item: &Item| {
        [get_or(item, "timestamp", &empty), get_or(item, "id", &zero)].map(PyValue::clone)
    };
    let mut keyed: Vec<([PyValue; 2], Item)> =
        items.into_iter().map(|item| (key(&item), item)).collect();
    keyed.sort_by(|(a, _), (b, _)| order(&b[0], &a[0]).then_with(|| order(&b[1], &a[1])));
    for pair in keyed.windows(2) {
        let ([ta, ia], [tb, ib]) = (&pair[0].0, &pair[1].0);
        if py_cmp(ta, tb, "<")? == Ordering::Equal {
            py_cmp(ia, ib, "<")?;
        }
    }
    Ok(keyed.into_iter().map(|(_, item)| item).collect())
}

impl ProviderRequestLog {
    /// `ProviderRequestLog()` with the wall clock.
    pub fn new(maxlen: Option<i64>) -> Result<Self, NegativeMaxlen> {
        Self::with_clock(maxlen, Arc::new(utc_now))
    }

    /// A log that reads the time from `clock`. `maxlen` `None` keeps every entry.
    pub fn with_clock(maxlen: Option<i64>, clock: Clock) -> Result<Self, NegativeMaxlen> {
        let maxlen = match maxlen {
            Some(n) => Some(usize::try_from(n).map_err(|_| NegativeMaxlen)?),
            None => None,
        };
        Ok(Self {
            maxlen,
            clock,
            state: Mutex::new(LogState::default()),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, LogState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now_iso(&self) -> String {
        iso_millis((self.clock)())
    }

    /// `record(**request)`. `context_purpose` is the task's `provider_request_purpose`, used
    /// when the request names no purpose; `None` reads [`provider_request_purpose`].
    pub fn record(&self, request: ProviderRequest, context_purpose: Option<&str>) -> Entry {
        let (auto_code, error_text) = classify_error(request.error.as_ref());
        let mut entry = Entry {
            id: 0,
            timestamp: match request.timestamp {
                Some(t) if !t.is_empty() => t,
                _ => self.now_iso(),
            },
            source_id: if request.source_id.is_empty() {
                DEFAULT_SOURCE.to_string()
            } else {
                request.source_id
            },
            operation: request.operation,
            transport: request.transport,
            channel: request.channel,
            proxy_protocol: request.proxy_protocol,
            proxy_server: request.proxy_server,
            attempt: request.attempt,
            status: request.status,
            duration_ms: request.duration_ms.map(round1),
            target: request.target,
            reason: request.reason,
            error: error_text,
            error_code: request.error_code.filter(|c| !c.is_empty()).or(auto_code),
            purpose: request.purpose.or_else(|| {
                context_purpose
                    .or(provider_request_purpose())
                    .map(str::to_string)
            }),
        };
        let mut state = self.state();
        state.seq += 1;
        entry.id = state.seq;
        if self.maxlen != Some(0) {
            state.entries.push_back(entry.clone());
            if self.maxlen.is_some_and(|max| state.entries.len() > max) {
                state.entries.pop_front();
            }
        }
        entry
    }

    /// `clear(source_id, reset_cutoff=...)`: removes every entry, or those of one source, and
    /// sets or resets the cutoff that hides older fallback entries. Returns how many it removed.
    pub fn clear(&self, source_id: Option<&str>, reset_cutoff: bool) -> usize {
        let now_iso = self.now_iso();
        let mut state = self.state();
        match source_id.filter(|s| !s.is_empty()) {
            None => {
                let removed = state.entries.len();
                state.entries.clear();
                state.cleared_at = (!reset_cutoff).then_some(now_iso);
                state.cleared_by_source.clear();
                removed
            }
            Some(source) => {
                let before = state.entries.len();
                state.entries.retain(|item| item.source_id != source);
                if reset_cutoff {
                    state.cleared_by_source.remove(source);
                } else {
                    state.cleared_by_source.insert(source.to_string(), now_iso);
                }
                before - state.entries.len()
            }
        }
    }

    /// `query(...)` up to the limit: live entries newest first, merged with the fallback
    /// entries the route builds from stored poll runs, then filtered.
    pub fn query(&self, query: &Query<'_>) -> Result<QueryResult, PyError> {
        let (mut items, cleared_at, cleared_by_source) = {
            let state = self.state();
            let items: Vec<Item> = state.entries.iter().rev().map(Entry::to_item).collect();
            (
                items,
                state.cleared_at.clone(),
                state.cleared_by_source.clone(),
            )
        };
        if let Some(extras) = query.fallback_entries.filter(|e| !e.is_empty()) {
            let mut oldest_live: HashMap<String, String> = HashMap::new();
            for item in &items {
                let (Some(PyValue::Str(op)), Some(PyValue::Str(src)), Some(PyValue::Str(ts))) = (
                    item.get("operation"),
                    item.get("source_id"),
                    item.get("timestamp"),
                ) else {
                    continue;
                };
                if (op == "schedule" || op == "fallback_schedule")
                    && !ts.is_empty()
                    && oldest_live.get(src).is_none_or(|old| ts < old)
                {
                    oldest_live.insert(src.clone(), ts.clone());
                }
            }
            let empty = PyValue::Str(String::new());
            for extra in extras {
                let src = get_or(extra, "source_id", &empty);
                let ts = get_or(extra, "timestamp", &empty);
                let key = match src {
                    PyValue::Str(s) => Some(s.as_str()),
                    PyValue::List(_) | PyValue::Dict(_) => return Err(unhashable(src)),
                    _ => None,
                };
                let cutoff = key
                    .and_then(|k| cleared_by_source.get(k))
                    .or(cleared_at.as_ref())
                    .filter(|c| !c.is_empty());
                if let Some(cutoff) = cutoff
                    && py_cmp(ts, &PyValue::Str(cutoff.clone()), "<=")? != Ordering::Greater
                {
                    continue;
                }
                let oldest = key
                    .and_then(|k| oldest_live.get(k))
                    .filter(|o| !o.is_empty());
                if let Some(oldest) = oldest {
                    let head: String = oldest.chars().take(19).collect();
                    if py_cmp(ts, &PyValue::Str(head), ">=")? != Ordering::Less {
                        continue;
                    }
                }
                items.push(extra.clone());
            }
            items = sort_items(items)?;
        }
        let mut filtered = items;
        for (key, text) in [("source_id", query.source_id), ("channel", query.channel)] {
            let set = split_set(text);
            if !set.is_empty() {
                filtered = retain_in(filtered, key, &set)?;
            }
        }
        let mut statuses = split_set(query.status);
        if statuses.contains(&"issues") {
            statuses.retain(|s| *s != "issues");
            statuses.extend(["error", "retry"]);
        }
        if !statuses.is_empty() {
            filtered = retain_in(filtered, "status", &statuses)?;
        }
        let operations = split_set(query.operation);
        if !operations.is_empty() {
            filtered = retain_in(filtered, "operation", &operations)?;
        }
        Ok(QueryResult {
            count: filtered.len(),
            total_matching: filtered.len(),
            summary: summarize(&filtered)?,
            logs: filtered,
        })
    }
}

fn retain_in(items: Vec<Item>, key: &str, set: &[&str]) -> Result<Vec<Item>, PyError> {
    let mut kept = Vec::with_capacity(items.len());
    for item in items {
        if in_set(item.get(key), set)? {
            kept.push(item);
        }
    }
    Ok(kept)
}

fn summarize(items: &[Item]) -> Result<Summary, PyError> {
    let is = |item: &Item, key: &str, want: &str| matches!(item.get(key), Some(PyValue::Str(s)) if s == want);
    let count = |f: &dyn Fn(&Item) -> bool| items.iter().filter(|i| f(i)).count();
    let mut proxy_error_count = 0;
    for item in items {
        if is(item, "channel", "proxy") && in_set(item.get("status"), &["error", "retry"])? {
            proxy_error_count += 1;
        }
    }
    Ok(Summary {
        total: items.len(),
        ok_count: count(&|i| is(i, "status", "ok")),
        retry_count: count(&|i| is(i, "status", "retry")),
        error_count: count(&|i| is(i, "status", "error")),
        direct_count: count(&|i| is(i, "channel", "direct")),
        proxy_count: count(&|i| is(i, "channel", "proxy")),
        proxy_ok_count: count(&|i| is(i, "channel", "proxy") && is(i, "status", "ok")),
        proxy_error_count,
        fallback_count: count(&|i| is(i, "channel", "fallback")),
    })
}

/// `provider_logs`: the log of the process (on [`utc_now`] unless [`provider_logs_with`] made it).
pub fn provider_logs() -> &'static ProviderRequestLog {
    provider_logs_with(Arc::new(utc_now))
}

/// [`provider_logs`], made with `clock` when it does not exist yet; rust/app's core mode calls it
/// first, with its clock (ADR-020).
pub fn provider_logs_with(clock: Clock) -> &'static ProviderRequestLog {
    static LOGS: OnceLock<ProviderRequestLog> = OnceLock::new();
    LOGS.get_or_init(|| ProviderRequestLog {
        maxlen: Some(MAX_PROVIDER_LOGS),
        clock,
        state: Mutex::new(LogState::default()),
    })
}

thread_local!(static PURPOSE: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) });

/// `provider_request_purpose.get()`: what the [`Purpose`] being polled on this thread set
/// (`None` for normal polling, `"sweep"` inside a sweep's request).
pub fn provider_request_purpose() -> Option<&'static str> {
    PURPOSE.get()
}

/// `token = provider_request_purpose.set(purpose)` while the future (`Box::pin(future)`)
/// runs, then `provider_request_purpose.reset(token)`. Like a tokio task-local, the value does
/// not reach a spawned task: a spawner that copies the context (`asyncio.create_task`, which
/// the original's tasks inherit the purpose through) wraps the task in a `Purpose` itself.
pub struct Purpose<F>(pub Option<&'static str>, pub Pin<Box<F>>);

/// Puts the outer value back after a poll, also when the poll panics.
struct Reset(Option<&'static str>);

impl Drop for Reset {
    fn drop(&mut self) {
        PURPOSE.set(self.0);
    }
}

impl<F: std::future::Future> std::future::Future for Purpose<F> {
    type Output = F::Output;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<F::Output> {
        let _reset = Reset(PURPOSE.replace(self.0));
        self.1.as_mut().poll(cx)
    }
}

/// `record_provider_request(**request)`.
pub fn record_provider_request(request: ProviderRequest, context_purpose: Option<&str>) -> Entry {
    provider_logs().record(request, context_purpose)
}

/// A `logging.LogRecord` as the application formatter reads it. `message` is `getMessage()`;
/// `exc_text` the formatted exception.
#[derive(Clone, Copy, Debug)]
pub struct LogRecord<'a> {
    /// `time.time_ns()` when the record was made.
    pub created_ns: i64,
    pub level: i64,
    pub name: &'a str,
    pub message: &'a str,
    pub exc_text: Option<&'a str>,
    pub stack_info: Option<&'a str>,
}

/// The stdlib level names (`logging._nameToLevel`); the first name of a level is its name.
const LEVELS: [(&str, i64); 8] = [
    ("CRITICAL", 50),
    ("ERROR", 40),
    ("WARNING", 30),
    ("INFO", 20),
    ("DEBUG", 10),
    ("NOTSET", 0),
    ("FATAL", 50),
    ("WARN", 30),
];

/// `logging.getLevelName(level)` with the stdlib levels.
pub fn level_name(level: i64) -> Cow<'static, str> {
    LEVELS
        .iter()
        .find(|(_, l)| *l == level)
        .map_or_else(|| format!("Level {level}").into(), |(n, _)| (*n).into())
}

impl LogRecord<'_> {
    /// `record.created`: `time_ns / 1e9`.
    pub fn created(&self) -> f64 {
        self.created_ns as f64 / 1e9
    }

    /// `record.msecs`: whole milliseconds of the nanoseconds, 0 when `created` rounded up.
    pub fn msecs(&self) -> i64 {
        let msecs = self.created_ns.rem_euclid(1_000_000_000) / 1_000_000;
        if msecs == 999
            && self.created().trunc() as i64 != self.created_ns.div_euclid(1_000_000_000)
        {
            return 0;
        }
        msecs
    }

    /// The message `format_problem` (shared problems log) reads: the message, the exception
    /// and the stack.
    pub fn problem_message(&self) -> String {
        let mut message = self.message.to_string();
        for part in [self.exc_text, self.stack_info].into_iter().flatten() {
            if !part.is_empty() {
                message.push('\n');
                message.push_str(part);
            }
        }
        message
    }

    /// This record for `shared_problems_rs`, with `message` from [`Self::problem_message`].
    pub fn problem<'b>(&'b self, message: &'b str) -> ProblemRecord<'b> {
        ProblemRecord {
            level: self.level,
            created: self.created(),
            name: self.name,
            message,
        }
    }
}

/// `logging.Formatter(FORMAT).format(record)` with `time.localtime` in `tz`. Windows'
/// `localtime` refuses times before 1970 (OSError).
pub fn format_record(record: &LogRecord<'_>, tz: &TimeZone) -> Result<String, PyError> {
    let seconds = record.created().floor();
    let invalid = || PyError::new("OSError", "[Errno 22] Invalid argument");
    if cfg!(windows) && seconds < 0.0 {
        return Err(invalid());
    }
    let at = Timestamp::from_second(seconds as i64).map_err(|_| invalid())?;
    let local = at
        .to_zoned(tz.clone())
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string();
    let (level, msecs) = (level_name(record.level), record.msecs());
    let mut line = format!(
        "{local},{msecs:03} {level} {}: {}",
        record.name, record.message
    );
    for part in [record.exc_text, record.stack_info].into_iter().flatten() {
        if !part.is_empty() {
            if !line.ends_with('\n') {
                line.push('\n');
            }
            line.push_str(part);
        }
    }
    Ok(line)
}

/// The zone of `time.localtime` on Windows: the C runtime applies today's rules of the zone
/// (the standard offset and this year's DST rule) to every year, while other systems follow the
/// zone's history (use `tz` there). Built from `tz` as a POSIX TZ.
pub fn crt_zone(tz: &TimeZone, now: Timestamp) -> TimeZone {
    let year = now.to_zoned(tz.clone()).year();
    let start = date(year, 1, 1)
        .to_zoned(tz.clone())
        .map_or(now, |z| z.timestamp());
    let changes: Vec<(Timestamp, Offset, bool)> = tz
        .following(start)
        .take_while(|t| t.timestamp().to_zoned(tz.clone()).year() == year)
        .take(2)
        .map(|t| (t.timestamp(), t.offset(), t.dst().is_dst()))
        .collect();
    let offset = |o: Offset| {
        let s = -o.seconds();
        let sign = if s < 0 { "-" } else { "" };
        let s = s.abs();
        format!("{sign}{}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60)
    };
    let rule = |at: Timestamp, before: Offset| {
        let t = at.to_zoned(TimeZone::fixed(before)).datetime();
        let week = if t.day() + 7 > t.days_in_month() {
            5
        } else {
            (t.day() - 1) / 7 + 1
        };
        let day = t.weekday().to_sunday_zero_offset();
        let time = format!("{}:{:02}:{:02}", t.hour(), t.minute(), t.second());
        format!("M{}.{week}.{day}/{time}", t.month())
    };
    match changes[..] {
        [(a, offset_a, dst_a), (b, offset_b, dst_b)] if dst_a != dst_b => {
            let ((on, dst), (off, std)) = if dst_a {
                ((a, offset_a), (b, offset_b))
            } else {
                ((b, offset_b), (a, offset_a))
            };
            let posix = format!(
                "<STD>{}<DST>{},{},{}",
                offset(std),
                offset(dst),
                rule(on, std),
                rule(off, dst)
            );
            TimeZone::posix(&posix).unwrap_or_else(|_| tz.clone())
        }
        _ => TimeZone::fixed(tz.to_offset(now)),
    }
}

/// `logging._checkLevel(name)` for a `str`.
pub fn check_level(name: &str) -> Result<i64, PyError> {
    let level = LEVELS.iter().find(|(n, _)| *n == name).map(|(_, l)| *l);
    let unknown = || {
        PyError::new(
            "ValueError",
            format!("Unknown level: {}", py_text::repr(name)),
        )
    };
    level.ok_or_else(unknown)
}

/// A handler `configure_logging` installs; every one formats with [`FORMAT`] except the
/// shared problems log, which writes its own format.
#[derive(Clone, Debug)]
pub enum Handler {
    /// `StreamHandler(sys.stderr)`.
    Console,
    /// `RotatingFileHandler(path, maxBytes, backupCount, encoding="utf-8", delay=True)`;
    /// `path` is `os.path.abspath(file)`.
    RotatingFile {
        path: PathBuf,
        max_bytes: i64,
        backups: i64,
    },
    /// `SharedProblemsHandler(shared_file)` with its level.
    Shared(SharedProblems),
}

impl Handler {
    /// The handler's level (`NOTSET` unless set).
    pub fn level(&self) -> i64 {
        match self {
            Handler::Shared(shared) => shared.level,
            _ => 0,
        }
    }
}

/// The part of the logging tree `configure_logging` sets: the root and `uvicorn` handlers, the
/// root level and the levels of named loggers.
#[derive(Clone, Debug)]
pub struct Logging {
    pub root_level: i64,
    pub root: Vec<Arc<Handler>>,
    pub uvicorn: Vec<Arc<Handler>>,
    /// `logging.getLogger("uvicorn").propagate` (False once uvicorn configured its logging).
    pub uvicorn_propagate: bool,
    /// Levels set on named loggers (`httpx`, `httpcore`); unset ones are `NOTSET`.
    pub levels: IndexMap<String, i64>,
}

/// The Python class of an `OSError` from `mkdir`.
fn os_error(error: &std::io::Error) -> PyError {
    use std::io::ErrorKind as K;
    let class = match error.kind() {
        K::AlreadyExists => "FileExistsError",
        K::NotFound => "FileNotFoundError",
        K::PermissionDenied => "PermissionError",
        K::NotADirectory => "NotADirectoryError",
        K::IsADirectory => "IsADirectoryError",
        _ => "OSError",
    };
    PyError::new(class, error.to_string())
}

impl Logging {
    /// The logging tree before `configure_logging`: root at WARNING, no handlers.
    pub fn new(uvicorn_propagate: bool) -> Self {
        Self {
            root_level: WARNING,
            root: Vec::new(),
            uvicorn: Vec::new(),
            uvicorn_propagate,
            levels: IndexMap::new(),
        }
    }

    /// The level set on a named logger, `NOTSET` (0) when none is.
    pub fn level_of(&self, name: &str) -> i64 {
        self.levels.get(name).copied().unwrap_or(0)
    }

    fn add(&mut self, handler: Handler) {
        let handler = Arc::new(handler);
        self.root.push(handler.clone());
        if !self.uvicorn_propagate {
            self.uvicorn.push(handler);
        }
    }

    /// `configure_logging(level, file, shared_file, max_bytes=..., backups=...)`: replaces the
    /// previous handlers. On an error the steps before it stay done, as in the original.
    pub fn configure(
        &mut self,
        level: &str,
        file: &str,
        shared_file: &str,
        max_bytes: i64,
        backups: i64,
    ) -> Result<(), PyError> {
        self.root.clear();
        self.uvicorn.clear();
        self.root.push(Arc::new(Handler::Console));
        if !file.is_empty() {
            let path = Path::new(file);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| os_error(&e))?;
            }
            let path = std::path::absolute(path).map_err(|e| os_error(&e))?;
            self.add(Handler::RotatingFile {
                path,
                max_bytes,
                backups,
            });
        }
        let upper = level.to_uppercase();
        if !py_text::strip(shared_file).is_empty() {
            let limits = (MAX_FILE_BYTES.cast_signed(), BACKUP_COUNT.cast_signed());
            let mut shared = SharedProblems::new(shared_file, limits.0, limits.1, Vec::new())
                .map_err(|e| PyError::new("ValueError", e.to_string()))?;
            shared.level = WARNING.max(check_level(&upper)?);
            self.add(Handler::Shared(shared));
        }
        self.root_level = check_level(&upper)?;
        for noisy in ["httpx", "httpcore"] {
            self.levels.insert(noisy.to_string(), WARNING);
        }
        Ok(())
    }
}
