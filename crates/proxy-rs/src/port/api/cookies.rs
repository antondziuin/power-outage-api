//! `httpx.Cookies`: CPython 3.13's `http.cookiejar.CookieJar` with `DefaultCookiePolicy()`, as
//! httpx 0.28 drives it. Netscape `Set-Cookie` fields (`parse_ns_headers`, `http2time`), the
//! policy's checks, and the jar's order: `_cookies[domain][path][name]`, dicts that keep their
//! first-set order, and their keys when a cookie is cleared.

use std::cmp::Reverse;

use py_text::{PyInt, parse_int};

use super::url::Url;

/// `http.cookiejar` raised while making the cookies of a response: `make_cookies` drops every
/// `Set-Cookie` cookie of it (after the deletions made before the error).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CookieJarError;

/// One cookie of the jar (`http.cookiejar.Cookie`).
#[derive(Clone, Debug, PartialEq)]
struct Cookie {
    version: i64,
    name: String,
    value: Option<String>,
    port: Option<String>,
    port_specified: bool,
    domain: String,
    domain_specified: bool,
    path: String,
    secure: bool,
    expires: Option<i64>,
}

type Names = Vec<Cookie>;

/// The client's `http.cookiejar.CookieJar`.
#[derive(Default, Debug)]
pub struct CookieJar {
    domains: Vec<(String, Vec<(String, Names)>)>,
}

/// What the policy reads of `urllib.request.Request(str(url))`.
struct Req {
    /// `request_host`: the netloc (user info included) without `:digits`, lower-cased.
    host: String,
    /// `eff_request_host`: `host`, with `.local` when it has no dot.
    erhn: String,
    /// `request_path`: the path escaped (`escape_path`), starting with `/`.
    path: String,
    /// `request_port`: after the first `:` of the unquoted netloc, `None` when `int()` refuses
    /// it, `"80"` without one.
    port: Option<String>,
    scheme: String,
}

impl Req {
    fn of(url: &Url) -> Req {
        let netloc = match url.userinfo.as_str() {
            "" => url.netloc(),
            user => format!("{user}@{}", url.netloc()),
        };
        let digits = netloc.trim_end_matches(|c: char| c.is_ascii_digit());
        let host = match digits.strip_suffix(':') {
            Some(host) if digits.len() < netloc.len() => host,
            _ => &netloc,
        };
        let host = py_case::lower(host);
        let erhn = match host.contains('.') {
            true => host.clone(),
            false => format!("{host}.local"),
        };
        let unquoted = String::from_utf8_lossy(&super::client::unquote(&netloc)).into_owned();
        let port = match unquoted.split_once(':') {
            None => Some("80".to_string()),
            Some((_, port)) => parse_int(port).is_ok().then(|| port.to_string()),
        };
        let path = escape_path(&url.path);
        let path = match path.starts_with('/') {
            true => path,
            false => format!("/{path}"),
        };
        Req {
            host,
            erhn,
            path,
            port,
            scheme: url.scheme.clone(),
        }
    }
}

/// `escape_path`: `urllib.parse.quote(path, HTTP_PATH_SAFE)`, then every `%xx` upper-cased.
fn escape_path(path: &str) -> String {
    let safe = |b: u8| b.is_ascii_alphanumeric() || b"_.-~%/;:@&=+$,!*'()".contains(&b);
    let mut quoted = String::with_capacity(path.len());
    for &b in path.as_bytes() {
        match safe(b) {
            true => quoted.push(char::from(b)),
            false => quoted.push_str(&format!("%{b:02X}")),
        }
    }
    let t = quoted.as_bytes();
    let mut out = String::with_capacity(t.len());
    let mut i = 0;
    while i < t.len() {
        if t[i] == b'%'
            && t.get(i + 1..i + 3)
                .is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit))
        {
            out.push('%');
            out.push_str(&quoted[i + 1..i + 3].to_ascii_uppercase());
            i += 3;
        } else {
            out.push(char::from(t[i]));
            i += 1;
        }
    }
    out
}

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Where a run of bytes `f` accepts, starting at `from`, ends.
fn run(t: &[u8], from: usize, f: fn(u8) -> bool) -> usize {
    from + t
        .get(from..)
        .map_or(0, |rest| rest.iter().take_while(|&&b| f(b)).count())
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

/// `MONTHS_LOWER.index(name.lower()) + 1`.
fn month(name: &str) -> Option<i64> {
    let lower = name.to_ascii_lowercase();
    MONTHS
        .iter()
        .position(|m| *m == lower)
        .map(|i| i as i64 + 1)
}

/// `_timegm`: the fields checked, then `calendar.timegm` (a day past the month's end runs on).
fn timegm(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<i64> {
    let ok = y >= 1970 && (1..=12).contains(&mo) && (1..=31).contains(&d);
    if !(ok && (0..=24).contains(&h) && (0..=59).contains(&mi) && (0..=61).contains(&s)) {
        return None;
    }
    let y = if mo <= 2 { y - 1 } else { y };
    let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
    let doy = (153 * ((mo + 9) % 12) + 2) / 5;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468 + d - 1;
    Some(((days * 24 + h) * 60 + mi) * 60 + s)
}

/// `STRICT_DATE_RE` (`Wdy, DD Mon YYYY HH:MM:SS GMT`): day, month, year, hour, minute, second.
fn strict(text: &str) -> Option<[&str; 6]> {
    let text = text.strip_suffix('\n').unwrap_or(text);
    let t = text.as_bytes();
    if t.len() != 29 {
        return None;
    }
    let d = |i: usize| t[i].is_ascii_digit();
    let lc = |i: usize| t[i].is_ascii_lowercase();
    let head = b"SMTWF".contains(&t[0]) && lc(1) && lc(2) && &t[3..5] == b", " && d(5) && d(6);
    let date = t[7] == b' ' && b"JFMASOND".contains(&t[8]) && lc(9) && lc(10) && t[11] == b' ';
    let clock = (17..25).all(|i| {
        if i == 19 || i == 22 {
            t[i] == b':'
        } else {
            d(i)
        }
    });
    let year = (12..16).all(d) && t[16] == b' ' && &t[25..] == b" GMT";
    (head && date && clock && year).then(|| {
        let at = |a: usize, b: usize| &text[a..b];
        [
            at(5, 7),
            at(8, 11),
            at(12, 16),
            at(17, 19),
            at(20, 22),
            at(23, 25),
        ]
    })
}

/// The groups of `LOOSE_HTTP_DATE_RE` (byte ranges of the text).
struct Loose {
    day: (usize, usize),
    mon: (usize, usize),
    yr: (usize, usize),
    clock: Option<[(usize, usize); 3]>,
    tz: Option<(usize, usize)>,
}

/// `(?:\s+|[-\/])` at `at`: where it can end, the longest first.
fn seps(t: &[u8], at: usize) -> Vec<usize> {
    let end = run(t, at, is_ws);
    if end > at {
        (at + 1..=end).rev().collect()
    } else if matches!(t.get(at), Some(b'-' | b'/')) {
        vec![at + 1]
    } else {
        Vec::new()
    }
}

/// `(?:\s+|:)(\d\d?):(\d\d)(?::(\d\d))?` at `at` (its only match that can lead anywhere: a
/// shorter one leaves a character the rest of the pattern cannot start with).
fn clock(t: &[u8], at: usize) -> Option<([(usize, usize); 3], usize)> {
    let mut i = run(t, at, is_ws);
    if i == at {
        (t.get(at) == Some(&b':')).then_some(())?;
        i = at + 1;
    }
    let n = run(t, i, |b| b.is_ascii_digit()) - i;
    let h = [2, 1]
        .into_iter()
        .find(|&h| n >= h && t.get(i + h) == Some(&b':'))?;
    let m = i + h + 1;
    (run(t, m, |b| b.is_ascii_digit()) >= m + 2).then_some(())?;
    let sec = t.get(m + 2) == Some(&b':') && run(t, m + 3, |b| b.is_ascii_digit()) >= m + 5;
    let s = if sec { (m + 3, m + 5) } else { (m + 2, m + 2) };
    Some(([(i, i + h), (m, m + 2), s], if sec { m + 5 } else { m + 2 }))
}

/// `([-+]?\d{2,4}|(?![APap][Mm]\b)[A-Za-z]+)` at `i`: where it ends (greedy; a shorter match
/// leaves a digit or a letter the rest cannot start with).
fn zone(t: &[u8], i: usize) -> Option<usize> {
    let s = i + usize::from(matches!(t.get(i), Some(b'-' | b'+')));
    let n = t.get(s..).map_or(0, |r| {
        r.iter().take(4).take_while(|&&b| b.is_ascii_digit()).count()
    });
    if n >= 2 {
        return Some(s + n);
    }
    let ampm = matches!(t.get(i), Some(b'A' | b'P' | b'a' | b'p'))
        && matches!(t.get(i + 1), Some(b'M' | b'm'))
        && !t.get(i + 2).is_some_and(|&b| is_word(b));
    let end = run(t, i, |b| b.is_ascii_alphabetic());
    (!ampm && end > i).then_some(end)
}

/// `(?:\(\w+\)\s*)?$` at `i`.
fn ends(t: &[u8], i: usize) -> bool {
    let mut j = i;
    let w = run(t, i + 1, is_word);
    if t.get(i) == Some(&b'(') && w > i + 1 && t.get(w) == Some(&b')') {
        j = run(t, w + 1, is_ws);
    }
    j == t.len() || (j + 1 == t.len() && t[j] == b'\n')
}

/// `\s*(?:(zone)\s*)?(?:\(\w+\)\s*)?$` at `at`: the zone's range, when it matches.
fn rest(t: &[u8], at: usize) -> Option<Option<(usize, usize)>> {
    let i = run(t, at, is_ws);
    if let Some(end) = zone(t, i)
        && ends(t, run(t, end, is_ws))
    {
        return Some(Some((i, end)));
    }
    ends(t, i).then_some(None)
}

/// `LOOSE_HTTP_DATE_RE.search(text)`, backtracking as `re` does where it can matter.
fn loose(t: &[u8]) -> Option<Loose> {
    for d in [2, 1] {
        if t.len() < d || !t[..d].iter().all(u8::is_ascii_digit) {
            continue;
        }
        for s1 in seps(t, d) {
            let m_end = run(t, s1, is_word);
            if m_end <= s1 {
                continue;
            }
            for m in [m_end] {
                for s2 in seps(t, m) {
                    let y_end = run(t, s2, |b| b.is_ascii_digit());
                    if y_end <= s2 {
                        continue;
                    }
                    let y_min = y_end.saturating_sub(4).max(s2 + 1);
                    for y in (y_min..=y_end).rev() {
                        let with_clock =
                            clock(t, y).and_then(|(c, e)| Some((Some(c), rest(t, e)?)));
                        if let Some((clock, tz)) = with_clock.or_else(|| Some((None, rest(t, y)?)))
                        {
                            return Some(Loose {
                                day: (0, d),
                                mon: (s1, m),
                                yr: (s2, y),
                                clock,
                                tz,
                            });
                        }
                    }
                }
            }
        }
    }
    None
}

/// `WEEKDAY_RE.sub("", text, 1)`: the length of the weekday prefix.
fn weekday(t: &[u8]) -> usize {
    let days = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
    if t.len() < 3
        || !days
            .iter()
            .any(|d| t[..3].eq_ignore_ascii_case(d.as_bytes()))
    {
        return 0;
    }
    let i = run(t, 3, |b| b.is_ascii_alphabetic());
    run(t, i + usize::from(t.get(i) == Some(&b',')), is_ws)
}

/// `offset_from_tz_string` of an upper-cased zone of [`zone`].
fn offset(tz: &str) -> Option<i64> {
    if ["GMT", "UTC", "UT", "Z"].contains(&tz) {
        return Some(0);
    }
    let (sign, digits) = match tz.as_bytes().first() {
        Some(b'-') => (-1, &tz[1..]),
        Some(b'+') => (1, &tz[1..]),
        _ => (1, tz),
    };
    if !(2..=4).contains(&digits.len()) || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let h = if digits.len() == 3 { 1 } else { 2 };
    let hours: i64 = digits[..h].parse().ok()?;
    let minutes: i64 = digits[h..].parse().unwrap_or(0);
    Some(sign * (3600 * hours + 60 * minutes))
}

/// The year of `time.localtime(now)` (the C runtime's reading of the zone on Windows).
fn local_year(now: i64) -> i64 {
    let at = jiff::Timestamp::from_second(now).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    let zone = jiff::tz::TimeZone::system();
    let zone = match cfg!(windows) {
        true => logs_rs::port::api::crt_zone(&zone, at),
        false => zone,
    };
    i64::from(at.to_zoned(zone).year())
}

/// `http2time(text)` with `time.time()` at `now` (two-digit years are read against its local
/// year): Unix seconds, `None` for a text it does not read, the error it raises (a strict date
/// with an unknown month, a year of more than 4300 digits).
pub fn http2time(text: &str, now: i64) -> Result<Option<i64>, CookieJarError> {
    if let Some([day, mon, yr, h, mi, s]) = strict(text) {
        let mon = month(mon).ok_or(CookieJarError)?;
        let n = |x: &str| x.parse::<i64>().unwrap_or(0);
        return Ok(timegm(n(yr), mon, n(day), n(h), n(mi), n(s)));
    }
    let text = py_text::lstrip(text);
    let text = &text[weekday(text.as_bytes())..];
    let Some(p) = loose(text.as_bytes()) else {
        return Ok(None);
    };
    let at = |(a, b): (usize, usize)| &text[a..b];
    let n = |x: &str| x.parse::<i64>().unwrap_or(0);
    let mut yr = parse_int(at(p.yr))
        .map_err(|_| CookieJarError)?
        .saturating_i64();
    if yr > 9999 {
        return Ok(None);
    }
    let mon = match month(at(p.mon)) {
        Some(mon) => mon,
        None => match parse_int(at(p.mon)).map(|m| m.saturating_i64()) {
            Ok(mon @ 1..=12) => mon,
            _ => return Ok(None),
        },
    };
    if yr < 1000 {
        let current = local_year(now);
        let m = current % 100 - yr;
        yr += current - current % 100;
        if m.abs() > 50 {
            yr += if m > 0 { 100 } else { -100 };
        }
    }
    let [h, mi, s] = p.clock.map_or([0; 3], |c| c.map(|r| n(at(r))));
    let Some(t) = timegm(yr, mon, n(at(p.day)), h, mi, s) else {
        return Ok(None);
    };
    let tz =
        p.tz.map_or("UTC".to_string(), |r| at(r).to_ascii_uppercase());
    Ok(offset(&tz).map(|o| t - o))
}

/// A value of `parse_ns_headers`' pairs.
enum Val {
    None,
    Text(String),
    /// An `expires` attribute that `http2time` read.
    Time(i64),
}

fn strip_quotes(text: &str) -> &str {
    let text = text.strip_prefix('"').unwrap_or(text);
    text.strip_suffix('"').unwrap_or(text)
}

/// `parse_ns_headers([header])`: the name pair first, then the attributes.
fn parse_ns(header: &str, now: i64) -> Result<Vec<(String, Val)>, CookieJarError> {
    let mut pairs = Vec::new();
    let mut version_set = false;
    for (ii, param) in header.split(';').enumerate() {
        let param = py_text::strip(param);
        let (key, val) = param
            .split_once('=')
            .map_or((param, None), |(k, v)| (k, Some(v)));
        let mut key = py_text::strip(key).to_string();
        if key.is_empty() {
            match ii {
                0 => break,
                _ => continue,
            }
        }
        let mut val = val.map_or(Val::None, |v| Val::Text(py_text::strip(v).to_string()));
        if ii != 0 {
            let lc = py_case::lower(&key);
            if [
                "expires", "domain", "path", "secure", "version", "port", "max-age",
            ]
            .contains(&lc.as_str())
            {
                key = lc;
            }
            if let ("version" | "expires", Val::Text(v)) = (key.as_str(), &val) {
                val = match key.as_str() {
                    "version" => Val::Text(strip_quotes(v).to_string()),
                    _ => http2time(strip_quotes(v), now)?.map_or(Val::None, Val::Time),
                };
            }
            version_set |= key == "version";
        }
        pairs.push((key, val));
    }
    if !pairs.is_empty() && !version_set {
        pairs.push(("version".into(), Val::Text("0".into())));
    }
    Ok(pairs)
}

/// An expiry of `_normalized_cookie_tuples`: Unix seconds, or a Max-Age so large that
/// `Cookie()`'s `int(float(expires))` raises `OverflowError`.
enum Expiry {
    At(i64),
    Overflow,
}

/// `(name, value, standard, rest)` of `_normalized_cookie_tuples`, the standard attributes the
/// jar reads (`port`: `Some(None)` for a `Port` without a value).
#[derive(Default)]
struct Tuple {
    name: String,
    value: Option<String>,
    version: Option<String>,
    expires: Option<Expiry>,
    domain: Option<String>,
    path: Option<String>,
    port: Option<Option<String>>,
    secure: Option<bool>,
}

/// One cookie of `_normalized_cookie_tuples`; `Ok(None)`: a bad cookie, left out.
fn normalize(pairs: Vec<(String, Val)>, now: i64) -> Result<Option<Tuple>, CookieJarError> {
    let mut pairs = pairs.into_iter();
    let Some((name, value)) = pairs.next() else {
        return Ok(None);
    };
    let text = |v: Val| match v {
        Val::Text(s) => Some(s),
        _ => None,
    };
    let mut t = Tuple {
        name,
        value: text(value),
        ..Tuple::default()
    };
    let mut max_age_set = false;
    for (k, v) in pairs {
        let lc = py_case::lower(&k);
        match lc.as_str() {
            "secure" if t.secure.is_none() => {
                t.secure = Some(text(v).is_none_or(|s| !s.is_empty()))
            }
            "domain" | "version" | "path" => {
                let slot = match lc.as_str() {
                    "domain" => &mut t.domain,
                    "version" => &mut t.version,
                    _ => &mut t.path,
                };
                if slot.is_none() {
                    let Some(v) = text(v) else { return Ok(None) };
                    *slot = Some(if lc == "domain" {
                        py_case::lower(&v)
                    } else {
                        v
                    });
                }
            }
            "expires" if t.expires.is_none() && !max_age_set => {
                if let Val::Time(at) = v {
                    t.expires = Some(Expiry::At(at));
                }
            }
            "max-age" => {
                max_age_set = true;
                // `int(None)` is a TypeError, which the `except ValueError` lets through.
                let v = text(v).ok_or(CookieJarError)?;
                t.expires = Some(match parse_int(&v) {
                    Err(_) => return Ok(None),
                    Ok(PyInt::Small(age)) => Expiry::At(now.saturating_add(age)),
                    Ok(PyInt::Big(age)) if age.starts_with('-') => Expiry::At(i64::MIN),
                    Ok(PyInt::Big(age)) if age.parse::<f64>().is_ok_and(f64::is_finite) => {
                        Expiry::At(i64::MAX)
                    }
                    Ok(PyInt::Big(_)) => Expiry::Overflow,
                });
            }
            "port" if t.port.is_none() => t.port = Some(text(v)),
            _ => {}
        }
    }
    Ok(Some(t))
}

/// `domain` as `DefaultCookiePolicy` compares it: with a leading dot.
fn dot_domain(domain: &str) -> String {
    match !domain.is_empty() && !domain.starts_with('.') {
        true => format!(".{domain}"),
        false => domain.to_string(),
    }
}

/// `DefaultCookiePolicy().set_ok(cookie, request)` for a Netscape cookie.
fn set_ok(c: &Cookie, req: &Req) -> bool {
    if c.version > 0 {
        return false;
    }
    if c.domain_specified {
        let domain = c.domain.as_str();
        let undotted = domain.strip_prefix('.').unwrap_or(domain);
        if !undotted.contains('.') && !req.erhn.ends_with(".local") {
            return false;
        }
        let ends = req.erhn.ends_with(domain) || req.erhn.ends_with(&format!("{undotted}.local"));
        let dotted = req.erhn.starts_with('.') || format!(".{}", req.erhn).ends_with(domain);
        if c.version == 0 && !ends && !dotted {
            return false;
        }
    }
    if c.port_specified {
        let wanted = req.port.as_deref().unwrap_or("80");
        for p in c.port.as_deref().unwrap_or_default().split(',') {
            if parse_int(p).is_err() {
                return false;
            }
            if p == wanted {
                return true;
            }
        }
        return false;
    }
    true
}

/// `DefaultCookiePolicy().return_ok(cookie, request)` with `time.time()` at `now`.
fn return_ok(c: &Cookie, req: &Req, now: i64) -> bool {
    let secure_ok = !c.secure || matches!(req.scheme.as_str(), "https" | "wss");
    let wanted = req.port.as_deref().unwrap_or("80");
    let port_ok = c
        .port
        .as_deref()
        .is_none_or(|p| p.is_empty() || p.split(',').any(|p| p == wanted));
    let domain_ok = c.version != 0 || format!(".{}", req.erhn).ends_with(&dot_domain(&c.domain));
    c.version <= 0 && secure_ok && c.expires.is_none_or(|at| at > now) && port_ok && domain_ok
}

/// `path_return_ok(path, request)`.
fn path_ok(path: &str, req_path: &str) -> bool {
    req_path == path
        || (req_path.starts_with(path)
            && (path.ends_with('/') || req_path.as_bytes().get(path.len()) == Some(&b'/')))
}

/// The `Set-Cookie` values as httpx decodes header bytes (the response's `Headers.encoding`:
/// ASCII, else UTF-8 when every name and value decodes, else latin-1, which `headers` hold).
fn set_cookie_fields(headers: &[(String, String)]) -> Vec<String> {
    let raw = |s: &str| super::http::latin1(s);
    let all = |ok: fn(&[u8]) -> bool| headers.iter().all(|(k, v)| ok(&raw(k)) && ok(&raw(v)));
    let utf8 = !all(|b| b.is_ascii()) && all(|b| std::str::from_utf8(b).is_ok());
    let fields = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"));
    fields
        .map(|(_, v)| match utf8 {
            true => String::from_utf8_lossy(&raw(v)).into_owned(),
            false => v.clone(),
        })
        .collect()
}

impl CookieJar {
    /// `extract_cookies(response, request)`: `make_cookies` (every cookie made first, the
    /// expired ones clearing their name), then each cookie the policy accepts set in turn.
    /// `Set-Cookie2` fields are not read (the README says what the original does with them).
    pub fn extract(&mut self, url: &Url, headers: &[(String, String)], now: i64) {
        let fields = set_cookie_fields(headers);
        if fields.is_empty() {
            return;
        }
        let req = Req::of(url);
        let parsed: Result<Vec<_>, _> = fields.iter().map(|f| parse_ns(f, now)).collect();
        let Ok(parsed) = parsed else { return };
        let mut tuples = Vec::new();
        for pairs in parsed.into_iter().filter(|p| !p.is_empty()) {
            match normalize(pairs, now) {
                Ok(t) => tuples.extend(t),
                Err(_) => return,
            }
        }
        let mut made = Vec::new();
        for t in tuples {
            match self.make(t, &req, now) {
                Ok(c) => made.extend(c),
                Err(_) => return,
            }
        }
        for mut c in made {
            // `_process_rfc2109_cookies`: a Version=1 cookie is kept as a Netscape cookie.
            if c.version == 1 {
                c.version = 0;
            }
            if set_ok(&c, &req) {
                self.set(c);
            }
        }
    }

    /// `_cookie_from_cookie_tuple`: `Ok(None)` for an invalid version, an expiry that has
    /// passed (a request to delete the cookie, done here) or a cookie the policy refuses for
    /// having no version.
    fn make(&mut self, t: Tuple, req: &Req, now: i64) -> Result<Option<Cookie>, CookieJarError> {
        let version = match t.version.as_deref().map(parse_int) {
            Some(Err(_)) => return Ok(None),
            Some(Ok(v)) => Some(v.saturating_i64()),
            None => None,
        };
        let path = match t.path {
            Some(path) if !path.is_empty() => escape_path(&path),
            _ => {
                let p = req.path.as_str();
                let cut = p.rfind('/').map_or(p, |i| {
                    if version == Some(0) {
                        &p[..i]
                    } else {
                        &p[..=i]
                    }
                });
                if cut.is_empty() {
                    "/".into()
                } else {
                    cut.to_string()
                }
            }
        };
        let domain_specified = t.domain.is_some();
        let domain = match t.domain {
            None => req.erhn.clone(),
            Some(d) if d.starts_with('.') => d,
            Some(d) => format!(".{d}"),
        };
        let (port, port_specified) = match t.port {
            None => (None, false),
            Some(None) => (req.port.clone(), false),
            Some(Some(p)) => (
                Some(p.chars().filter(|&c| !py_text::is_space(c)).collect()),
                true,
            ),
        };
        let expires = match t.expires {
            None => None,
            Some(Expiry::At(at)) if at <= now => {
                self.clear(&domain, &path, &t.name);
                return Ok(None);
            }
            Some(Expiry::At(at)) => Some(at),
            Some(Expiry::Overflow) => return Err(CookieJarError),
        };
        let Some(version) = version else {
            return Ok(None);
        };
        Ok(Some(Cookie {
            version,
            name: t.name,
            value: t.value,
            port,
            port_specified,
            domain,
            domain_specified,
            path,
            secure: t.secure.unwrap_or(false),
            expires,
        }))
    }

    fn names(&mut self, domain: &str, path: &str) -> &mut Names {
        let at = match self.domains.iter().position(|(d, _)| d == domain) {
            Some(at) => at,
            None => {
                self.domains.push((domain.to_string(), Vec::new()));
                self.domains.len() - 1
            }
        };
        let paths = &mut self.domains[at].1;
        let at = match paths.iter().position(|(p, _)| p == path) {
            Some(at) => at,
            None => {
                paths.push((path.to_string(), Vec::new()));
                paths.len() - 1
            }
        };
        &mut paths[at].1
    }

    /// `set_cookie`: a cookie of the same domain, path and name is replaced in its place.
    fn set(&mut self, cookie: Cookie) {
        let names = self.names(&cookie.domain, &cookie.path);
        match names.iter_mut().find(|c| c.name == cookie.name) {
            Some(slot) => *slot = cookie,
            None => names.push(cookie),
        }
    }

    /// `clear(domain, path, name)` (its `KeyError` ignored): the domain and path stay.
    fn clear(&mut self, domain: &str, path: &str, name: &str) {
        let paths = self.domains.iter_mut().find(|(d, _)| d == domain);
        if let Some((_, names)) = paths.and_then(|(_, ps)| ps.iter_mut().find(|(p, _)| p == path)) {
            names.retain(|c| c.name != name);
        }
    }

    /// `add_cookie_header`: the `Cookie` value for `url` with `time.time()` at `now`, the
    /// cookies in jar order and then longest path first.
    pub fn header_for(&self, url: &Url, now: i64) -> Option<String> {
        let req = Req::of(url);
        let dotted = |h: &str| {
            if h.starts_with('.') {
                h.to_string()
            } else {
                format!(".{h}")
            }
        };
        let (host, erhn) = (dotted(&req.host), dotted(&req.erhn));
        let mut found: Vec<&Cookie> = Vec::new();
        for (domain, paths) in &self.domains {
            let dd = dot_domain(domain);
            if !(host.ends_with(&dd) || erhn.ends_with(&dd)) {
                continue;
            }
            for (_, names) in paths.iter().filter(|(p, _)| path_ok(p, &req.path)) {
                found.extend(names.iter().filter(|c| return_ok(c, &req, now)));
            }
        }
        found.sort_by_key(|c| Reverse(c.path.chars().count()));
        let parts: Vec<String> = found
            .iter()
            .map(|c| match &c.value {
                Some(v) => format!("{}={v}", c.name),
                None => c.name.clone(),
            })
            .collect();
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    /// No cookie in the jar.
    pub fn is_empty(&self) -> bool {
        self.domains
            .iter()
            .all(|(_, paths)| paths.iter().all(|(_, n)| n.is_empty()))
    }
}
