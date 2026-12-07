//! The Rust API of `proxy_import.py`: proxy-list parsing and the HTTPS download.
//!
//! `parse_proxy_list` is the bridged export. [`fetch_proxy_list`] cannot cross the bindings (an
//! async network call): it runs over http-client-rs's TLS context and proxy-rs's
//! `DirectTransport` with a pinned network backend, and is proved by tests/api.rs against the
//! original, as are its steps ([`download_url`], [`public_ip`], [`literal_address`],
//! [`check_addresses`], [`check_response_head`], [`append_chunk`], [`decode_body`]).
//! Host names follow CPython (`ipaddress`, the `idna` codec, `str.isspace`), through `py-net`.

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use http_client_rs::port::api::{VerifyArg, prepare_ssl_context_on, verify_of};
use proxy_rs::port::api::{
    BoxFuture, Conn, DirectTransport, NetworkBackend, ProxyError, Request, TcpBackend, Timeouts,
    Transport, Url, Verify, latin1,
};
use py_net::ipaddress::{self, IpAddress, Ipv6};
use py_net::{idna, text, urlsplit};

pub const MAX_PROXY_LIST_BYTES: usize = 256 * 1024;
pub const MAX_PROXY_IMPORT_ENTRIES: usize = 1000;
pub const DOWNLOAD_TIMEOUT_SECONDS: f64 = 15.0;
/// httpcore's connect, read, write and pool timeouts of the download.
pub const DOWNLOAD_STEP_TIMEOUT_SECONDS: f64 = 5.0;
/// At most this many resolved addresses (`_resolve_public_addresses`).
pub const MAX_RESOLVED_ADDRESSES: usize = 32;
/// The request headers of the download, in the original's order.
pub const DOWNLOAD_HEADERS: [(&str, &str); 3] = [
    ("Accept", "text/plain"),
    ("Accept-Encoding", "identity"),
    ("User-Agent", "DtekData-ProxyImport/1.0"),
];

/// `ProxyImportError`: a fixed, public-facing message that never includes a proxy or URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ProxyImportError(pub &'static str);

impl fmt::Display for ProxyImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ProxyImportError {}

pub const UNSUPPORTED_PROTOCOL: ProxyImportError =
    ProxyImportError("Непідтримуваний протокол проксі");
pub const BAD_HOST: ProxyImportError = ProxyImportError("Некоректний хост проксі");
pub const IPV6_NEEDS_BRACKETS: ProxyImportError =
    ProxyImportError("IPv6-адреса має бути у квадратних дужках");
pub const BAD_CREDENTIALS: ProxyImportError = ProxyImportError("Некоректні облікові дані проксі");
pub const EXPECTED_ENDPOINT: ProxyImportError =
    ProxyImportError("Очікується хост:порт або хост:порт:логін:пароль");
pub const BAD_PORT: ProxyImportError = ProxyImportError("Порт проксі має бути від 1 до 65535");
pub const BAD_FORMAT: ProxyImportError = ProxyImportError("Некоректний формат адреси проксі");
pub const BAD_AUTH_ENCODING: ProxyImportError =
    ProxyImportError("Некоректне кодування облікових даних");
pub const BAD_CHARACTERS: ProxyImportError =
    ProxyImportError("Адреса проксі містить недопустимі символи");
pub const AMBIGUOUS: ProxyImportError =
    ProxyImportError("Неоднозначний формат проксі; закодуйте спеціальні символи в URL");
pub const LIST_TOO_LARGE: ProxyImportError = ProxyImportError("Список проксі перевищує 256 КіБ");
pub const TOO_MANY_PROXIES: ProxyImportError =
    ProxyImportError("Список містить понад 1000 унікальних проксі");
pub const BAD_DOWNLOAD_URL: ProxyImportError =
    ProxyImportError("Некоректне HTTPS-посилання на список проксі");
pub const NOT_PUBLIC: ProxyImportError =
    ProxyImportError("Посилання має вести на публічний HTTPS-сервер");
/// `_PinnedBackend.connect_tcp` asked for another host than the checked one.
pub const UNEXPECTED_HOST: ProxyImportError =
    ProxyImportError("Не вдалося завантажити список проксі");
/// No checked address accepted the connection.
pub const CONNECT_FAILED: ProxyImportError =
    ProxyImportError("Не вдалося підключитися до сервера списку проксі");
pub const REDIRECT_REFUSED: ProxyImportError =
    ProxyImportError("Перенаправлення посилання на список проксі не підтримується");
pub const NOT_A_LIST: ProxyImportError = ProxyImportError("Сервер не повернув список проксі");
pub const COMPRESSED: ProxyImportError =
    ProxyImportError("Стиснений список проксі не підтримується");
/// Any network, TLS, HTTP, timeout or decoding error of the download.
pub const DOWNLOAD_FAILED: ProxyImportError =
    ProxyImportError("Не вдалося завантажити текстовий список проксі");

/// The proxy protocol after normalization (`_PROTOCOLS` values).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProxyProtocol {
    Http,
    Socks5h,
    Socks4,
    Auto,
}

impl ProxyProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Socks5h => "socks5h",
            Self::Socks4 => "socks4",
            Self::Auto => "auto",
        }
    }
}

/// `_protocol(value)`: `value.strip().lower()` must be a known name.
pub fn protocol(value: &str) -> Result<ProxyProtocol, ProxyImportError> {
    Ok(match text::strip(value).to_lowercase().as_str() {
        "http" | "https" => ProxyProtocol::Http,
        "socks5" | "socks5h" => ProxyProtocol::Socks5h,
        "socks4" | "socks4a" => ProxyProtocol::Socks4,
        "auto" => ProxyProtocol::Auto,
        _ => return Err(UNSUPPORTED_PROTOCOL),
    })
}

fn is_control(c: char) -> bool {
    c < ' ' || c == '\x7f'
}

/// `_host(value)`: an IP address in its compressed form, or a lowercase IDNA name.
pub fn host(value: &str) -> Result<String, ProxyImportError> {
    if value.is_empty()
        || value
            .chars()
            .any(|c| text::isspace(c) || "/\\@%?#".contains(c) || is_control(c))
    {
        return Err(BAD_HOST);
    }
    let bracketed = value.starts_with('[') && value.ends_with(']');
    let inner = if bracketed {
        &value[1..value.len() - 1]
    } else {
        value
    };
    match ipaddress::ip_address(inner) {
        Ok(address) => match (&address, bracketed) {
            (IpAddress::V6(_), false) => Err(IPV6_NEEDS_BRACKETS),
            (IpAddress::V4(_), true) => Err(BAD_HOST),
            _ => Ok(address.to_string()),
        },
        Err(_) => {
            if bracketed || inner.contains(':') || inner.split('.').all(text::str_isdecimal) {
                return Err(BAD_HOST);
            }
            let name = idna::encode(inner.trim_end_matches('.'))
                .map_err(|_| BAD_HOST)?
                .to_ascii_lowercase();
            if name.is_empty() || name.len() > 253 || !name.split('.').all(dns_label) {
                return Err(BAD_HOST);
            }
            Ok(name)
        }
    }
}

/// `_LABEL.fullmatch(label)`: `[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?`.
fn dns_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    (1..=63).contains(&bytes.len())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && bytes[0] != b'-'
        && bytes[bytes.len() - 1] != b'-'
}

/// A proxy login.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &"[redacted]")
            .field("password", &"[redacted]")
            .finish()
    }
}

/// `_credentials(username, password)`.
pub fn credentials(username: String, password: String) -> Result<Credentials, ProxyImportError> {
    if username.is_empty()
        || username.chars().count() > 1024
        || password.chars().count() > 4096
        || username.chars().chain(password.chars()).any(is_control)
    {
        return Err(BAD_CREDENTIALS);
    }
    Ok(Credentials { username, password })
}

/// One parsed line: the dict `_line` returns, plus `_line` once it is accepted.
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyCandidate {
    pub host: String,
    pub port: u16,
    pub protocol: ProxyProtocol,
    pub credentials: Option<Credentials>,
    /// 1-based line number in the list (`_line`).
    pub line: usize,
}

impl fmt::Debug for ProxyCandidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyCandidate")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("protocol", &self.protocol)
            .field(
                "credentials",
                &self.credentials.as_ref().map(|_| "[redacted]"),
            )
            .field("line", &self.line)
            .finish()
    }
}

/// `_ENDPOINT.fullmatch(value)`: `(\[[^\]]+\]|[^:]+):([0-9]+)(.*)\Z`, as (host, port, rest).
fn endpoint_match(value: &str) -> Option<(&str, &str, &str)> {
    let tail = |host_end: usize| -> Option<(&str, &str, &str)> {
        let after = value[host_end..].strip_prefix(':')?;
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        let rest = &after[digits..];
        // `.` does not match a newline; `\Z` then fails for this alternative.
        (digits > 0 && !rest.contains('\n')).then(|| (&value[..host_end], &after[..digits], rest))
    };
    let bracketed = value
        .strip_prefix('[')
        .and_then(|inner| inner.find(']'))
        .filter(|&close| close > 0)
        .and_then(|close| tail(close + 2));
    bracketed.or_else(|| {
        let host_end = value.find(':').unwrap_or(value.len());
        (host_end > 0).then(|| tail(host_end)).flatten()
    })
}

/// `_endpoint(value, protocol, allow_auth_suffix=...)`.
fn endpoint(
    value: &str,
    protocol: ProxyProtocol,
    allow_auth_suffix: bool,
) -> Result<ProxyCandidate, ProxyImportError> {
    let (host_part, raw_port, rest) = endpoint_match(value).ok_or(EXPECTED_ENDPOINT)?;
    let port = match raw_port.parse::<u32>() {
        Ok(port @ 1..=65535) if raw_port.len() <= 5 => port as u16,
        _ => return Err(BAD_PORT),
    };
    let mut candidate = ProxyCandidate {
        host: host(host_part)?,
        port,
        protocol,
        credentials: None,
        line: 0,
    };
    if !rest.is_empty() {
        let auth = rest
            .strip_prefix(':')
            .filter(|auth| allow_auth_suffix && auth.contains(':'))
            .ok_or(BAD_FORMAT)?;
        let (username, password) = auth.split_once(':').ok_or(BAD_FORMAT)?;
        candidate.credentials = Some(credentials(username.to_string(), password.to_string())?);
    }
    Ok(candidate)
}

/// `_unquote_auth(value)`: every `%` must start `%XX`; `unquote(..., errors="strict")`
/// decodes each run of ASCII characters as UTF-8 on its own.
fn unquote_auth(value: &str) -> Result<String, ProxyImportError> {
    let bytes = value.as_bytes();
    let well_formed = bytes.iter().enumerate().all(|(i, &b)| {
        b != b'%'
            || (bytes.get(i + 1).is_some_and(u8::is_ascii_hexdigit)
                && bytes.get(i + 2).is_some_and(u8::is_ascii_hexdigit))
    });
    if !well_formed {
        return Err(BAD_AUTH_ENCODING);
    }
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while !rest.is_empty() {
        let ascii = rest.bytes().take_while(u8::is_ascii).count();
        if ascii == 0 {
            let other = rest.find(|c: char| c.is_ascii()).unwrap_or(rest.len());
            out.push_str(&rest[..other]);
            rest = &rest[other..];
            continue;
        }
        let run = &rest.as_bytes()[..ascii];
        let mut decoded = Vec::with_capacity(run.len());
        let mut i = 0;
        while i < run.len() {
            if run[i] == b'%' {
                let hex = std::str::from_utf8(&run[i + 1..i + 3]).unwrap_or("");
                decoded.push(u8::from_str_radix(hex, 16).map_err(|_| BAD_AUTH_ENCODING)?);
                i += 3;
            } else {
                decoded.push(run[i]);
                i += 1;
            }
        }
        out.push_str(std::str::from_utf8(&decoded).map_err(|_| BAD_AUTH_ENCODING)?);
        rest = &rest[ascii..];
    }
    Ok(out)
}

/// `_line(value, default_protocol)`: both grammars are tried; two different results are
/// ambiguous, and with none the last error wins.
fn line(value: &str, default_protocol: ProxyProtocol) -> Result<ProxyCandidate, ProxyImportError> {
    if value.chars().any(is_control) {
        return Err(BAD_CHARACTERS);
    }
    let mut value = value;
    let mut protocol = default_protocol;
    // ^[A-Za-z][A-Za-z0-9+.-]*://
    let scheme_len = value
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || b"+.-".contains(b))
        .count();
    if value
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        && value[scheme_len..].starts_with("://")
    {
        protocol = self::protocol(&value[..scheme_len])?;
        value = &value[scheme_len + 3..];
    }
    let mut possibilities = Vec::new();
    let mut last_error = None;
    match endpoint(value, protocol, true) {
        Ok(candidate) => possibilities.push(candidate),
        Err(error) => last_error = Some(error),
    }
    if let Some((auth, endpoint_text)) = value.rsplit_once('@') {
        let userinfo = endpoint(endpoint_text, protocol, false).and_then(|mut candidate| {
            let (username, password) = auth.split_once(':').unwrap_or((auth, ""));
            candidate.credentials = Some(credentials(
                unquote_auth(username)?,
                unquote_auth(password)?,
            )?);
            Ok(candidate)
        });
        match userinfo {
            Ok(candidate) => possibilities.push(candidate),
            Err(error) => last_error = Some(error),
        }
    }
    if possibilities.len() > 1 && possibilities[0] != possibilities[1] {
        return Err(AMBIGUOUS);
    }
    match possibilities.into_iter().next() {
        Some(candidate) => Ok(candidate),
        // INFALLIBLE: the first grammar either succeeds or records an error.
        None => Err(last_error.unwrap_or(EXPECTED_ENDPOINT)),
    }
}

/// A line that did not parse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineError {
    pub line: usize,
    pub error: ProxyImportError,
}

/// What `parse_proxy_list` returns.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProxyList {
    /// Unique entries, first occurrence first.
    pub candidates: Vec<ProxyCandidate>,
    pub errors: Vec<LineError>,
    /// Exact repeats of an earlier entry.
    pub duplicates: usize,
}

impl ProxyList {
    /// `invalid`: the number of line errors.
    pub fn invalid(&self) -> usize {
        self.errors.len()
    }
}

/// `parse_proxy_list(text, protocol)`: per-line errors are collected; the list size, the
/// default protocol and more than 1000 unique entries reject the whole import.
pub fn parse_proxy_list(text: &str, protocol: &str) -> Result<ProxyList, ProxyImportError> {
    let default_protocol = self::protocol(protocol)?;
    // A Rust string is valid UTF-8, so CPython's encoding failure cannot occur, and its
    // character count never exceeds its byte count.
    if text.len() > MAX_PROXY_LIST_BYTES {
        return Err(LIST_TOO_LARGE);
    }
    let mut list = ProxyList::default();
    let mut seen = HashSet::new();
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    for (number, raw) in body.split('\n').enumerate().map(|(i, raw)| (i + 1, raw)) {
        let value = text::strip(raw.strip_suffix('\r').unwrap_or(raw));
        if value.is_empty() || value.starts_with('#') {
            continue;
        }
        let mut candidate = match line(value, default_protocol) {
            Ok(candidate) => candidate,
            Err(error) => {
                list.errors.push(LineError {
                    line: number,
                    error,
                });
                continue;
            }
        };
        let identity = (
            candidate.host.clone(),
            candidate.port,
            candidate.protocol,
            candidate.credentials.clone(),
        );
        if !seen.insert(identity) {
            list.duplicates += 1;
            continue;
        }
        candidate.line = number;
        list.candidates.push(candidate);
        if list.candidates.len() > MAX_PROXY_IMPORT_ENTRIES {
            return Err(TOO_MANY_PROXIES);
        }
    }
    Ok(list)
}

/// The checked download target of `_download_url`.
#[derive(Clone, PartialEq, Eq)]
pub struct DownloadUrl {
    /// `https://<host>[:port]<path>[?query]`; may hold a provider token, never log it.
    pub url: String,
    pub host: String,
    pub port: u16,
}

impl fmt::Debug for DownloadUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DownloadUrl")
            .field("url", &"[redacted]")
            .field("host", &self.host)
            .field("port", &self.port)
            .finish()
    }
}

/// `_download_url(value)`: only `https://`, no userinfo, no fragment, a valid host, and an
/// ASCII path and query (httpcore would refuse them only after the DNS lookup).
pub fn download_url(value: &str) -> Result<DownloadUrl, ProxyImportError> {
    if value.is_empty()
        || value.chars().count() > 8192
        || value
            .chars()
            .any(|c| text::isspace(c) || is_control(c) || c == '\\')
    {
        return Err(BAD_DOWNLOAD_URL);
    }
    let parsed = urlsplit::urlsplit(value).map_err(|_| BAD_DOWNLOAD_URL)?;
    let hostname = parsed.hostname().unwrap_or_default();
    if parsed.scheme.to_lowercase() != "https"
        || hostname.is_empty()
        || parsed.username().is_some()
        || parsed.password().is_some()
        || !parsed.fragment.is_empty()
    {
        return Err(BAD_DOWNLOAD_URL);
    }
    let bracketed = if hostname.contains(':') {
        format!("[{hostname}]")
    } else {
        hostname
    };
    let host = self::host(&bracketed).map_err(|_| BAD_DOWNLOAD_URL)?;
    let port = match parsed.port() {
        Ok(None) => 443,
        Ok(Some(port)) if port >= 1 => port,
        _ => return Err(BAD_DOWNLOAD_URL),
    };
    let mut authority = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    if port != 443 {
        authority.push_str(&format!(":{port}"));
    }
    let path = if parsed.path.is_empty() {
        "/"
    } else {
        &parsed.path
    };
    let url = urlsplit::urlunsplit("https", &authority, path, &parsed.query, "");
    if !url.is_ascii() {
        return Err(BAD_DOWNLOAD_URL);
    }
    Ok(DownloadUrl { url, host, port })
}

/// `_public_ip(value)`: globally routable unicast, also for the IPv4 address inside an
/// IPv4-mapped, 6to4 or Teredo address.
pub fn public_ip(value: &str) -> bool {
    let Ok(address) = ipaddress::ip_address(value) else {
        return false;
    };
    if !address.is_global() || address.is_multicast() || address.is_unspecified() {
        return false;
    }
    if let IpAddress::V6(v6) = &address {
        let public = |v4: ipaddress::Ipv4| public_ip(&v4.to_string());
        if v6.ipv4_mapped().is_some_and(|v4| !public(v4))
            || v6.sixtofour().is_some_and(|v4| !public(v4))
            || v6
                .teredo()
                .is_some_and(|(server, client)| !(public(server) && public(client)))
        {
            return false;
        }
    }
    true
}

/// `_resolve_public_addresses`, first step: a host that is an IP address is used as is
/// (`str(ip_address(host))`), anything else is resolved.
pub fn literal_address(host: &str) -> Option<String> {
    ipaddress::ip_address(host).ok().map(|a| a.to_string())
}

/// `_resolve_public_addresses`, last step: the resolved addresses without repeats, in
/// order; all of them must be public, and at most 32.
pub fn check_addresses(
    addresses: impl IntoIterator<Item = String>,
) -> Result<Vec<String>, ProxyImportError> {
    let mut unique: Vec<String> = Vec::new();
    for address in addresses {
        if !unique.contains(&address) {
            unique.push(address);
        }
    }
    if unique.is_empty()
        || unique.len() > MAX_RESOLVED_ADDRESSES
        || !unique.iter().all(|a| public_ip(a))
    {
        return Err(NOT_PUBLIC);
    }
    Ok(unique)
}

/// The status and header checks of `fetch_proxy_list` before the body is read: no redirect,
/// status 200, no content coding, a `content-length` that is digits and at most 256 KiB.
/// `headers` are raw (name, value) pairs; for a repeated name the last one counts.
pub fn check_response_head(
    status: u16,
    headers: &[(Vec<u8>, Vec<u8>)],
) -> Result<(), ProxyImportError> {
    if (300..400).contains(&status) {
        return Err(REDIRECT_REFUSED);
    }
    if status != 200 {
        return Err(NOT_A_LIST);
    }
    let header = |name: &[u8]| {
        headers
            .iter()
            .rev()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_slice())
    };
    let encoding = header(b"content-encoding").unwrap_or(b"identity");
    let encoding = bytes_strip(encoding).to_ascii_lowercase();
    if !encoding.is_empty() && encoding != b"identity" {
        return Err(COMPRESSED);
    }
    if let Some(length) = header(b"content-length") {
        let digits = !length.is_empty() && length.iter().all(u8::is_ascii_digit);
        let significant = length.iter().skip_while(|&&b| b == b'0').count();
        let too_big = significant > 7
            || std::str::from_utf8(length)
                .ok()
                .and_then(|l| l.parse::<usize>().ok())
                .is_some_and(|l| l > MAX_PROXY_LIST_BYTES);
        if !digits || too_big {
            return Err(LIST_TOO_LARGE);
        }
    }
    Ok(())
}

/// `bytes.strip()`: ASCII whitespace, vertical tab included (unlike `trim_ascii`).
fn bytes_strip(mut value: &[u8]) -> &[u8] {
    let space = |b: &u8| b" \t\n\r\x0b\x0c".contains(b);
    while let [first, rest @ ..] = value
        && space(first)
    {
        value = rest;
    }
    while let [rest @ .., last] = value
        && space(last)
    {
        value = rest;
    }
    value
}

/// Adds one body chunk; the body may not grow over 256 KiB, whatever `content-length` said.
pub fn append_chunk(content: &mut Vec<u8>, chunk: &[u8]) -> Result<(), ProxyImportError> {
    if content.len() + chunk.len() > MAX_PROXY_LIST_BYTES {
        return Err(LIST_TOO_LARGE);
    }
    content.extend_from_slice(chunk);
    Ok(())
}

/// `content.decode("utf-8-sig", errors="strict")`.
pub fn decode_body(content: &[u8]) -> Result<String, ProxyImportError> {
    let content = content.strip_prefix(b"\xef\xbb\xbf").unwrap_or(content);
    String::from_utf8(content.to_vec()).map_err(|_| DOWNLOAD_FAILED)
}

/// `socket.getaddrinfo(host, port, AF_UNSPEC, SOCK_STREAM, IPPROTO_TCP)`: the addresses as text.
pub type Resolve =
    Arc<dyn Fn(String, u16) -> BoxFuture<'static, Result<Vec<String>, ()>> + Send + Sync>;

/// Where `fetch_proxy_list` resolves names and connects: the only two network hooks. The
/// defaults go through the outbound guard (`net-guard`, ADR-033 D18): `resolve` is its
/// `getaddrinfo` and proxy-rs's `TcpBackend` connects through it.
#[derive(Clone)]
pub struct Network {
    pub resolve: Resolve,
    /// `AnyIOBackend()`, which `_PinnedBackend` connects through.
    pub backend: Arc<dyn NetworkBackend>,
    /// `None`: `create_ssl_context(verify=True, cert=None, trust_env=False)` per download.
    pub verify: Option<Verify>,
    /// Where that context's certificate files are read (`spawn_blocking` by default; rust/app's
    /// core mode passes its tracked pool, routes plan 3.8).
    pub blocking: blocking_pool::BlockingPool,
}

impl Default for Network {
    /// The process's resolver and TCP connections.
    fn default() -> Self {
        let resolve: Resolve = Arc::new(|host, port| {
            Box::pin(async move {
                let found = net_guard::getaddrinfo(&host, port).await;
                let found = found.map_err(drop)?;
                Ok(found.into_iter().map(|a| address_text(a.ip())).collect())
            })
        });
        let backend = Arc::new(TcpBackend);
        Network {
            resolve,
            backend,
            verify: None,
            blocking: Default::default(),
        }
    }
}

/// An address as CPython writes it.
fn address_text(ip: std::net::IpAddr) -> String {
    match ip {
        std::net::IpAddr::V4(v4) => ipaddress::Ipv4(u32::from(v4)).to_string(),
        std::net::IpAddr::V6(v6) => Ipv6 {
            ip: u128::from(v6),
            scope_id: None,
        }
        .to_string(),
    }
}

/// `fetch_proxy_list(url)`: the body of a bounded public HTTPS response, within 15 s.
pub async fn fetch_proxy_list(url: &str, network: &Network) -> Result<String, ProxyImportError> {
    let limit = Duration::from_secs_f64(DOWNLOAD_TIMEOUT_SECONDS);
    let fetched = tokio::time::timeout(limit, fetch(url, network)).await;
    fetched.unwrap_or(Err(DOWNLOAD_FAILED))
}

async fn fetch(value: &str, network: &Network) -> Result<String, ProxyImportError> {
    let DownloadUrl { url, host, port } = download_url(value)?;
    let addresses = match literal_address(&host) {
        Some(address) => vec![address],
        None => (network.resolve)(host.clone(), port)
            .await
            .map_err(|()| DOWNLOAD_FAILED)?,
    };
    let addresses = check_addresses(addresses)?;
    let verify = match &network.verify {
        Some(verify) => verify.clone(),
        None => {
            let env = py_ssl::process_env();
            let pool = &network.blocking;
            let context =
                prepare_ssl_context_on(pool, VerifyArg::Bool(true), None, false, env).await;
            verify_of(&context.map_err(|_| DOWNLOAD_FAILED)?)
        }
    };
    // httpcore's `URL(url)` (ASCII, as `download_url` checked): `urlparse` drops the `;params`
    // of the last path segment.
    let rest = &url[url[8..].find('/').map_or(url.len(), |at| at + 8)..];
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let last = path.rfind('/').unwrap_or(0);
    let path = path[last..].find(';').map_or(path, |at| &path[..last + at]);
    let host_header = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let authority = if port == 443 {
        host_header
    } else {
        format!("{host_header}:{port}")
    };
    let mut headers = vec![("Host".to_string(), authority)];
    headers.extend(DOWNLOAD_HEADERS.map(|(k, v)| (k.to_string(), v.to_string())));
    let url = Url {
        scheme: "https".into(),
        userinfo: String::new(),
        host: host.clone(),
        port: (port != 443).then_some(i64::from(port)),
        path: path.into(),
        query: (!query.is_empty()).then(|| query.into()),
        fragment: None,
    };
    let step = Some(DOWNLOAD_STEP_TIMEOUT_SECONDS);
    let timeout = Timeouts {
        connect: step,
        read: step,
        write: step,
        pool: step,
    };
    let request = Request {
        method: "GET".into(),
        url,
        headers,
        body: Vec::new(),
        timeout,
    };
    let backend = Arc::clone(&network.backend);
    let pinned = Arc::new(Pinned {
        host,
        addresses,
        backend,
    });
    let transport = DirectTransport::with_backend(verify, pinned);
    let (response, mut body) = transport.handle_stream(request).await.map_err(failed)?;
    let raw: Vec<_> = (response.headers.iter())
        .map(|(k, v)| (latin1(k), latin1(v)))
        .collect();
    check_response_head(response.status, &raw)?;
    let mut content = Vec::new();
    while let Some(chunk) = body.next().await.map_err(failed)? {
        append_chunk(&mut content, &chunk)?;
    }
    decode_body(&content)
}

/// The `ProxyImportError` of a transport error: the pinned backend's own, else
/// [`DOWNLOAD_FAILED`].
fn failed(error: ProxyError) -> ProxyImportError {
    [UNEXPECTED_HOST, CONNECT_FAILED]
        .into_iter()
        .find(|e| error.class == "ProxyImportError" && error.message == e.0)
        .unwrap_or(DOWNLOAD_FAILED)
}

/// `_PinnedBackend`: connects only to the checked addresses, in order; TLS keeps the host name.
struct Pinned {
    host: String,
    addresses: Vec<String>,
    backend: Arc<dyn NetworkBackend>,
}

impl NetworkBackend for Pinned {
    fn connect_tcp<'a>(
        &'a self,
        host: &'a str,
        port: u16,
        timeout: Option<f64>,
    ) -> BoxFuture<'a, Result<Conn, ProxyError>> {
        let own = |e: ProxyImportError| ProxyError::new("ProxyImportError", e.0);
        Box::pin(async move {
            if host != self.host {
                return Err(own(UNEXPECTED_HOST));
            }
            for address in &self.addresses {
                if let Ok(conn) = self.backend.connect_tcp(address, port, timeout).await {
                    return Ok(conn);
                }
            }
            Err(own(CONNECT_FAILED))
        })
    }
}
