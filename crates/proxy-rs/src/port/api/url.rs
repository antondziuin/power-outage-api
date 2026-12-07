//! `httpx.URL` (httpx 0.28 `_urlparse`): RFC 3986 parsing with httpx's normalisation and
//! percent-encoding, `urljoin` for redirects, and the parts the transports use.

use super::error::ProxyError;

const UNRESERVED: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
const SUB_DELIMS: &str = "!$&'()*+,;=";

fn safe_set(excluded: &[u8]) -> impl Fn(char) -> bool + '_ {
    move |c| (' '..='~').contains(&c) && !excluded.contains(&(c as u8))
}
const QUERY_EXCLUDED: &[u8] = b" \"#<>";
const FRAG_EXCLUDED: &[u8] = b" \"<>`";
const PATH_EXCLUDED: &[u8] = b" \"#<>?`{}";
const USERINFO_EXCLUDED: &[u8] = b" \"#<>?`{}/;=@[\\]^|";

fn invalid(message: impl Into<String>) -> ProxyError {
    ProxyError::new("InvalidURL", message)
}

/// `percent_encoded`: every character outside the safe set as `%XX` of its UTF-8 bytes.
fn percent_encoded(text: &str, safe: &dyn Fn(char) -> bool) -> String {
    let keep = |c: char| UNRESERVED.contains(c) || safe(c);
    if text.chars().all(keep) {
        return text.to_string();
    }
    let mut out = String::new();
    for c in text.chars() {
        if keep(c) {
            out.push(c);
        } else {
            for b in c.to_string().bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

/// `quote(string, safe)`: [`percent_encoded`] between the `%XX` sequences already there.
fn quote(text: &str, safe: &dyn Fn(char) -> bool) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut start, mut i) = (String::new(), 0, 0);
    while i < bytes.len() {
        if bytes[i] == b'%'
            && bytes.get(i + 1).is_some_and(u8::is_ascii_hexdigit)
            && bytes.get(i + 2).is_some_and(u8::is_ascii_hexdigit)
        {
            out.push_str(&percent_encoded(&text[start..i], safe));
            out.push_str(&text[i..i + 3]);
            i += 3;
            start = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&percent_encoded(&text[start..], safe));
    out
}

/// A parsed `httpx.URL`: every part normalised as httpx stores it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Url {
    pub scheme: String,
    pub userinfo: String,
    /// IDNA-encoded, lower-case; an IPv6 address without brackets.
    pub host: String,
    /// `None` for the scheme's default port.
    pub port: Option<i64>,
    pub path: String,
    pub query: Option<String>,
    pub fragment: Option<String>,
}

fn non_printable(text: &str) -> Option<(char, usize)> {
    text.chars()
        .enumerate()
        .find(|(_, c)| c.is_ascii() && !(' '..='~').contains(c))
        .map(|(i, c)| (c, i))
}

fn encode_host(host: &str) -> Result<String, ProxyError> {
    if host.is_empty() {
        return Ok(String::new());
    }
    let dotted = host.split('.').count() == 4
        && host
            .split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    if dotted {
        return match py_net::ipaddress::Ipv4::parse(host) {
            Ok(_) => Ok(host.to_string()),
            Err(_) => Err(invalid(format!(
                "Invalid IPv4 address: {}",
                py_text::repr(host)
            ))),
        };
    }
    if host.starts_with('[') && host.ends_with(']') && host.len() >= 2 {
        return match py_net::ipaddress::Ipv6::parse(&host[1..host.len() - 1]) {
            Ok(_) => Ok(host[1..host.len() - 1].to_string()),
            Err(_) => Err(invalid(format!(
                "Invalid IPv6 address: {}",
                py_text::repr(host)
            ))),
        };
    }
    if host.is_ascii() {
        let safe = |c: char| SUB_DELIMS.contains(c) || "\"`{}%|\\".contains(c);
        return Ok(quote(&host.to_ascii_lowercase(), &safe));
    }
    // httpx uses the `idna` package (IDNA 2008, UTS 46 off): close to Python's codec for the
    // hosts the providers use; differences are listed in the README.
    py_net::idna::encode(&py_case::lower(host))
        .map_err(|_| invalid(format!("Invalid IDNA hostname: {}", py_text::repr(host))))
}

fn default_port(scheme: &str) -> Option<i64> {
    match scheme {
        "ftp" => Some(21),
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    }
}

/// `normalize_path`: drop `.` and `..` segments.
fn normalize_path(path: &str) -> String {
    if !path.contains('.') || !path.split('/').any(|s| s == "." || s == "..") {
        return path.to_string();
    }
    let mut out: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "." => {}
            ".." => {
                if !(out.is_empty() || out == [""]) {
                    out.pop();
                }
            }
            _ => out.push(segment),
        }
    }
    out.join("/")
}

impl Url {
    /// `httpx.URL(text)`.
    pub fn parse(url: &str) -> Result<Url, ProxyError> {
        if url.chars().count() > 65536 {
            return Err(invalid("URL too long"));
        }
        if let Some((c, at)) = non_printable(url) {
            return Err(invalid(format!(
                "Invalid non-printable ASCII character in URL, {} at position {at}.",
                py_text::repr(&c.to_string())
            )));
        }
        // URL_REGEX: scheme, //authority, path, ?query, #fragment.
        let mut rest = url;
        let mut scheme = "";
        if let Some(colon) = rest.find(':') {
            let candidate = &rest[..colon];
            let valid = candidate
                .chars()
                .next()
                .is_none_or(|c| c.is_ascii_alphabetic())
                && candidate
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c));
            let before_delims = !candidate.contains(['/', '?', '#']);
            if valid && before_delims {
                scheme = candidate;
                rest = &rest[colon + 1..];
            }
        }
        let mut authority = "";
        if let Some(after) = rest.strip_prefix("//") {
            let end = after.find(['/', '?', '#']).unwrap_or(after.len());
            authority = &after[..end];
            rest = &after[end..];
        }
        let (rest, fragment) = match rest.split_once('#') {
            Some((r, f)) => (r, Some(f)),
            None => (rest, None),
        };
        let (path, query) = match rest.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (rest, None),
        };
        // AUTHORITY_REGEX: userinfo@, host ([...] or no ':'/'@'), :port.
        let (userinfo, hostport) = match authority.rfind('@') {
            Some(at) => (&authority[..at], &authority[at + 1..]),
            None => ("", authority),
        };
        let (host, port) = if hostport.starts_with('[') {
            match hostport.rfind(']') {
                Some(end) => {
                    let tail = &hostport[end + 1..];
                    (&hostport[..=end], tail.strip_prefix(':').unwrap_or(tail))
                }
                None => split_port(hostport),
            }
        } else {
            split_port(hostport)
        };
        let raw_scheme = scheme;
        let scheme = scheme.to_ascii_lowercase();
        let userinfo = quote(userinfo, &safe_set(USERINFO_EXCLUDED));
        let host = encode_host(host)?;
        let port = if port.is_empty() {
            None
        } else {
            let n = py_text::parse_int(port)
                .map_err(|_| invalid(format!("Invalid port: {}", py_text::repr(port))))?;
            let n = n.saturating_i64();
            (default_port(raw_scheme) != Some(n)).then_some(n)
        };
        let has_scheme = !scheme.is_empty();
        let has_authority = !userinfo.is_empty() || !host.is_empty() || port.is_some();
        if has_authority && !path.is_empty() && !path.starts_with('/') {
            return Err(invalid(
                "For absolute URLs, path must be empty or begin with '/'",
            ));
        }
        if !has_scheme && !has_authority {
            if path.starts_with("//") {
                return Err(invalid(
                    "Relative URLs cannot have a path starting with '//'",
                ));
            }
            if path.starts_with(':') {
                return Err(invalid(
                    "Relative URLs cannot have a path starting with ':'",
                ));
            }
        }
        let path = if has_scheme || has_authority {
            normalize_path(path)
        } else {
            path.to_string()
        };
        Ok(Url {
            scheme,
            userinfo,
            host,
            port,
            path: quote(&path, &safe_set(PATH_EXCLUDED)),
            query: query.map(|q| quote(q, &safe_set(QUERY_EXCLUDED))),
            fragment: fragment.map(|f| quote(f, &safe_set(FRAG_EXCLUDED))),
        })
    }

    fn host_part(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }

    /// `url.netloc`: host and a non-default port.
    pub fn netloc(&self) -> String {
        match self.port {
            Some(port) => format!("{}:{port}", self.host_part()),
            None => self.host_part(),
        }
    }

    /// `url.raw_path`: the request target (path, `/` when empty, and the query).
    pub fn raw_path(&self) -> String {
        let path = if self.path.is_empty() {
            "/"
        } else {
            &self.path
        };
        match &self.query {
            Some(q) => format!("{path}?{q}"),
            None => path.to_string(),
        }
    }

    /// The port a connection uses (the scheme's default when the URL names none).
    pub fn port_or_default(&self) -> Option<i64> {
        self.port.or_else(|| default_port(&self.scheme))
    }

    /// `url.is_absolute_url`.
    pub fn is_absolute(&self) -> bool {
        !self.scheme.is_empty() && !self.host.is_empty()
    }

    /// `url.join(other)`: `urljoin(str(self), str(other))`, parsed again.
    pub fn join(&self, other: &Url) -> Result<Url, ProxyError> {
        Url::parse(&urljoin(&self.to_string(), &other.to_string()))
    }
}

fn split_port(hostport: &str) -> (&str, &str) {
    match hostport.find(':') {
        Some(at) => (&hostport[..at], &hostport[at + 1..]),
        None => (hostport, ""),
    }
}

impl std::fmt::Display for Url {
    /// `str(url)`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if !self.scheme.is_empty() {
            write!(f, "{}:", self.scheme)?;
        }
        let mut authority = String::new();
        if !self.userinfo.is_empty() {
            authority.push_str(&self.userinfo);
            authority.push('@');
        }
        authority.push_str(&self.netloc());
        if !authority.is_empty() {
            write!(f, "//{authority}")?;
        }
        f.write_str(&self.path)?;
        if let Some(q) = &self.query {
            write!(f, "?{q}")?;
        }
        if let Some(fr) = &self.fragment {
            write!(f, "#{fr}")?;
        }
        Ok(())
    }
}

/// `urllib.parse.urlparse(url, scheme)` (CPython 3.13) without its `ValueError` checks:
/// `[scheme, netloc, path, params, query, fragment]`. As `urlsplit` does, leading C0 controls
/// and spaces are stripped, tab, CR and LF removed and the scheme lower-cased; `;params` are
/// split off the last path segment for the schemes in `uses_params`.
fn urlparse(url: &str, default_scheme: &str) -> [String; 6] {
    let url: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|&c| !matches!(c as u32, 9 | 10 | 13))
        .collect();
    let mut rest = url.as_str();
    let mut scheme = default_scheme.to_string();
    if let Some(colon) = rest.find(':')
        && colon > 0
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest[..colon]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    {
        scheme = rest[..colon].to_ascii_lowercase();
        rest = &rest[colon + 1..];
    }
    let mut netloc = "";
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = &after[..end];
        rest = &after[end..];
    }
    let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let (mut path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let mut params = "";
    if USES_PARAMS.contains(&scheme.as_str()) {
        // `_splitparams`: the first `;` after the last `/`.
        let from = path.rfind('/').unwrap_or(0);
        if let Some(i) = path[from..].find(';') {
            (path, params) = (&path[..from + i], &path[from + i + 1..]);
        }
    }
    [&scheme, netloc, path, params, query, fragment].map(|part| part.to_string())
}

/// `urllib.parse.urlunparse` (CPython 3.13).
fn urlunparse(
    scheme: &str,
    netloc: &str,
    path: &str,
    params: &str,
    query: &str,
    fragment: &str,
) -> String {
    let path = if params.is_empty() {
        path.to_string()
    } else {
        format!("{path};{params}")
    };
    let mut url = path;
    if !netloc.is_empty() {
        if !url.is_empty() && !url.starts_with('/') {
            url.insert(0, '/');
        }
        url = format!("//{netloc}{url}");
    } else if url.starts_with("//")
        || (!scheme.is_empty()
            && (url.is_empty() || url.starts_with('/'))
            && USES_NETLOC.contains(&scheme))
    {
        url = format!("//{url}");
    }
    if !scheme.is_empty() {
        url = format!("{scheme}:{url}");
    }
    if !query.is_empty() {
        url = format!("{url}?{query}");
    }
    if !fragment.is_empty() {
        url = format!("{url}#{fragment}");
    }
    url
}

#[rustfmt::skip]
const USES_RELATIVE: [&str; 20] = ["", "ftp", "http", "gopher", "nntp", "imap", "wais", "file", "https", "shttp",
    "mms", "prospero", "rtsp", "rtsps", "rtspu", "sftp", "svn", "svn+ssh", "ws", "wss"];
#[rustfmt::skip]
const USES_NETLOC: [&str; 27] = ["", "ftp", "http", "gopher", "nntp", "telnet", "imap", "wais", "file", "mms",
    "https", "shttp", "snews", "prospero", "rtsp", "rtsps", "rtspu", "rsync", "svn", "svn+ssh", "sftp", "nfs",
    "git", "git+ssh", "ws", "wss", "itms-services"];
#[rustfmt::skip]
const USES_PARAMS: [&str; 16] = ["", "ftp", "hdl", "prospero", "http", "imap", "https", "shttp", "rtsp", "rtsps",
    "rtspu", "sip", "sips", "mms", "sftp", "tel"];

/// `urllib.parse.urljoin(base, url)` (CPython 3.13). The `ValueError`s its `urlsplit` raises
/// (brackets, NFKC netlocs) are not checked here: a caller that needs them runs
/// `py_net::urlsplit::urlsplit` on `url` (the cleaned text it splits is the same).
pub fn urljoin(base: &str, url: &str) -> String {
    if base.is_empty() {
        return url.to_string();
    }
    if url.is_empty() {
        return base.to_string();
    }
    let [bscheme, bnetloc, bpath, bparams, bquery, _] = urlparse(base, "");
    let [scheme, mut netloc, path, params, query, fragment] = urlparse(url, &bscheme);
    if scheme != bscheme || !USES_RELATIVE.contains(&scheme.as_str()) {
        return url.to_string();
    }
    if USES_NETLOC.contains(&scheme.as_str()) {
        if !netloc.is_empty() {
            return urlunparse(&scheme, &netloc, &path, &params, &query, &fragment);
        }
        netloc = bnetloc;
    }
    if path.is_empty() && params.is_empty() {
        let query = if query.is_empty() { bquery } else { query };
        return urlunparse(&scheme, &netloc, &bpath, &bparams, &query, &fragment);
    }
    let mut base_parts: Vec<&str> = bpath.split('/').collect();
    if base_parts.last() != Some(&"") {
        base_parts.pop();
    }
    let segments: Vec<&str> = if path.starts_with('/') {
        path.split('/').collect()
    } else {
        let mut all = base_parts;
        all.extend(path.split('/'));
        if all.len() > 2 {
            let last = all.len() - 1;
            let middle: Vec<&str> = all[1..last]
                .iter()
                .copied()
                .filter(|s| !s.is_empty())
                .collect();
            let (first, tail) = (all[0], all[last]);
            all = std::iter::once(first)
                .chain(middle)
                .chain(std::iter::once(tail))
                .collect();
        }
        all
    };
    let mut resolved: Vec<&str> = Vec::new();
    for seg in &segments {
        match *seg {
            ".." => {
                resolved.pop();
            }
            "." => {}
            s => resolved.push(s),
        }
    }
    if matches!(segments.last(), Some(&".") | Some(&"..")) {
        resolved.push("");
    }
    let joined = resolved.join("/");
    let path = if joined.is_empty() { "/" } else { &joined };
    urlunparse(&scheme, &netloc, path, &params, &query, &fragment)
}
