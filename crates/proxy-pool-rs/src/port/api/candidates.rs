//! The module-level side of `proxy_pool.py`: its constants, candidate parsing
//! (`parse_proxy_candidate`, `parse_discovery_payload`), the score (`compute_proxy_score`) and
//! the public view of a pool entry (`_public_entry`, `_safe_proxy_error`).

use base64::Engine;
use indexmap::IndexMap;
use py_value::{PyError, PyInt, PyValue};

pub const POOL_SCAN_INTERVAL: f64 = 600.0;
pub const POOL_CHECK_CONCURRENCY: usize = 6;
pub const POOL_MAX_CANDIDATES_PER_SCAN: i64 = 24;
pub const POOL_MAX_STORED: usize = 100;
pub const POOL_MAX_MANUAL: usize = 1000;
pub const POOL_CONNECT_TIMEOUT: f64 = 6.0;
pub const POOL_READ_TIMEOUT: f64 = 10.0;

pub const UA_PROXY_POOL_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS ua_proxy_pool (
    address TEXT PRIMARY KEY,
    host TEXT NOT NULL,
    port INTEGER NOT NULL,
    protocol TEXT NOT NULL,
    source TEXT NOT NULL,
    country TEXT NOT NULL DEFAULT 'UA',
    username TEXT NOT NULL DEFAULT '',
    password TEXT NOT NULL DEFAULT '',
    external_ip TEXT,
    alive INTEGER NOT NULL DEFAULT 0,
    latency_ms REAL,
    ok_count INTEGER NOT NULL DEFAULT 0,
    fail_count INTEGER NOT NULL DEFAULT 0,
    dtek_ok_count INTEGER NOT NULL DEFAULT 0,
    dtek_fail_count INTEGER NOT NULL DEFAULT 0,
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    score REAL NOT NULL DEFAULT 0.0,
    last_checked_at TEXT,
    last_ok_at TEXT,
    last_error TEXT
)";

/// The public lists of Ukrainian proxies: (source name, format, URL).
#[rustfmt::skip]
pub const DISCOVERY_SOURCES: [(&str, &str, &str); 5] = [
    ("geonode-ua", "geonode_json", "https://proxylist.geonode.com/api/proxy-list?country=UA&limit=50&page=1&sort_by=lastChecked&sort_type=desc"),
    ("proxyscrape-v4-ua", "proxyscrape_json", "https://api.proxyscrape.com/v4/free-proxy-list/get?request=get_proxies&country=ua&proxy_format=protocolipport&format=json&timeout=10000"),
    ("proxyscrape-v2-ua", "plain_socks_http", "https://api.proxyscrape.com/v2/?request=displayproxies&protocol=all&timeout=10000&country=UA&ssl=all&anonymity=all"),
    ("proxyscrape-socks4-ua", "plain_socks4", "https://api.proxyscrape.com/v2/?request=displayproxies&protocol=socks4&timeout=10000&country=UA&ssl=all&anonymity=all"),
    ("monosans-geo-ua", "monosans_geo", "https://raw.githubusercontent.com/monosans/proxy-list/main/proxies_geolocation/all.txt"),
];

/// A pool entry or a candidate: the original's dict, keys in its order.
pub type Entry = IndexMap<String, PyValue>;

pub(crate) fn text(s: impl Into<String>) -> PyValue {
    PyValue::Str(s.into())
}

pub(crate) fn int(i: i64) -> PyValue {
    PyValue::Int(PyInt::Small(i))
}

/// `bool(entry.get(key))`.
pub(crate) fn truthy(entry: &Entry, key: &str) -> bool {
    entry.get(key).is_some_and(PyValue::truthy)
}

/// `str(entry.get(key) or default)`.
pub(crate) fn str_or(entry: &Entry, key: &str, default: &str) -> String {
    match entry.get(key) {
        Some(v) if v.truthy() => v.py_str(),
        _ => default.to_string(),
    }
}

/// `_proxy_address(host, port)`.
pub fn proxy_address(host: &str, port: impl std::fmt::Display) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// `_safe_proxy_error(error, item)`: the item's credentials (and their Basic token) hidden,
/// at most 500 characters.
pub fn safe_proxy_error(error: &str, item: &Entry) -> String {
    let username = str_or(item, "username", "");
    let password = str_or(item, "password", "");
    let mut secrets = vec![username.clone(), password.clone()];
    if !username.is_empty() {
        let pair = format!("{username}:{password}");
        secrets.push(base64::engine::general_purpose::STANDARD.encode(pair));
    }
    secrets.retain(|s| !s.is_empty());
    secrets.sort_by_key(|s| std::cmp::Reverse(s.chars().count()));
    let mut value = error.to_string();
    for secret in secrets {
        value = value.replace(&secret, "[приховано]");
    }
    value.chars().take(500).collect()
}

/// `_public_entry(item)`: without the credentials, with `has_auth`, the error made safe.
pub fn public_entry(item: &Entry) -> Entry {
    let mut public: Entry = item
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "username" | "password" | "_line"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    public.insert("has_auth".into(), PyValue::Bool(truthy(item, "username")));
    if truthy(&public, "last_error") {
        let error = public
            .get("last_error")
            .map(PyValue::py_str)
            .unwrap_or_default();
        public.insert("last_error".into(), text(safe_proxy_error(&error, item)));
    }
    public
}

/// A Python number as `compute_proxy_score`'s arithmetic sees it (a `bool` is an `Int`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Num {
    Int(i128),
    Float(f64),
}

impl Num {
    /// `float(x)`.
    fn float(self) -> f64 {
        match self {
            Num::Int(i) => i as f64,
            Num::Float(f) => f,
        }
    }

    fn add(self, other: Num) -> Num {
        match (self, other) {
            (Num::Int(a), Num::Int(b)) => Num::Int(a + b),
            (a, b) => Num::Float(a.float() + b.float()),
        }
    }

    /// `self <= other` for an int `other`.
    fn le(self, other: i128) -> bool {
        match self {
            Num::Int(i) => i <= other,
            Num::Float(f) => f <= other as f64,
        }
    }

    /// `self > other` for an int `other`.
    fn gt(self, other: i128) -> bool {
        match self {
            Num::Int(i) => i > other,
            Num::Float(f) => f > other as f64,
        }
    }

    /// `self / other` (true division; ints divide correctly rounded).
    fn div(self, other: Num) -> f64 {
        match (self, other) {
            (Num::Int(a), Num::Int(b)) => true_div(a, b),
            (a, b) => a.float() / b.float(),
        }
    }
}

/// `a / b` of two ints, correctly rounded to the nearest float (ties to even), as CPython does.
fn true_div(a: i128, b: i128) -> f64 {
    const EXACT: u128 = 1 << 53;
    let negative = (a < 0) != (b < 0);
    let (a, b) = (a.unsigned_abs(), b.unsigned_abs());
    if a == 0 || (a <= EXACT && b <= EXACT) {
        let q = a as f64 / b as f64;
        return if negative { -q } else { q };
    }
    let bits = |x: u128| 128 - x.leading_zeros() as i32;
    let shift = (55 + bits(b) - bits(a)).max(0);
    let num = a << shift;
    let (mut q, r) = (num / b, num % b);
    let extra = bits(q) - 53;
    let low = q & ((1u128 << extra) - 1);
    let half = 1u128 << (extra - 1);
    q >>= extra;
    if low > half || (low == half && (r != 0 || q & 1 == 1)) {
        q += 1;
    }
    let value = q as f64 * 2f64.powi(extra - shift);
    if negative { -value } else { value }
}

/// `round(x, 1)`: the correctly rounded one-decimal value (ties to even on the exact binary
/// value, as CPython's `round` does).
pub fn round1(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    format!("{x:.1}").parse().unwrap_or(x)
}

/// The arguments of `compute_proxy_score`.
#[derive(Clone, Debug, PartialEq)]
pub struct ScoreArgs {
    pub alive: bool,
    pub latency_ms: Option<f64>,
    pub ok_count: Num,
    pub fail_count: Num,
    pub dtek_ok_count: Num,
    pub dtek_fail_count: Num,
    pub consecutive_failures: Num,
    pub protocol: String,
    /// `None` and `""` both count as no country.
    pub country: Option<String>,
}

impl Default for ScoreArgs {
    fn default() -> Self {
        ScoreArgs {
            alive: false,
            latency_ms: None,
            ok_count: Num::Int(0),
            fail_count: Num::Int(0),
            dtek_ok_count: Num::Int(0),
            dtek_fail_count: Num::Int(0),
            consecutive_failures: Num::Int(0),
            protocol: "socks5h".into(),
            country: Some("UA".into()),
        }
    }
}

/// `compute_proxy_score(...)`: the proxy's rating from 0.0 to 100.0.
pub fn compute_proxy_score(a: &ScoreArgs) -> f64 {
    let total = a.ok_count.add(a.fail_count);
    if !a.alive && a.ok_count.le(0) && a.dtek_ok_count.le(0) {
        return 0.0;
    }
    let reliability = if total.gt(0) {
        let base = if total.gt(1) { total } else { Num::Int(1) };
        a.ok_count.div(base) * 45.0
    } else if a.alive {
        20.0
    } else {
        0.0
    };
    let speed = match a.latency_ms {
        None => 15.0 * f64::from(u8::from(a.alive)),
        Some(l) if l <= 0.0 => 15.0 * f64::from(u8::from(a.alive)),
        Some(l) if l <= 150.0 => 35.0,
        Some(l) if l <= 3000.0 => {
            let s = 35.0 * (1.0 - (l - 150.0) / 3000.0);
            if s > 5.0 { s } else { 5.0 }
        }
        Some(_) => 2.0,
    };
    let dtek_total = a.dtek_ok_count.add(a.dtek_fail_count);
    let dtek_bonus = if dtek_total.gt(0) {
        a.dtek_ok_count.div(dtek_total) * 15.0
    } else if a.alive {
        5.0
    } else {
        0.0
    };
    let proto_bonus = match a.protocol.as_str() {
        "socks5h" | "socks5" => 3.0,
        "socks4" | "socks4a" => 2.0,
        _ => 1.0,
    };
    let country = a.country.as_deref().unwrap_or_default();
    let country_bonus = if country.to_uppercase() == "UA" {
        2.0
    } else {
        0.0
    };
    let mut raw = reliability + speed + dtek_bonus + proto_bonus + country_bonus;
    if !a.alive {
        raw -= 35.0;
    }
    if a.consecutive_failures.gt(0) {
        let penalty = a.consecutive_failures.float() * 12.0;
        raw -= if penalty < 45.0 { penalty } else { 45.0 };
    }
    let capped = if raw < 100.0 { raw } else { 100.0 };
    round1(if capped > 0.0 { capped } else { 0.0 })
}

/// `int(raw_port)` as `parse_proxy_candidate` takes it: `None` for the errors it catches.
fn port_of(raw: &PyValue) -> Result<Option<i64>, PyError> {
    match raw.py_int() {
        Ok(PyInt::Small(port)) => Ok(Some(port)),
        Ok(PyInt::Big(_)) => Ok(Some(0)),
        Err(e) if e.class == "TypeError" || e.class == "ValueError" => Ok(None),
        Err(e) => Err(e),
    }
}

/// `str.lower()`.
fn lower(s: &str) -> String {
    py_case::lower(s)
}

/// `parse_proxy_candidate(raw_host, raw_port, raw_protocol, source=, country=, allow_private=)`:
/// the normalised candidate (`address`, `host`, `port`, `protocol`, `source`, `country`), or
/// `None` for an invalid or non-public address. `raw_protocol`/`country` `None` count as empty.
pub fn parse_proxy_candidate(
    raw_host: &str,
    raw_port: &PyValue,
    raw_protocol: Option<&str>,
    source: &str,
    country: Option<&str>,
    allow_private: bool,
) -> Result<Option<Entry>, PyError> {
    let host = py_text::strip(raw_host).trim_matches(|c| c == '[' || c == ']');
    if host.is_empty()
        || host
            .chars()
            .any(|c| py_text::is_space(c) || "/\\@\0".contains(c))
    {
        return Ok(None);
    }
    let Some(port) = port_of(raw_port)? else {
        return Ok(None);
    };
    if !(1..=65535).contains(&port) {
        return Ok(None);
    }
    match py_net::ipaddress::ip_address(host) {
        Ok(ip) => {
            let private = match &ip {
                py_net::ipaddress::IpAddress::V4(v4) => v4.is_private(),
                py_net::ipaddress::IpAddress::V6(v6) => v6.is_private(),
            };
            if !ip.is_global() && !(allow_private && private) {
                return Ok(None);
            }
        }
        Err(_) => {
            if matches!(lower(host).as_str(), "localhost" | "broadcasthost") || !host.contains('.')
            {
                return Ok(None);
            }
        }
    }
    let raw = raw_protocol.filter(|p| !p.is_empty()).unwrap_or("socks5h");
    let protocol = match lower(py_text::strip(raw)).as_str() {
        "socks5" | "socks5h" => "socks5h",
        "socks4" | "socks4a" => "socks4",
        "http" | "https" => "http",
        _ => "auto",
    };
    let mut item = Entry::new();
    item.insert("address".into(), text(proxy_address(host, port)));
    item.insert("host".into(), text(host));
    item.insert("port".into(), int(port));
    item.insert("protocol".into(), text(protocol));
    item.insert("source".into(), text(source));
    item.insert(
        "country".into(),
        text(country.unwrap_or_default().to_uppercase()),
    );
    Ok(Some(item))
}

/// `str.splitlines()`.
fn splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let breaks = matches!(
            c,
            '\n' | '\r'
                | '\x0b'
                | '\x0c'
                | '\x1c'
                | '\x1d'
                | '\x1e'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if breaks {
            lines.push(&text[start..i]);
            start = i + c.len_utf8();
            if c == '\r' && chars.peek().is_some_and(|&(_, n)| n == '\n') {
                chars.next();
                start += 1;
            }
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// One character of an IGNORECASE pattern letter: the letter in either case, and the
/// characters CPython's `re` folds to it (U+017F to `s`, U+212A to `k`, U+0130/U+0131 to `i`).
fn folds_to(c: char, letter: char) -> bool {
    c.to_ascii_lowercase() == letter
        || matches!(
            (c, letter),
            ('\u{17f}', 's') | ('\u{212a}', 'k') | ('\u{130}' | '\u{131}', 'i')
        )
}

/// `[A-Za-z0-9._-]` under IGNORECASE.
fn host_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || "._-".contains(c)
        || matches!(c, '\u{17f}' | '\u{212a}' | '\u{130}' | '\u{131}')
}

/// `_HOST_PORT_RE.match(text)`: `(proto, host, port)`.
fn host_port(text: &str) -> Option<(Option<&str>, &str, &str)> {
    let rest_match = |rest: &str| -> Option<(usize, usize)> {
        let host_len: usize = rest
            .chars()
            .take_while(|&c| host_char(c))
            .map(char::len_utf8)
            .sum();
        let after = rest[host_len..].strip_prefix(':')?;
        let digits = after.chars().count();
        (host_len > 0 && (2..=5).contains(&digits) && after.chars().all(py_text::is_decimal))
            .then_some((host_len, host_len + 1))
    };
    for proto in ["socks5h", "socks5", "socks4a", "socks4", "https", "http"] {
        let mut chars = text.char_indices();
        let mut end = 0;
        let matched = proto.chars().all(|letter| {
            chars.next().is_some_and(|(i, c)| {
                end = i + c.len_utf8();
                folds_to(c, letter)
            })
        });
        if let Some(rest) = matched.then(|| text[end..].strip_prefix("://")).flatten()
            && let Some((host_len, port_at)) = rest_match(rest)
        {
            return Some((Some(&text[..end]), &rest[..host_len], &rest[port_at..]));
        }
    }
    let (host_len, port_at) = rest_match(text)?;
    Some((None, &text[..host_len], &text[port_at..]))
}

/// `json.loads(text)` as the payload parsers catch it: `None` for a `ValueError`.
fn json_payload(text: &str) -> Result<Option<PyValue>, PyError> {
    match py_value::loads(text) {
        Ok(v) => Ok(Some(v)),
        Err(py_value::DecodeError::Json(_)) => Ok(None),
        Err(py_value::DecodeError::Other(e)) if e.class == "ValueError" => Ok(None),
        Err(py_value::DecodeError::Other(e)) => Err(e),
    }
}

/// `str(value).lower()` contains `needle`.
fn mentions(items: &[std::borrow::Cow<'_, PyValue>], needle: &str) -> bool {
    items.iter().any(|p| lower(&p.py_str()).contains(needle))
}

/// `parse_discovery_payload(source_name, fmt, text)`: the UA candidates of a public list
/// (`geonode_json`, `proxyscrape_json`, `monosans_geo`, else plain `host:port` lines), each
/// address once.
pub fn parse_discovery_payload(
    source_name: &str,
    fmt: &str,
    text: &str,
) -> Result<Vec<Entry>, PyError> {
    let mut candidates: Vec<Entry> = Vec::new();
    let mut add = |host: &str, port: &PyValue, proto: &str, country: &str| -> Result<(), PyError> {
        let item =
            parse_proxy_candidate(host, port, Some(proto), source_name, Some(country), false)?;
        if let Some(item) = item
            && !candidates
                .iter()
                .any(|c| c.get("address") == item.get("address"))
        {
            candidates.push(item);
        }
        Ok(())
    };
    let get = |row: &PyValue, key: &str| row.get(key).cloned().unwrap_or(PyValue::Null);
    let or = |v: PyValue, default: &str| {
        if v.truthy() {
            v.py_str()
        } else {
            default.to_string()
        }
    };
    match fmt {
        "geonode_json" | "proxyscrape_json" => {
            let Some(payload) = json_payload(text)? else {
                return Ok(Vec::new());
            };
            let key = if fmt == "geonode_json" {
                "data"
            } else {
                "proxies"
            };
            let Some(PyValue::List(rows)) = payload.get(key) else {
                return Ok(Vec::new());
            };
            for row in rows.iter().filter(|r| matches!(r, PyValue::Dict(_))) {
                let ip = or(get(row, "ip"), "");
                if fmt == "geonode_json" {
                    let country = or(get(row, "country"), "UA").to_uppercase();
                    if country != "UA" {
                        continue;
                    }
                    let protocols = py_ops::iterate_or(row.get("protocols"))?;
                    let proto = if mentions(&protocols, "socks5") {
                        "socks5h"
                    } else if mentions(&protocols, "socks4") {
                        "socks4"
                    } else if mentions(&protocols, "http") {
                        "http"
                    } else {
                        "auto"
                    };
                    add(&ip, &get(row, "port"), proto, &country)?;
                } else {
                    let ip_data = match row.get("ip_data") {
                        Some(d @ PyValue::Dict(_)) => d.clone(),
                        _ => PyValue::Dict(IndexMap::new()),
                    };
                    let code = get(&ip_data, "countryCode");
                    let code = if code.truthy() {
                        code
                    } else {
                        get(row, "country")
                    };
                    let country = or(code, "UA").to_uppercase();
                    if country != "UA" {
                        continue;
                    }
                    let proto = lower(&or(get(row, "protocol"), "auto"));
                    add(&ip, &get(row, "port"), &proto, &country)?;
                }
            }
        }
        _ => {
            let monosans = fmt == "monosans_geo";
            let default = if fmt == "plain_socks4" {
                "socks4"
            } else {
                "auto"
            };
            for line in splitlines(text) {
                let line = py_text::strip(line);
                if line.is_empty()
                    || (monosans && !line.to_uppercase().contains("|UA|"))
                    || (!monosans && line.starts_with('#'))
                {
                    continue;
                }
                let part = if monosans {
                    py_text::strip(line.split('|').next().unwrap_or_default())
                } else {
                    line
                };
                if let Some((proto, host, port)) = host_port(part) {
                    let proto = proto.unwrap_or(if monosans { "auto" } else { default });
                    add(host, &text_value(port), proto, "UA")?;
                }
            }
        }
    }
    Ok(candidates)
}

fn text_value(s: &str) -> PyValue {
    PyValue::Str(s.to_string())
}
