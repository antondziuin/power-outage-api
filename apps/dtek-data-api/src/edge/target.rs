//! What uvicorn's httptools protocol makes of a request line: the parser of the deployed venv
//! (`requirements.lock.txt`: uvicorn 0.42.0, httptools 0.9.0) and, since httptools is installed
//! there too, of the harness. The admin gate decides on this, so that it screens every request
//! the original's middleware sees, with the path and query that middleware reads, and leaves to
//! the original every request uvicorn answers itself (`400 Invalid HTTP request received.`).
//!
//! `HttpToolsProtocol.on_headers_complete` (`uvicorn/protocols/http/httptools_impl.py`):
//!
//! ```python
//! parsed_url = httptools.parse_url(self.url)
//! raw_path = parsed_url.path
//! path = raw_path.decode("ascii")
//! if "%" in path:
//!     path = urllib.parse.unquote(path)
//! self.scope["path"] = full_path
//! self.scope["query_string"] = parsed_url.query or b""
//! ```
//!
//! An exception there (a URL `parse_url` refuses, no path, a byte above 0x7F) ends the request
//! with uvicorn's 400, as does a method llhttp does not know or a CONNECT target llhttp refuses
//! (it reads one from its authority state, `llhttp_connect_target`). `parse_url` is
//! `http_parser_parse_url` of http-parser 2.9 (vendored by httptools, `is_connect` 0), ported
//! here state for state with the character classes httptools shows (those of
//! `HTTP_PARSER_STRICT`) and httptools' limit of 65535 bytes. The fragment is
//! dropped (h11 keeps it in the path or query), an absolute-form target routes its path, and the
//! asterisk form is the path `*`.
//!
//! Proved against the original's code: `make_fixtures.py` runs uvicorn's `HttpToolsProtocol` on
//! every method of llhttp and on a sweep of targets (`fixtures/request_target.json`).

use starlette_compat::uvicorn::decode_path;

/// The request methods llhttp 9 accepts in an HTTP/1.x request line (`METHODS_HTTP`), exactly
/// as written: a method in lower case, an RTSP method, `PRI` or any other token is uvicorn's
/// 400 under httptools.
pub const METHODS: [&str; 35] = [
    "DELETE",
    "GET",
    "HEAD",
    "POST",
    "PUT",
    "CONNECT",
    "OPTIONS",
    "TRACE",
    "COPY",
    "LOCK",
    "MKCOL",
    "MOVE",
    "PROPFIND",
    "PROPPATCH",
    "SEARCH",
    "UNLOCK",
    "BIND",
    "REBIND",
    "UNBIND",
    "ACL",
    "REPORT",
    "MKACTIVITY",
    "CHECKOUT",
    "MERGE",
    "M-SEARCH",
    "NOTIFY",
    "SUBSCRIBE",
    "UNSUBSCRIBE",
    "PATCH",
    "PURGE",
    "MKCALENDAR",
    "LINK",
    "UNLINK",
    "SOURCE",
    "QUERY",
];

/// httptools' `MAX_URL_LENGTH`: http-parser keeps offsets as `uint16_t`.
const MAX_URL_LENGTH: usize = (1 << 16) - 1;

/// `scope["path"]` and `scope["query_string"]` of a request the application sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// Percent-decoded (`urllib.parse.unquote`), without the query and the fragment.
    pub path: String,
    /// Raw, without `?` and the fragment.
    pub query: Vec<u8>,
}

/// The scope uvicorn under httptools gives the application for `method` and `target` (the
/// request line as the door's proxy writes it); `None` where uvicorn answers 400 itself and
/// the application never runs.
pub fn scope(method: &str, target: &[u8]) -> Option<Scope> {
    if !METHODS.contains(&method) {
        return None;
    }
    if method == "CONNECT" && !llhttp_connect_target(target) {
        return None;
    }
    let url = parse_url(target)?;
    // `parsed_url.path` is None (an AttributeError) without a path; `.decode("ascii")`.
    let raw_path = url.path.filter(|path| path.is_ascii())?;
    Some(Scope {
        path: decode_path(raw_path)?,
        query: url.query.unwrap_or_default().to_vec(),
    })
}

/// llhttp's own check of a CONNECT target, made before `parse_url` sees it: llhttp enters
/// the URL of a CONNECT request in its authority state (`url_server`), so up to the first `/`
/// or `?` only user-info characters, `[`, `]` and single `@` pass, where another method's
/// target starts with `/`, `*` or a scheme. `CONNECT *x` passes both checks (path `*x`);
/// `CONNECT *\` and `CONNECT *#f` fail here and get uvicorn's 400.
fn llhttp_connect_target(target: &[u8]) -> bool {
    let mut state = State::ServerStart;
    for &c in target {
        state = next(state, c);
        if state == State::Dead {
            return false;
        }
    }
    true
}

/// The fields of `http_parser_url` that the mapping reads.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Url<'a> {
    pub path: Option<&'a [u8]>,
    pub query: Option<&'a [u8]>,
}

/// The states of `parse_url_char` (http_parser.c) that a URL passes through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Dead,
    SpacesBeforeUrl,
    Schema,
    SchemaSlash,
    SchemaSlashSlash,
    ServerStart,
    Server,
    ServerWithAt,
    Path,
    QueryStart,
    Query,
    FragmentStart,
    Fragment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Schema,
    Host,
    Path,
    Query,
    Fragment,
}

fn is_mark(c: u8) -> bool {
    matches!(
        c,
        b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
    )
}

fn is_userinfo_char(c: u8) -> bool {
    c.is_ascii_alphanumeric()
        || is_mark(c)
        || matches!(c, b'%' | b';' | b':' | b'&' | b'=' | b'+' | b'$' | b',')
}

/// `IS_URL_CHAR` as httptools behaves (`HTTP_PARSER_STRICT`): `normal_url_char`, printable
/// ASCII but `#` and `?`. No tab, form feed or byte above 0x7F, also not in the query or the
/// fragment.
fn is_url_char(c: u8) -> bool {
    matches!(c, 0x21..=0x7e) && c != b'#' && c != b'?'
}

/// `IS_HOST_CHAR` as httptools behaves (`HTTP_PARSER_STRICT`): no `_`.
fn is_host_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-')
}

/// `parse_url_char`.
fn next(state: State, c: u8) -> State {
    if matches!(c, b' ' | b'\r' | b'\n') {
        return State::Dead;
    }
    match state {
        State::SpacesBeforeUrl if c == b'/' || c == b'*' => State::Path,
        State::SpacesBeforeUrl if c.is_ascii_alphabetic() => State::Schema,
        State::Schema if c.is_ascii_alphabetic() => State::Schema,
        State::Schema if c == b':' => State::SchemaSlash,
        State::SchemaSlash if c == b'/' => State::SchemaSlashSlash,
        State::SchemaSlashSlash if c == b'/' => State::ServerStart,
        State::ServerWithAt if c == b'@' => State::Dead,
        State::ServerWithAt | State::ServerStart | State::Server => match c {
            b'/' => State::Path,
            b'?' => State::QueryStart,
            b'@' => State::ServerWithAt,
            b'[' | b']' => State::Server,
            _ if is_userinfo_char(c) => State::Server,
            _ => State::Dead,
        },
        State::Path => match c {
            _ if is_url_char(c) => State::Path,
            b'?' => State::QueryStart,
            b'#' => State::FragmentStart,
            _ => State::Dead,
        },
        State::QueryStart | State::Query => match c {
            _ if is_url_char(c) => State::Query,
            b'?' => State::Query,
            b'#' => State::FragmentStart,
            _ => State::Dead,
        },
        State::FragmentStart => match c {
            _ if is_url_char(c) => State::Fragment,
            b'?' => State::Fragment,
            b'#' => State::FragmentStart,
            _ => State::Dead,
        },
        State::Fragment => match c {
            _ if is_url_char(c) || c == b'?' || c == b'#' => State::Fragment,
            _ => State::Dead,
        },
        _ => State::Dead,
    }
}

/// `http_parser_parse_url(buf, buflen, 0, u)` as httptools' `parse_url` calls it; `None` where
/// it returns non-zero (httptools raises `HttpParserInvalidURLError`).
pub fn parse_url(url: &[u8]) -> Option<Url<'_>> {
    if url.is_empty() || url.len() > MAX_URL_LENGTH {
        return None;
    }
    // (start, end) of each field; a field that comes again starts again, as in C.
    let mut fields: [Option<(usize, usize)>; 5] = [None; 5];
    let mut state = State::SpacesBeforeUrl;
    let mut previous = None;
    let mut found_at = false;
    for (at, &c) in url.iter().enumerate() {
        state = next(state, c);
        let field = match state {
            State::Dead => return None,
            State::SchemaSlash
            | State::SchemaSlashSlash
            | State::ServerStart
            | State::QueryStart
            | State::FragmentStart => continue,
            State::Schema => Field::Schema,
            State::ServerWithAt => {
                found_at = true;
                Field::Host
            }
            State::Server => Field::Host,
            State::Path => Field::Path,
            State::Query => Field::Query,
            State::Fragment => Field::Fragment,
            State::SpacesBeforeUrl => return None,
        };
        let slot = &mut fields[field as usize];
        if previous == Some(field) {
            if let Some((_, end)) = slot {
                *end = at + 1;
            }
            continue;
        }
        *slot = Some((at, at + 1));
        previous = Some(field);
    }
    let get = |field: Field| fields[field as usize].map(|(start, end)| &url[start..end]);
    // A schema needs a host (`http:///x` fails).
    if get(Field::Schema).is_some() && get(Field::Host).is_none() {
        return None;
    }
    if let Some(host) = get(Field::Host) {
        parse_host(host, found_at)?;
    }
    Some(Url {
        path: get(Field::Path),
        query: get(Field::Query),
    })
}

/// The states of `http_parse_host_char`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Authority {
    Dead,
    UserinfoStart,
    Userinfo,
    HostStart,
    V6Start,
    Host,
    V6,
    V6End,
    V6ZoneStart,
    V6Zone,
    PortStart,
    Port,
}

/// `http_parse_host_char`.
fn host_next(state: Authority, c: u8) -> Authority {
    match state {
        Authority::Userinfo | Authority::UserinfoStart => match c {
            b'@' => Authority::HostStart,
            _ if is_userinfo_char(c) => Authority::Userinfo,
            _ => Authority::Dead,
        },
        Authority::HostStart => match c {
            b'[' => Authority::V6Start,
            _ if is_host_char(c) => Authority::Host,
            _ => Authority::Dead,
        },
        Authority::Host | Authority::V6End => match c {
            _ if state == Authority::Host && is_host_char(c) => Authority::Host,
            b':' => Authority::PortStart,
            _ => Authority::Dead,
        },
        Authority::V6 | Authority::V6Start => match c {
            b']' if state == Authority::V6 => Authority::V6End,
            _ if c.is_ascii_hexdigit() || c == b':' || c == b'.' => Authority::V6,
            b'%' if state == Authority::V6 => Authority::V6ZoneStart,
            _ => Authority::Dead,
        },
        Authority::V6Zone | Authority::V6ZoneStart => match c {
            b']' if state == Authority::V6Zone => Authority::V6End,
            _ if c.is_ascii_alphanumeric() || matches!(c, b'%' | b'.' | b'-' | b'_' | b'~') => {
                Authority::V6Zone
            }
            _ => Authority::Dead,
        },
        Authority::Port | Authority::PortStart if c.is_ascii_digit() => Authority::Port,
        _ => Authority::Dead,
    }
}

/// `http_parse_host` and the port check of `http_parser_parse_url`: `None` where either fails.
fn parse_host(host: &[u8], found_at: bool) -> Option<()> {
    let mut state = if found_at {
        Authority::UserinfoStart
    } else {
        Authority::HostStart
    };
    let mut port: Option<u32> = None;
    for &c in host {
        let next = host_next(state, c);
        if next == Authority::Dead {
            return None;
        }
        if next == Authority::Port {
            // `v > 0xffff` fails as soon as it is reached.
            let value = port.unwrap_or(0) * 10 + u32::from(c - b'0');
            if value > 0xffff {
                return None;
            }
            port = Some(value);
        }
        state = next;
    }
    match state {
        Authority::HostStart
        | Authority::V6Start
        | Authority::V6
        | Authority::V6ZoneStart
        | Authority::V6Zone
        | Authority::PortStart
        | Authority::Userinfo
        | Authority::UserinfoStart => None,
        _ => Some(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `make_fixtures.py` ran uvicorn's `HttpToolsProtocol` on each request line.
    #[test]
    fn scopes_are_uvicorn_s_under_httptools() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/request_target.json")).expect("JSON");
        let cases = fixture.as_array().expect("a list");
        assert!(cases.len() > 1500, "{}", cases.len());
        let latin1 = |value: &serde_json::Value| -> Vec<u8> {
            value
                .as_str()
                .expect("a string")
                .chars()
                .map(|c| u8::try_from(u32::from(c)).expect("latin-1"))
                .collect()
        };
        let mut failures = Vec::new();
        for case in cases {
            let method = case["method"].as_str().expect("method");
            let target = latin1(&case["target"]);
            let expected = case.get("path").map(|path| Scope {
                path: path.as_str().expect("path").to_string(),
                query: latin1(&case["query"]),
            });
            let got = scope(method, &target);
            if got != expected {
                failures.push(format!("{case}: {got:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn the_forms_the_door_forwards() {
        let path = |method: &str, target: &str| scope(method, target.as_bytes()).map(|s| s.path);
        assert_eq!(path("GET", "/admin?x=1").as_deref(), Some("/admin"));
        assert_eq!(
            path("GET", "http://127.0.0.1/admin").as_deref(),
            Some("/admin")
        );
        assert_eq!(path("OPTIONS", "*").as_deref(), Some("*"));
        assert_eq!(path("CONNECT", "127.0.0.1:8000"), None);
        // llhttp reads a CONNECT target as an authority first (the review's fuzz found these).
        assert_eq!(path("CONNECT", "*").as_deref(), Some("*"));
        assert_eq!(path("CONNECT", "*x").as_deref(), Some("*x"));
        assert_eq!(path("CONNECT", "/a\\").as_deref(), Some("/a\\"));
        assert_eq!(path("CONNECT", "*\\"), None);
        assert_eq!(path("CONNECT", "*::1#"), None);
        assert_eq!(path("CONNECT", "*#a+b"), None);
        assert_eq!(path("CONNECT", "*@@x"), None);
        assert_eq!(path("GET", "*\\").as_deref(), Some("*\\"));
        assert_eq!(path("GET", "http://h:99999/a"), None);
        assert_eq!(path("FOO", "/admin"), None);
        assert_eq!(path("get", "/admin"), None);
        assert_eq!(path("GET", "/a%2Fb").as_deref(), Some("/a/b"));
        let query = scope("GET", b"http://h/a?b=1#c?d").map(|s| s.query);
        assert_eq!(query.as_deref(), Some(&b"b=1"[..]));
        let long = format!("/{}", "a".repeat(MAX_URL_LENGTH));
        assert_eq!(scope("GET", long.as_bytes()), None);
        assert!(scope("GET", &long.as_bytes()[..MAX_URL_LENGTH]).is_some());
    }
}
