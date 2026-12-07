//! The Rust API of `admin.py`'s admin auth, for the door's edge gate
//! (`rust/app/src/edge/gate.rs`, P3 slice 3): the session store as Python wrote it, sessions,
//! the bearer check, the lockout with its shared overflow bucket, the request helpers and the
//! `AdminGate` decision with its responses. Plain Rust types and a clock seam; the gate does the
//! I/O and the logging (the messages are here).

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use base64::Engine as _;
use hmac::{Hmac, Mac};
use indexmap::IndexMap;
use py_net::ipaddress::{IpAddress, Ipv6, ip_address};
use py_value::decode::DecodeError;
use py_value::{PyInt, PyValue};
use sha2::{Digest, Sha256};
use starlette_compat::headers::{RawHeaders, from_latin1};
use starlette_compat::response::{Response, json_detail, response};

pub use super::cookies::{cookie_parser, request_cookies, unquote};
pub use password::{ERROR, PasswordLog, Resolved, WARNING, resolve_password};
pub use writer::{
    Opened, Random, SaveError, SessionFile, login_redirect, public_url, system_random, token_hex,
    token_urlsafe,
};

mod password;
mod writer;

/// `COOKIE_NAME`.
pub const COOKIE_NAME: &str = "power_admin";
/// `SESSION_TTL`, seconds.
pub const SESSION_TTL: i64 = 30 * 24 * 3600;
/// `LOGIN_MAX_FAILURES` in `LOGIN_WINDOW` seconds lock a client out.
pub const LOGIN_MAX_FAILURES: usize = 10;
pub const LOGIN_WINDOW: i64 = 15 * 60;
/// `LOGIN_MAX_CLIENTS`: failure buckets kept before new clients share `(kind, "*")`.
pub const LOGIN_MAX_CLIENTS: usize = 10_000;
pub const NO_STORE: &str = "private, no-store";
pub const AUTH_REQUIRED: &str = "Потрібен вхід адміністратора";
pub const ADMIN_REALM: &str = "Bearer realm=\"admin\"";
pub const CROSS_SITE: &str = "Запит з іншого сайту відхилено";
pub const TOKEN_READ_ONLY: &str = "Токен API дає доступ лише до читання даних";
/// The logger of every message here (`log = logging.getLogger("power.admin")`).
pub const LOGGER: &str = "power.admin";
/// `admin_sessions.json`, next to `POWER_ADMIN_PASSWORD_FILE` (`AdminAuth.from_settings`).
pub const SESSIONS_FILE: &str = "admin_sessions.json";
/// `PRIVATE_HEADERS` (`{"Cache-Control": NO_STORE, **FRAME_DENY}`), in that order.
pub const PRIVATE_HEADERS: [(&str, &str); 3] = [
    ("Cache-Control", NO_STORE),
    ("X-Frame-Options", "DENY"),
    ("Content-Security-Policy", "frame-ancestors 'none'"),
];

/// `time.time()` of `AdminAuth` (the wall clock; the door passes its `POWER_TEST_NOW` clock).
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// `time.time()`.
pub fn system_clock() -> Clock {
    Arc::new(
        || match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(after) => after.as_nanos() as f64 / 1e9,
            Err(before) => -(before.duration().as_nanos() as f64) / 1e9,
        },
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every critical section leaves the data consistent, so a poisoned lock is still usable.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn digest(value: &[u8]) -> [u8; 32] {
    Sha256::digest(value).into()
}

fn hmac_sha256(key: &[u8], data: &[&[u8]]) -> [u8; 32] {
    // INFALLIBLE: HMAC takes a key of any length.
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    for part in data {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

/// `hmac.compare_digest`: equal length and bytes, in time that does not depend on the bytes.
pub fn compare_digest(a: &[u8], b: &[u8]) -> bool {
    bool::from(subtle::ConstantTimeEq::ct_eq(a, b))
}

/// `text.encode("latin-1", "replace")`.
fn latin1_replace(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| u8::try_from(u32::from(c)).unwrap_or(b'?'))
        .collect()
}

// ---------- the request ----------

/// What the gate reads of a request, as the ASGI scope holds it behind the door.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestHead {
    pub method: String,
    /// `scope["path"]`: percent-decoded as uvicorn decodes it.
    pub path: String,
    /// `scope["root_path"]` (empty in this app).
    pub root_path: String,
    /// `scope["query_string"]`.
    pub query: Vec<u8>,
    /// `scope["scheme"]` (after the proxy headers).
    pub scheme: String,
    /// `request.client.host`; `None` without a client.
    pub client: Option<String>,
    /// The raw fields in order, names in lower case (as uvicorn and hyper give them).
    pub headers: Vec<(Vec<u8>, Vec<u8>)>,
}

impl RequestHead {
    /// `request.headers.get(name)`: the first field, latin-1 text. `name` is lower case.
    pub fn header(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .find(|(k, _)| k.as_slice() == name.as_bytes())
            .map(|(_, v)| from_latin1(v))
    }

    /// `request.headers.getlist(name)`.
    pub fn header_all(&self, name: &str) -> Vec<String> {
        self.headers
            .iter()
            .filter(|(k, _)| k.as_slice() == name.as_bytes())
            .map(|(_, v)| from_latin1(v))
            .collect()
    }

    /// `request.cookies.get(name)`.
    pub fn cookie(&self, name: &str) -> Option<String> {
        let fields = self.header_all("cookie");
        request_cookies(fields.iter().map(String::as_str)).shift_remove(name)
    }

    /// `route_path(scope)`.
    pub fn route_path(&self) -> String {
        route_path(&self.path, &self.root_path).to_string()
    }
}

/// `route_path(scope)`: the path without `root_path`, as Starlette's router matches it.
pub fn route_path<'a>(path: &'a str, root_path: &str) -> &'a str {
    if !root_path.is_empty()
        && path.starts_with(root_path)
        && (path.len() == root_path.len() || path.as_bytes()[root_path.len()] == b'/')
    {
        let rest = &path[root_path.len()..];
        return if rest.is_empty() { "/" } else { rest };
    }
    path
}

/// `client_key(request)` of `request.client.host`: an IPv4 address as it is, an IPv4-mapped
/// IPv6 address as its IPv4 address, another IPv6 address as its /64 network (scope id
/// dropped), anything else as the text itself, or `unknown` when empty or absent.
pub fn client_key(host: Option<&str>) -> String {
    let host = host.unwrap_or("");
    match ip_address(host) {
        Err(_) if host.is_empty() => "unknown".to_string(),
        Err(_) => host.to_string(),
        Ok(IpAddress::V4(address)) => address.to_string(),
        Ok(IpAddress::V6(address)) => match address.ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let network = Ipv6 {
                    ip: address.ip & !((1u128 << 64) - 1),
                    scope_id: None,
                };
                format!("{network}/64")
            }
        },
    }
}

/// `bearer_token(request)` of the `Authorization` field (`""` when absent): the value after
/// the first space, stripped, when the scheme is `bearer` in any case and the value is not
/// empty.
pub fn bearer_token(authorization: &str) -> Option<String> {
    let (scheme, value) = authorization.split_once(' ').unwrap_or((authorization, ""));
    let value = py_text::strip(value);
    (py_case::lower(scheme) == "bearer" && !value.is_empty()).then(|| value.to_string())
}

fn is_read(method: &str) -> bool {
    method == "GET" || method == "HEAD"
}

/// `is_https(request)`.
pub fn is_https(head: &RequestHead) -> bool {
    head.scheme == "https"
}

/// `is_cross_site(request)`: `Sec-Fetch-Site` other than `same-origin` or `none`; without it,
/// a non-read request whose `Origin` differs (lower case) from `<scheme>://<Host>`.
pub fn is_cross_site(head: &RequestHead) -> bool {
    if let Some(site) = head.header("sec-fetch-site") {
        return site != "same-origin" && site != "none";
    }
    if is_read(&head.method) {
        return false;
    }
    let Some(origin) = head.header("origin") else {
        return false;
    };
    let service = format!(
        "{}://{}",
        head.scheme,
        head.header("host").unwrap_or_default()
    );
    py_case::lower(&origin) != py_case::lower(&service)
}

/// `is_navigation(request)`.
pub fn is_navigation(head: &RequestHead) -> bool {
    head.header("sec-fetch-mode").as_deref() == Some("navigate")
        && head.header("sec-fetch-dest").as_deref() == Some("document")
}

/// `token_allows(method, path)`: the API token reads `/status` and `/api/v1/*` except the
/// address buildings.
pub fn token_allows(method: &str, path: &str) -> bool {
    is_read(method)
        && (path == "/status"
            || (path.starts_with("/api/v1/") && !path.starts_with("/api/v1/address/buildings")))
}

/// `urllib.parse.quote(text, safe="")`: UTF-8, every byte but `A-Za-z0-9_.-~` as `%XX`.
fn quote_all(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"_.-~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The `location` of `login_redirect(request)`: `/login?next=` and the quoted route path with
/// its latin-1 query. `RedirectResponse` quotes it again with a safe set that keeps every
/// character the first quote leaves, so that step changes nothing.
pub fn login_location(head: &RequestHead) -> String {
    let mut target = head.route_path();
    let query = from_latin1(&head.query);
    if !query.is_empty() {
        target.push('?');
        target.push_str(&query);
    }
    format!("/login?next={}", quote_all(&target))
}

/// The detail of `too_many_attempts(wait)`: the wait in whole minutes, rounded up, at least 1.
pub fn too_many_attempts_detail(wait: i64) -> String {
    let minutes = (-(-wait).div_euclid(60)).max(1);
    format!("Забагато невдалих спроб входу. Спробуйте через {minutes} хв.")
}

// ---------- the session store ----------

/// What reading `admin_sessions.json` met: the class Python's `SessionStore._load` sees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionsError {
    pub class: &'static str,
    pub message: String,
}

impl SessionsError {
    fn new(class: &'static str, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
        }
    }

    /// Python lets these through `_load` (the app fails to start) instead of writing a new key.
    pub fn is_fatal(&self) -> bool {
        matches!(self.class, "OverflowError" | "RecursionError")
    }
}

impl std::fmt::Display for SessionsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

/// `SessionStore`: the signing key and the revoked nonces with their expiry. The door only reads
/// the file Python writes (`json.dumps(state, indent=1)`), never writes it.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionStore {
    pub key: Vec<u8>,
    /// Nonce -> expiry; values beyond `i64` saturate (only compared with the clock).
    pub revoked: HashMap<String, i64>,
}

impl std::fmt::Debug for SessionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionStore")
            .field("key", &"[REDACTED]")
            .field("revoked", &self.revoked)
            .finish()
    }
}

/// `base64.b64decode(value, validate=True)` of a JSON value: `binascii.a2b_base64(s,
/// strict_mode=True)` of CPython 3.13, with its `binascii.Error` texts.
fn b64decode(value: &PyValue) -> Result<Vec<u8>, SessionsError> {
    let PyValue::Str(text) = value else {
        return Err(SessionsError::new(
            "TypeError",
            format!(
                "argument should be a bytes-like object or ASCII string, not '{}'",
                value.type_name()
            ),
        ));
    };
    if !text.is_ascii() {
        return Err(SessionsError::new(
            "ValueError",
            "string argument should contain only ASCII characters",
        ));
    }
    let error = |message: &str| Err(SessionsError::new("Error", message));
    if text.starts_with('=') {
        return error("Leading padding not allowed");
    }
    let (mut out, mut quad, mut left, mut pads, mut padding) = (Vec::new(), 0u8, 0u8, 0, false);
    let bytes = text.as_bytes();
    for (i, &c) in bytes.iter().enumerate() {
        if c == b'=' {
            padding = true;
            if quad == 0 {
                return error("Excess padding not allowed");
            }
            pads += 1;
            if quad >= 2 && usize::from(quad) + pads >= 4 {
                if i + 1 < bytes.len() {
                    return error("Excess data after padding");
                }
                return Ok(out);
            }
            continue;
        }
        let digit = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return error("Only base64 data is allowed"),
        };
        if padding {
            return error("Discontinuous padding not allowed");
        }
        pads = 0;
        match quad {
            0 => left = digit,
            1 => {
                out.push((left << 2) | (digit >> 4));
                left = digit & 0x0f;
            }
            2 => {
                out.push((left << 4) | (digit >> 2));
                left = digit & 0x03;
            }
            _ => out.push((left << 6) | digit),
        }
        quad = (quad + 1) % 4;
    }
    match quad {
        0 => Ok(out),
        1 => error(&format!(
            "Invalid base64-encoded string: number of data characters ({}) cannot be 1 more \
             than a multiple of 4",
            out.len() / 3 * 4 + 1
        )),
        _ => error("Incorrect padding"),
    }
}

/// `Path.read_text(encoding="utf-8")` of the sessions file (universal newlines), with
/// CPython's `OSError` and `UnicodeDecodeError` classes and texts (as py-io writes them).
pub(crate) fn read_text(path: &Path) -> Result<String, SessionsError> {
    let bytes = std::fs::read(path).map_err(|e| {
        use std::io::ErrorKind;
        let (class, errno, text) = match e.kind() {
            ErrorKind::NotFound => ("FileNotFoundError", 2, "No such file or directory"),
            ErrorKind::PermissionDenied => ("PermissionError", 13, "Permission denied"),
            ErrorKind::IsADirectory => ("IsADirectoryError", 21, "Is a directory"),
            _ => ("OSError", 22, "Invalid argument"),
        };
        let shown = py_text::repr(&path.display().to_string());
        SessionsError::new(class, format!("[Errno {errno}] {text}: {shown}"))
    })?;
    let text = std::str::from_utf8(&bytes).map_err(|e| {
        let start = e.valid_up_to();
        let (end, reason) = match e.error_len() {
            None => (bytes.len(), "unexpected end of data"),
            Some(_) if matches!(bytes[start], 0x80..=0xC1 | 0xF5..=0xFF) => {
                (start + 1, "invalid start byte")
            }
            Some(n) => (start + n, "invalid continuation byte"),
        };
        let what = match end - start {
            1 => format!("byte 0x{:02x} in position {start}", bytes[start]),
            _ => format!("bytes in position {start}-{}", end - 1),
        };
        let message = format!("'utf-8' codec can't decode {what}: {reason}");
        SessionsError::new("UnicodeDecodeError", message)
    })?;
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// What `SessionStore._load` takes from the file's text: the key and the revocations in the
/// file's order, with their exact ints (`{str(nonce): int(expires)}`).
pub(crate) fn entries(text: &str) -> Result<(Vec<u8>, IndexMap<String, PyInt>), SessionsError> {
    let data = py_value::loads(text).map_err(|e| match e {
        DecodeError::Json(message) => SessionsError::new("JSONDecodeError", message),
        DecodeError::Other(error) => SessionsError::new(error.class, error.message),
    })?;
    let PyValue::Dict(data) = &data else {
        let message = match &data {
            PyValue::List(_) => "list indices must be integers or slices, not str".to_string(),
            PyValue::Str(_) => "string indices must be integers, not 'str'".to_string(),
            other => format!("'{}' object is not subscriptable", other.type_name()),
        };
        return Err(SessionsError::new("TypeError", message));
    };
    let key = b64decode(
        data.get("key")
            .ok_or_else(|| SessionsError::new("KeyError", "'key'"))?,
    )?;
    if key.len() < 32 {
        return Err(SessionsError::new("ValueError", "закороткий ключ"));
    }
    let mut revoked = IndexMap::new();
    match data.get("revoked") {
        None => {}
        Some(value) if !value.truthy() => {}
        Some(PyValue::Dict(items)) => {
            for (nonce, expires) in items {
                let expires = expires
                    .py_int()
                    .map_err(|e| SessionsError::new(e.class, e.message))?;
                revoked.insert(nonce.clone(), expires);
            }
        }
        Some(other) => {
            return Err(SessionsError::new(
                "AttributeError",
                format!("'{}' object has no attribute 'items'", other.type_name()),
            ));
        }
    }
    Ok((key, revoked))
}

impl SessionStore {
    /// A store with a new random key and nothing revoked (`SessionStore(None)`).
    pub fn random() -> Result<SessionStore, String> {
        let mut key = vec![0u8; 32];
        getrandom::fill(&mut key).map_err(|e| format!("OSError: {e}"))?;
        Ok(SessionStore {
            key,
            revoked: HashMap::new(),
        })
    }

    /// `SessionStore._load` of the file's text, then `_prune` at `now`.
    pub fn parse(text: &str, now: f64) -> Result<SessionStore, SessionsError> {
        let (key, entries) = entries(text)?;
        let revoked = entries
            .into_iter()
            .map(|(nonce, expires)| (nonce, expires.saturating_i64()))
            .collect();
        let mut store = SessionStore { key, revoked };
        store.prune(now);
        Ok(store)
    }

    /// `SessionStore(path)` read-only: `Path.read_text(encoding="utf-8")`, then [`parse`].
    /// A missing file is `FileNotFoundError` (Python then writes a new key).
    ///
    /// [`parse`]: SessionStore::parse
    pub fn read(path: &Path, now: f64) -> Result<SessionStore, SessionsError> {
        Self::parse(&read_text(path)?, now)
    }

    /// `_prune`: drops the revocations that expired at `now` (`expires <= now`).
    pub fn prune(&mut self, now: f64) -> bool {
        let before = self.revoked.len();
        self.revoked.retain(|_, expires| *expires as f64 > now);
        self.revoked.len() != before
    }
}

/// The read-only part of `resolve_password(settings)`.
#[derive(Clone, PartialEq, Eq)]
pub enum PasswordRead {
    /// From `POWER_ADMIN_PASSWORD` or the file.
    Password(String),
    /// No file, or a blank one: Python writes a new random password into it.
    Missing,
    /// Not UTF-8 or UTF-16, or unreadable: Python disables the login (`None`).
    Disabled,
}

impl std::fmt::Debug for PasswordRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Password(_) => f.debug_tuple("Password").field(&"[REDACTED]").finish(),
            Self::Missing => f.write_str("Missing"),
            Self::Disabled => f.write_str("Disabled"),
        }
    }
}

/// `resolve_password(settings)` without writing: the variable, else the stripped text of the
/// file (UTF-8 with or without a BOM, or UTF-16 with a BOM). A stored password shorter than
/// `MIN_ADMIN_PASSWORD_LENGTH` characters is `Err("ValueError: ...")`, as Python raises.
pub fn read_password(
    admin_password: &str,
    admin_password_file: &str,
) -> Result<PasswordRead, String> {
    if !admin_password.is_empty() {
        return Ok(PasswordRead::Password(admin_password.to_string()));
    }
    Ok(match password::stored(Path::new(admin_password_file)) {
        Ok(password::Stored::Missing) => PasswordRead::Missing,
        Ok(password::Stored::Text(text)) if text.is_empty() => PasswordRead::Missing,
        Ok(password::Stored::Text(text)) => {
            PasswordRead::Password(password::long_enough(text, admin_password_file)?)
        }
        Ok(password::Stored::Undecodable) | Err(_) => PasswordRead::Disabled,
    })
}

// ---------- authentication ----------

/// `Identity.method`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Method {
    Cookie,
    /// The admin password as a Bearer token.
    Bearer,
    /// `POWER_API_TOKEN`: read-only.
    Token,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Cookie => "cookie",
            Method::Bearer => "bearer",
            Method::Token => "token",
        }
    }
}

/// `Identity.bearer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BearerState {
    Ok,
    Bad,
    Locked,
}

impl BearerState {
    pub fn as_str(self) -> &'static str {
        match self {
            BearerState::Ok => "ok",
            BearerState::Bad => "bad",
            BearerState::Locked => "locked",
        }
    }
}

/// `Identity`: who sent the request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Identity {
    pub method: Option<Method>,
    pub bearer: Option<BearerState>,
    pub retry_after: Option<i64>,
}

/// The kind of a failure counter: the login form and Bearer tokens are counted apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Bearer,
    Login,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Bearer => "bearer",
            Kind::Login => "login",
        }
    }
}

/// One recorded failure (`record_failure`), with the log lines Python writes for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub kind: Kind,
    pub client: String,
    /// The bucket now holds `LOGIN_MAX_FAILURES` failures.
    pub locked: bool,
}

impl Failure {
    /// The DEBUG line of every failure.
    pub fn debug_message(&self) -> String {
        format!(
            "Невдала спроба входу ({}) з {}",
            self.kind.as_str(),
            self.client
        )
    }

    /// The WARNING line once the client is locked out (D5: logs-rs and shared-problems-rs).
    pub fn warning_message(&self) -> Option<String> {
        self.locked.then(|| {
            format!(
                "Спроби входу ({}) з {} заблоковано на {} хв після {} невдалих",
                self.kind.as_str(),
                self.client,
                LOGIN_WINDOW / 60,
                LOGIN_MAX_FAILURES
            )
        })
    }
}

type BucketKey = (Kind, String);

struct Failures {
    buckets: HashMap<BucketKey, VecDeque<f64>>,
    max_clients: usize,
}

impl Failures {
    /// `_recent`: drops the failures older than the window; an emptied bucket goes.
    fn recent(&mut self, key: &BucketKey, now: f64) -> Option<&VecDeque<f64>> {
        let bucket = self.buckets.get_mut(key)?;
        while bucket
            .front()
            .is_some_and(|&t| t <= now - LOGIN_WINDOW as f64)
        {
            bucket.pop_front();
        }
        if bucket.is_empty() {
            self.buckets.remove(key);
            return None;
        }
        self.buckets.get(key)
    }

    /// `_bucket`: the client's own bucket while there is room, else the shared `(kind, "*")`.
    fn bucket(&mut self, kind: Kind, client: &str, now: f64) -> BucketKey {
        let key = (kind, client.to_string());
        if self.buckets.contains_key(&key) || self.buckets.len() < self.max_clients {
            return key;
        }
        let keys: Vec<BucketKey> = self.buckets.keys().cloned().collect();
        for other in &keys {
            self.recent(other, now);
        }
        if self.buckets.len() < self.max_clients {
            key
        } else {
            (kind, "*".to_string())
        }
    }
}

/// A SHA-256 digest.
type Digest32 = [u8; 32];

/// The password and token digests `AdminAuth.__init__` keeps (an empty one is none), or its
/// `ValueError` when they are equal.
fn digests(
    password: Option<&str>,
    api_token: Option<&str>,
) -> Result<(Option<Digest32>, Option<Digest32>), String> {
    let password = password
        .filter(|p| !p.is_empty())
        .map(|p| digest(p.as_bytes()));
    let token = api_token
        .filter(|t| !t.is_empty())
        .map(|t| digest(t.as_bytes()));
    if let (Some(tok), Some(pw)) = (&token, &password)
        && compare_digest(tok, pw)
    {
        return Err(
            "ValueError: POWER_API_TOKEN має відрізнятися від пароля адміністратора".to_string(),
        );
    }
    Ok((password, token))
}

/// `AdminAuth`: checks the password and the API token, verifies sessions, and counts failures.
/// Shared between requests (`&self`; the failures sit behind a lock, as in Python).
pub struct AdminAuth {
    clock: Clock,
    password: Option<[u8; 32]>,
    token: Option<[u8; 32]>,
    /// The sessions file's key and the session signing key derived from it and the password.
    store_key: Option<Vec<u8>>,
    key: Option<[u8; 32]>,
    revoked: Mutex<HashMap<String, i64>>,
    /// The sessions this auth revoked itself ([`AdminAuth::revoke`]): kept over a [`reload`].
    ///
    /// [`reload`]: AdminAuth::reload
    own_revocations: Mutex<HashMap<String, i64>>,
    failures: Mutex<Failures>,
    /// `secrets` of `issue` and of the sessions file ([`AdminAuth::with_random`]).
    random: Random,
    /// The sessions file this auth writes ([`AdminAuth::open`]); `None` for the door's reader.
    file: Option<Mutex<SessionFile>>,
}

impl AdminAuth {
    /// `AdminAuth(password, api_token=..., sessions_file=...)` with the store already read
    /// (`None`: a random key in memory, as without a file). An empty password or token is none.
    pub fn new(
        password: Option<&str>,
        api_token: Option<&str>,
        sessions: Option<SessionStore>,
        clock: Clock,
    ) -> Result<AdminAuth, String> {
        let (password, token) = digests(password, api_token)?;
        let store = match (password, sessions) {
            (None, _) => None,
            (Some(_), Some(store)) => Some(store),
            (Some(_), None) => Some(SessionStore::random()?),
        };
        let key = match (&store, &password) {
            (Some(store), Some(password)) => Some(hmac_sha256(
                &store.key,
                &[b"power-admin-session-v1", password],
            )),
            _ => None,
        };
        Ok(AdminAuth {
            clock,
            password,
            token,
            store_key: store.as_ref().map(|s| s.key.clone()),
            key,
            revoked: Mutex::new(store.map(|s| s.revoked).unwrap_or_default()),
            own_revocations: Mutex::new(HashMap::new()),
            failures: Mutex::new(Failures {
                buckets: HashMap::new(),
                max_clients: LOGIN_MAX_CLIENTS,
            }),
            random: system_random(),
            file: None,
        })
    }

    /// `AdminAuth.from_settings(settings)` read-only: the password as [`read_password`] finds it
    /// and `admin_sessions.json` next to the password file. Python has already written both when
    /// the door reads them (ADR-025 start order).
    pub fn from_settings(
        settings: &config_rs::port::api::Settings,
        clock: Clock,
    ) -> Result<AdminAuth, String> {
        let password = match read_password(&settings.admin_password, &settings.admin_password_file)?
        {
            PasswordRead::Password(password) => Some(password),
            PasswordRead::Missing | PasswordRead::Disabled => None,
        };
        let token = py_text::strip(&settings.api_token);
        let sessions = match &password {
            None => None,
            Some(_) => {
                let path = Path::new(&settings.admin_password_file).with_file_name(SESSIONS_FILE);
                Some(SessionStore::read(&path, clock()).map_err(|e| e.to_string())?)
            }
        };
        AdminAuth::new(password.as_deref(), Some(token), sessions, clock)
    }

    /// `configured`: a password and so a session key exist.
    pub fn configured(&self) -> bool {
        self.key.is_some()
    }

    /// The key of the sessions file this auth signs with (`None` without a password).
    pub fn store_key(&self) -> Option<&[u8]> {
        self.store_key.as_deref()
    }

    /// Takes the revocations of a re-read sessions file when it holds the same key; returns
    /// whether it did. Python never re-reads the file: its logout rewrites it from memory, so a
    /// file with the same key holds Python's revocations, except those whose save failed.
    /// The sessions this auth revoked itself ([`AdminAuth::revoke`]) and that have not expired
    /// are kept: Python keeps them in memory although its file may lack them.
    pub fn reload(&self, store: SessionStore) -> bool {
        let same = self
            .store_key
            .as_deref()
            .is_some_and(|key| compare_digest(key, store.key.as_slice()));
        if same {
            let now = (self.clock)();
            let mut own = lock(&self.own_revocations);
            own.retain(|_, expires| *expires as f64 > now);
            let mut revoked = store.revoked;
            for (nonce, expires) in own.iter() {
                revoked.insert(nonce.clone(), *expires);
            }
            *lock(&self.revoked) = revoked;
        }
        same
    }

    /// `revoke(token)` (`AdminAuth.revoke`, `SessionStore.revoke`) in memory only: the session
    /// of a valid cookie is revoked, after the expired revocations are pruned; returns its
    /// (expiry, nonce), `None` (Python's `False`) for a cookie that is not a valid session.
    /// The door calls it when the original has answered a logout, so a revocation the original
    /// could not save to its file is known all the same. It never writes the file.
    pub fn revoke(&self, token: Option<&str>) -> Option<(i64, String)> {
        let (expires, nonce) = self.session(token)?;
        let now = (self.clock)();
        let mut revoked = lock(&self.revoked);
        revoked.retain(|_, at| *at as f64 > now);
        revoked.insert(nonce.clone(), expires);
        drop(revoked);
        let mut own = lock(&self.own_revocations);
        own.retain(|_, at| *at as f64 > now);
        own.insert(nonce.clone(), expires);
        Some((expires, nonce))
    }

    /// The revoked nonces now known.
    pub fn revoked(&self) -> Vec<String> {
        let mut nonces: Vec<String> = lock(&self.revoked).keys().cloned().collect();
        nonces.sort();
        nonces
    }

    /// `_sign(payload)`: URL-safe base64 of the HMAC, without padding. `None` without a key.
    pub fn sign(&self, payload: &str) -> Option<String> {
        let key = self.key?;
        let mac = hmac_sha256(&key, &[payload.as_bytes()]);
        Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac))
    }

    /// `session(token)`: (expiry, nonce) of a valid session cookie.
    pub fn session(&self, token: Option<&str>) -> Option<(i64, String)> {
        let token = token.filter(|t| !t.is_empty())?;
        self.key?;
        let parts: Vec<&str> = token.split('.').collect();
        let [stamp, nonce, signature] = parts.as_slice() else {
            return None;
        };
        if stamp.is_empty() || stamp.len() > 12 || !stamp.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let payload = format!("{stamp}.{nonce}");
        if !payload.is_ascii() {
            return None;
        }
        let expected = self.sign(&payload)?;
        if !compare_digest(expected.as_bytes(), signature.as_bytes()) {
            return None;
        }
        // At most 12 digits: fits, and is exact as a float.
        let expires: i64 = stamp.parse().ok()?;
        let now = (self.clock)();
        let at = expires as f64;
        if !(now < at && at <= now + SESSION_TTL as f64 + 60.0)
            || lock(&self.revoked).contains_key(*nonce)
        {
            return None;
        }
        Some((expires, nonce.to_string()))
    }

    /// `_match(value)`: the Bearer value (latin-1 text of the header bytes) against the password
    /// and the token.
    pub fn match_bearer(&self, value: &str) -> Option<Method> {
        let given = digest(&latin1_replace(value));
        if self.password.is_some_and(|p| compare_digest(&given, &p)) {
            return Some(Method::Bearer);
        }
        if self.token.is_some_and(|t| compare_digest(&given, &t)) {
            return Some(Method::Token);
        }
        None
    }

    /// `retry_after(kind, client)`: seconds until the client may try again; `None` when free.
    pub fn retry_after(&self, kind: Kind, client: &str) -> Option<i64> {
        let mut failures = lock(&self.failures);
        let now = (self.clock)();
        let key = failures.bucket(kind, client, now);
        let bucket = failures.recent(&key, now)?;
        if bucket.len() < LOGIN_MAX_FAILURES {
            return None;
        }
        let wait = (bucket[0] + LOGIN_WINDOW as f64 - now).ceil();
        Some((wait as i64).max(1))
    }

    /// `record_failure(kind, client)`; the caller logs [`Failure::debug_message`] and
    /// [`Failure::warning_message`] as Python does after it.
    pub fn record_failure(&self, kind: Kind, client: &str) -> Failure {
        let mut failures = lock(&self.failures);
        let now = (self.clock)();
        let key = failures.bucket(kind, client, now);
        let bucket = failures.buckets.entry(key).or_default();
        bucket.push_back(now);
        if bucket.len() > LOGIN_MAX_FAILURES {
            bucket.pop_front();
        }
        Failure {
            kind,
            client: client.to_string(),
            locked: bucket.len() >= LOGIN_MAX_FAILURES,
        }
    }

    /// `reset_failures(kind, client)`.
    pub fn reset_failures(&self, kind: Kind, client: &str) {
        lock(&self.failures)
            .buckets
            .remove(&(kind, client.to_string()));
    }

    /// `len(self._failures)`.
    pub fn failure_buckets(&self) -> usize {
        lock(&self.failures).buckets.len()
    }

    /// `LOGIN_MAX_CLIENTS` for this auth (tests lower it, as tests/test_admin.py patches it).
    pub fn set_max_clients(&self, max_clients: usize) {
        lock(&self.failures).max_clients = max_clients;
    }

    /// `identify(request)`: the session cookie, else a Bearer value checked against the
    /// password and the token. A wrong Bearer is a failure; while the client is locked out no
    /// Bearer is checked.
    pub fn identify(&self, head: &RequestHead) -> (Identity, Option<Failure>) {
        if self.session(head.cookie(COOKIE_NAME).as_deref()).is_some() {
            return (
                Identity {
                    method: Some(Method::Cookie),
                    ..Identity::default()
                },
                None,
            );
        }
        let Some(value) = bearer_token(&head.header("authorization").unwrap_or_default()) else {
            return (Identity::default(), None);
        };
        let client = client_key(head.client.as_deref());
        if let Some(wait) = self.retry_after(Kind::Bearer, &client) {
            let identity = Identity {
                method: None,
                bearer: Some(BearerState::Locked),
                retry_after: Some(wait),
            };
            return (identity, None);
        }
        if let Some(method) = self.match_bearer(&value) {
            return (
                Identity {
                    method: Some(method),
                    bearer: Some(BearerState::Ok),
                    retry_after: None,
                },
                None,
            );
        }
        let failure = self.record_failure(Kind::Bearer, &client);
        (
            Identity {
                method: None,
                bearer: Some(BearerState::Bad),
                retry_after: None,
            },
            Some(failure),
        )
    }
}

// ---------- the gate ----------

/// A refusal of `AdminGate` and the response Starlette builds for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Denial {
    /// `login_redirect`: 303 to this location.
    Redirect(String),
    /// `too_many_attempts(wait)`: 429.
    TooManyAttempts(i64),
    /// `unauthorized()`: 401.
    Unauthorized,
    /// 403 `TOKEN_READ_ONLY`.
    TokenReadOnly,
    /// 403 `CROSS_SITE`.
    CrossSite,
}

impl Denial {
    /// The response before `SecurityHeaders` and uvicorn's `date` (the edge's finish step).
    pub fn response(&self) -> Response {
        let built = match self {
            Denial::Redirect(location) => {
                response(303, Vec::new(), &[("Cache-Control", "no-store")], None).map(
                    |mut answer| {
                        answer.headers.set("location", location.as_bytes());
                        answer
                    },
                )
            }
            Denial::TooManyAttempts(wait) => json_detail(
                429,
                &too_many_attempts_detail(*wait),
                &[
                    ("Retry-After", &wait.to_string()),
                    ("Cache-Control", "no-store"),
                ],
            ),
            Denial::Unauthorized => json_detail(
                401,
                AUTH_REQUIRED,
                &[
                    ("WWW-Authenticate", ADMIN_REALM),
                    ("Cache-Control", "no-store"),
                ],
            ),
            Denial::TokenReadOnly => {
                json_detail(403, TOKEN_READ_ONLY, &[("Cache-Control", "no-store")])
            }
            Denial::CrossSite => json_detail(403, CROSS_SITE, &[("Cache-Control", "no-store")]),
        };
        // INFALLIBLE: every header here is ASCII; a location is percent-encoded ASCII.
        built.expect("the gate's headers are ASCII")
    }
}

/// What `AdminGate` does with a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// The client or integration prefix: passed untouched.
    Bypass,
    /// A public path: passed without `identify`.
    Public,
    /// An optional path (`/api/v1/sources`): passed with `state.admin` set (maybe `None`).
    Optional(Option<Method>),
    /// A private path the identity may open: passed with `state.admin` set and
    /// [`private_headers`] applied to the response head.
    Admitted(Method),
    /// Answered by the gate.
    Deny(Denial),
}

/// The decision and the failure `identify` recorded on the way (to be logged).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gated {
    pub decision: Decision,
    pub failure: Option<Failure>,
}

/// `AdminGate`'s arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateConfig {
    pub public: HashSet<String>,
    pub public_prefixes: Vec<String>,
    pub public_post: HashSet<String>,
    pub optional: HashSet<String>,
    pub pages: HashSet<String>,
    pub auth_callbacks: HashSet<String>,
    pub client_prefix: Option<String>,
    pub integration_prefixes: Vec<String>,
}

fn set_of(names: &str) -> HashSet<String> {
    names.split_whitespace().map(str::to_string).collect()
}

impl GateConfig {
    /// The arguments `app/main.py` passes (`PUBLIC_PATHS`, `ADMIN_PAGES`, `add_middleware(AdminGate,
    /// ...)`); the recorded `config` step compares them with main.py.
    pub fn app() -> GateConfig {
        GateConfig {
            public: set_of(
                "/ /index.html /public.js /common.js /theme.js /styles.css /login /login.html /login.js \
                 /login.css /telegram /telegram.html /telegram.js /telegram.css /health /api/v1/today \
                 /api/v1/schedule /api/v1/groups /api/v1/messages /api/admin/session",
            ),
            public_prefixes: vec!["/icons/".to_string()],
            public_post: set_of("/api/admin/login /api/admin/logout"),
            optional: set_of("/api/v1/sources"),
            pages: set_of(
                "/admin /admin.html /client /client.html /kd /kd.html /yasno /yasno.html /users \
                 /users.html /mcp-admin /mcp-admin.html /docs /redoc",
            ),
            auth_callbacks: set_of("/api/yasno/auth/callback"),
            client_prefix: Some("/api/client/".to_string()),
            integration_prefixes: vec![
                "/api/integrations/v1/".to_string(),
                "/api/integrations/v2/".to_string(),
            ],
        }
    }

    /// `AdminGate.__call__` up to the inner app: what happens to `head`.
    pub fn decide(&self, auth: &AdminAuth, head: &RequestHead) -> Gated {
        let path = head.route_path();
        let method = head.method.as_str();
        let bypass = self
            .client_prefix
            .as_deref()
            .is_some_and(|p| !p.is_empty() && path.starts_with(p))
            || self
                .integration_prefixes
                .iter()
                .any(|p| path.starts_with(p.as_str()));
        let done = |decision| Gated {
            decision,
            failure: None,
        };
        if bypass {
            return done(Decision::Bypass);
        }
        let read = is_read(method);
        let public = read
            && (self.public.contains(&path)
                || self
                    .public_prefixes
                    .iter()
                    .any(|p| path.starts_with(p.as_str())));
        if public || (method == "POST" && self.public_post.contains(&path)) {
            if method == "POST"
                && path == "/api/admin/login"
                && let Some(wait) =
                    auth.retry_after(Kind::Login, &client_key(head.client.as_deref()))
            {
                return done(Decision::Deny(Denial::TooManyAttempts(wait)));
            }
            return done(Decision::Public);
        }
        let (identity, failure) = auth.identify(head);
        let decision = if read && self.optional.contains(&path) {
            match identity.bearer {
                Some(BearerState::Locked) => {
                    Decision::Deny(Denial::TooManyAttempts(identity.retry_after.unwrap_or(1)))
                }
                Some(BearerState::Bad) => Decision::Deny(Denial::Unauthorized),
                _ => Decision::Optional(identity.method),
            }
        } else {
            match self.deny(head, &path, &identity) {
                Some(denial) => Decision::Deny(denial),
                // `_deny` refuses every request without a method.
                None => Decision::Admitted(identity.method.unwrap_or(Method::Cookie)),
            }
        };
        Gated { decision, failure }
    }

    /// `AdminGate._deny`.
    fn deny(&self, head: &RequestHead, path: &str, identity: &Identity) -> Option<Denial> {
        let read = is_read(&head.method);
        let page = read && self.pages.contains(path);
        if identity.method.is_none() || (page && identity.method == Some(Method::Token)) {
            if page || (read && is_navigation(head)) {
                return Some(Denial::Redirect(login_location(head)));
            }
            if identity.bearer == Some(BearerState::Locked) {
                return Some(Denial::TooManyAttempts(identity.retry_after.unwrap_or(1)));
            }
            return Some(Denial::Unauthorized);
        }
        if identity.method == Some(Method::Token) && !token_allows(&head.method, path) {
            return Some(Denial::TokenReadOnly);
        }
        let callback =
            head.method == "GET" && self.auth_callbacks.contains(path) && is_navigation(head);
        if identity.method == Some(Method::Cookie) && !page && !callback && is_cross_site(head) {
            return Some(Denial::CrossSite);
        }
        None
    }
}

/// `private_send` of an admitted request: `PRIVATE_HEADERS` set in place, then an event stream's
/// `cache-control` widened with `no-cache, no-transform`.
pub fn private_headers(headers: &mut RawHeaders) {
    for (name, value) in PRIVATE_HEADERS {
        headers.set(name, value);
    }
    let content_type = headers
        .get("content-type")
        .map(from_latin1)
        .unwrap_or_default();
    let media = content_type.split(';').next().unwrap_or_default();
    if py_case::lower(py_text::strip(media)) == "text/event-stream" {
        headers.set(
            "Cache-Control",
            format!("{NO_STORE}, no-cache, no-transform"),
        );
    }
}
