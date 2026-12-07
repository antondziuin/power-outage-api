//! Admission (E1 of rust/notes/p3-plan.md, section 2.1 with its review notes; ADR-028).
//!
//! A request reaches a Rust route only when every rule holds. Each rule only ever sends a
//! request to the original; none of them answers. They keep to what is safe under both of
//! uvicorn's parsers: httptools (the deployed venv, and the harness since it has httptools too)
//! and h11 (the recordings of 2026-11-22, made without httptools).
//! A request that passes still reaches only the routes `app wire` registered; anything else
//! falls through to the router's fallback, which is the original too.

use axum::body::{Body, HttpBody as _};
use axum::http::header::{self, HeaderMap};
use axum::http::{Method, Request, Uri, Version};
use starlette_compat::uvicorn::unquote_to_bytes;

/// The rule a request failed; the request then goes to the original.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// 1. Not GET. axum's `get()` also answers HEAD, where FastAPI answers 405 (ADR-016).
    Method,
    /// 2. Not HTTP/1.1: hyper and uvicorn write different status lines for HTTP/1.0.
    Version,
    /// 3. Not origin form (`GET http://host/x`, `GET *`): httptools routes the path of an
    ///    absolute URL, h11 makes the whole URL the path (review note 2); the original answers
    ///    either way.
    NotOriginForm,
    /// 4. A byte outside RFC 3986's path and query characters, or a `%` without two hex
    ///    digits. Covers every byte above 0x7F, which uvicorn refuses with its own 400 and a
    ///    WARNING under both parsers (review note 1).
    TargetBytes,
    /// 5. An encoded slash (`%2F`), or a path whose percent-decoding is not UTF-8: Starlette
    ///    routes the decoded path, axum the raw one.
    Path,
    /// 6. Not exactly one plain lower-case `Host` (a DNS name, an optional port up to 65535),
    ///    or the MCP host.
    Host,
    /// 7. A body or its framing (`Content-Length`, `Transfer-Encoding`), `Expect` or
    ///    `Upgrade`: `BodyLimitMiddleware` and uvicorn act on those.
    Body,
    /// 8. More than one `Range` field, or a value with a `,` (several ranges, review note 6).
    Range,
    /// 9. A head of more than [`MAX_HEAD`] bytes. h11 refuses a head it has to buffer
    ///    incomplete beyond that size (uvicorn's 400 `Invalid HTTP request received.`, with
    ///    WARNING lines and a traceback in its log); whether it has to depends on how the bytes
    ///    arrive. httptools takes larger heads, so the rule only costs fallbacks there.
    HeadSize,
}

/// How many rules there are.
pub const RULES: usize = 9;

impl Refusal {
    /// The rule's number, as rust/app/README.md lists the rules.
    pub fn number(self) -> usize {
        self as usize + 1
    }

    /// A few words for the operator's log.
    pub fn what(self) -> &'static str {
        match self {
            Refusal::Method => "not GET",
            Refusal::Version => "not HTTP/1.1",
            Refusal::NotOriginForm => "not origin form",
            Refusal::TargetBytes => "a byte outside RFC 3986 in the target",
            Refusal::Path => "an encoded slash or an undecodable path",
            Refusal::Host => "Host",
            Refusal::Body => "a body or its framing",
            Refusal::Range => "several ranges",
            Refusal::HeadSize => "a head over 16 KiB",
        }
    }
}

/// h11's `DEFAULT_MAX_INCOMPLETE_EVENT_SIZE`, which uvicorn keeps
/// (`--h11-max-incomplete-event-size` is not set). A head of at most this size is never
/// refused by h11, however it is split on the wire.
pub const MAX_HEAD: usize = 16 * 1024;

/// Every rule, in order; the first one that fails is returned. Without the admin gate
/// (slices 1 and 2, or `RUST_ANYTHING_UNIT_ADMIN_GATE=original`): rule 6 is the conservative
/// Host rule.
pub fn admit(request: &Request<Body>, mcp_host: &str) -> Result<(), Refusal> {
    admit_with(request, Some(mcp_host))
}

/// Every rule but 6, for a request the admin gate let through: the gate has already checked
/// the Host exactly as `McpGateway` does (`super::host`), and the MCP host never passes it.
pub fn admit_checked(request: &Request<Body>) -> Result<(), Refusal> {
    admit_with(request, None)
}

fn admit_with(request: &Request<Body>, plain_host_rule: Option<&str>) -> Result<(), Refusal> {
    if request.method() != Method::GET {
        return Err(Refusal::Method);
    }
    if request.version() != Version::HTTP_11 {
        return Err(Refusal::Version);
    }
    let target = origin_form(request.uri()).ok_or(Refusal::NotOriginForm)?;
    if !plain_target(target) {
        return Err(Refusal::TargetBytes);
    }
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    if !decodes_cleanly(path) {
        return Err(Refusal::Path);
    }
    if let Some(mcp_host) = plain_host_rule
        && !plain_host(request.headers(), mcp_host)
    {
        return Err(Refusal::Host);
    }
    if has_body(request) {
        return Err(Refusal::Body);
    }
    if !one_plain_range(request.headers()) {
        return Err(Refusal::Range);
    }
    if head_size(request) > MAX_HEAD {
        return Err(Refusal::HeadSize);
    }
    Ok(())
}

/// The size of the head as the proxy writes it to the original: `<method> <target> HTTP/1.1`,
/// one `name: value` line per field, CRLF line ends. The client's own bytes may differ (bare
/// LF, no space after the colon, whitespace around a value); the original behind the door
/// only ever sees this form, so this is the size that decides whether it refuses the head.
pub fn head_size(request: &Request<Body>) -> usize {
    let target = request
        .uri()
        .path_and_query()
        .map_or(0, |target| target.as_str().len());
    let line = request.method().as_str().len() + 1 + target + " HTTP/1.1\r\n".len();
    let fields: usize = request
        .headers()
        .iter()
        .map(|(name, value)| name.as_str().len() + 2 + value.len() + 2)
        .sum();
    line + fields + 2
}

/// The target of an origin-form request (`/path?query`); `None` for any other form.
pub fn origin_form(uri: &Uri) -> Option<&str> {
    if uri.scheme().is_some() || uri.authority().is_some() {
        return None;
    }
    let target = uri.path_and_query()?.as_str();
    target.starts_with('/').then_some(target)
}

/// Only unreserved, sub-delims, `:`, `@`, `/`, `?` and well-formed `%XX` escapes.
fn plain_target(target: &str) -> bool {
    let bytes = target.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'%' => {
                let hex = |offset: usize| bytes.get(at + offset).is_some_and(u8::is_ascii_hexdigit);
                if !(hex(1) && hex(2)) {
                    return false;
                }
                at += 3;
                continue;
            }
            byte if byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/?".contains(&byte) => {}
            _ => return false,
        }
        at += 1;
    }
    true
}

fn decodes_cleanly(path: &str) -> bool {
    let encoded_slash = path
        .as_bytes()
        .windows(3)
        .any(|window| window[0] == b'%' && window[1] == b'2' && matches!(window[2], b'f' | b'F'));
    !encoded_slash && std::str::from_utf8(&unquote_to_bytes(path.as_bytes())).is_ok()
}

/// One `Host` field that `_authority_host` (`app/mcp_server.py:72-92`) returns unchanged,
/// whose name is not the MCP host. Python accepts more (upper case, a trailing dot, IPv6
/// literals); those go to it.
fn plain_host(headers: &HeaderMap, mcp_host: &str) -> bool {
    let mut fields = headers.get_all(header::HOST).iter();
    let (Some(value), None) = (fields.next(), fields.next()) else {
        return false;
    };
    let Ok(text) = value.to_str() else {
        return false;
    };
    let (name, port) = match text.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (text, None),
    };
    if let Some(port) = port {
        let digits =
            !port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit());
        if !digits || port.parse::<u32>().map_or(true, |port| port > 65_535) {
            return false;
        }
    }
    let label = |label: &str| {
        let bytes = label.as_bytes();
        !bytes.is_empty()
            && bytes
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
            && bytes[0] != b'-'
            && bytes[bytes.len() - 1] != b'-'
    };
    name.split('.').all(label) && (mcp_host.is_empty() || name != mcp_host)
}

fn has_body(request: &Request<Body>) -> bool {
    let headers = request.headers();
    [
        header::CONTENT_LENGTH,
        header::TRANSFER_ENCODING,
        header::EXPECT,
        header::UPGRADE,
    ]
    .iter()
    .any(|name| headers.contains_key(name))
        || !request.body().is_end_stream()
}

fn one_plain_range(headers: &HeaderMap) -> bool {
    let mut fields = headers.get_all(header::RANGE).iter();
    match (fields.next(), fields.next()) {
        (None, _) => true,
        (Some(value), None) => !value.as_bytes().contains(&b','),
        (Some(_), Some(_)) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MCP: &str = "mcp.harness.test";

    fn request(head: &[(&str, &str)]) -> Request<Body> {
        let mut builder = Request::builder().method("GET").uri("/styles.css");
        for (name, value) in head {
            builder = builder.header(*name, *value);
        }
        builder.body(Body::empty()).unwrap()
    }

    fn plain() -> Request<Body> {
        request(&[("host", "127.0.0.1:8000")])
    }

    fn with(change: impl FnOnce(&mut Request<Body>)) -> Result<(), Refusal> {
        let mut request = plain();
        change(&mut request);
        admit(&request, MCP)
    }

    fn target(target: &str) -> Result<(), Refusal> {
        with(|request| *request.uri_mut() = target.parse().expect(target))
    }

    fn host(values: &[&str]) -> Result<(), Refusal> {
        let mut request = request(&[]);
        for value in values {
            request
                .headers_mut()
                .append(header::HOST, value.parse().unwrap());
        }
        admit(&request, MCP)
    }

    #[test]
    fn the_rules_are_numbered_as_the_readme_lists_them() {
        assert_eq!(Refusal::Method.number(), 1);
        assert_eq!(Refusal::Range.number(), 8);
        assert_eq!(Refusal::HeadSize.number(), RULES);
    }

    #[test]
    fn a_plain_get_passes() {
        assert_eq!(admit(&plain(), MCP), Ok(()));
    }

    #[test]
    fn rule_1_only_get() {
        for method in ["HEAD", "POST", "PUT", "DELETE", "OPTIONS", "PATCH", "get"] {
            let refused = with(|request| {
                *request.method_mut() = Method::from_bytes(method.as_bytes()).unwrap()
            });
            assert_eq!(refused, Err(Refusal::Method), "{method}");
        }
    }

    #[test]
    fn rule_2_only_http_1_1() {
        for version in [Version::HTTP_10, Version::HTTP_09, Version::HTTP_2] {
            assert_eq!(
                with(|request| *request.version_mut() = version),
                Err(Refusal::Version)
            );
        }
    }

    #[test]
    fn rule_3_only_origin_form() {
        assert_eq!(
            target("http://127.0.0.1/index.html"),
            Err(Refusal::NotOriginForm)
        );
        assert_eq!(target("http://127.0.0.1"), Err(Refusal::NotOriginForm));
        assert_eq!(target("127.0.0.1:80"), Err(Refusal::NotOriginForm));
        assert_eq!(target("*"), Err(Refusal::NotOriginForm));
        assert_eq!(target("/index.html"), Ok(()));
    }

    #[test]
    fn rule_4_only_plain_ascii_targets() {
        for refused in [
            "/icons/%C3%A9%",
            "/icons/a%2",
            "/icons/a%zz.svg",
            "/?x=a%G1",
            "/a{b}",
            "/a|b",
            "/?x=^",
            "/a%20b%",
        ] {
            assert_eq!(target(refused), Err(Refusal::TargetBytes), "{refused}");
        }
        // Raw bytes above 0x7F, which uvicorn refuses with 400 (review note 1).
        for raw in ["/icons/\u{e9}", "/?x=\u{457}"] {
            let uri = Uri::from_maybe_shared(axum::body::Bytes::from(raw.as_bytes().to_vec()));
            if let Ok(uri) = uri {
                assert_eq!(
                    with(|request| *request.uri_mut() = uri),
                    Err(Refusal::TargetBytes),
                    "{raw}"
                );
            }
        }
        for passed in [
            "/",
            "/?",
            "/?utm=1&x=%D1%84",
            "/icons/e%CC%81",
            "/icons/a%C2%A0b",
            "/a-._~!$&'()*+,;=:@/b?c=/?:@",
            "/%2e%2E",
        ] {
            assert_eq!(target(passed), Ok(()), "{passed}");
        }
    }

    #[test]
    fn rule_5_only_paths_that_decode_cleanly() {
        for refused in [
            "/icons/%2E%2E%2Fadmin.html",
            "/icons/a%2fb",
            "/icons/%C3",
            "/icons/%FF.svg",
            "/icons/%ED%A0%80",
        ] {
            assert_eq!(target(refused), Err(Refusal::Path), "{refused}");
        }
        // The query is not decoded for routing: undecodable bytes there do not matter.
        assert_eq!(target("/?x=%FF&y=%2F"), Ok(()));
        assert_eq!(target("/icons/%252F"), Ok(()));
    }

    #[test]
    fn rule_6_only_one_plain_host_that_is_not_the_mcp_host() {
        for refused in [
            &["mcp.harness.test"][..],
            &["mcp.harness.test:8000"],
            &["MCP.harness.test"],
            &["POWER.harness.test."],
            &["power.harness.test."],
            &["[::1]:8000"],
            &["a b"],
            &["a_b"],
            &["-a.test"],
            &["a-.test"],
            &["a..test"],
            &[""],
            &["a:"],
            &["a:65536"],
            &["a:123456"],
            &["a:+80"],
            &["user@a"],
            &["a/b"],
            &["a", "a"],
            &["a", "b"],
            &[],
        ] {
            assert_eq!(host(refused), Err(Refusal::Host), "{refused:?}");
        }
        for passed in [
            "a",
            "127.0.0.1",
            "127.0.0.1:8000",
            "power-api.example.invalid",
            "a:65535",
            "a:0",
            "x1-2.y",
        ] {
            assert_eq!(host(&[passed]), Ok(()), "{passed}");
        }
        // No MCP host configured (the test site): any plain name passes.
        let request = request(&[("host", "mcp.harness.test")]);
        assert_eq!(admit(&request, ""), Ok(()));
    }

    #[test]
    fn behind_the_admin_gate_rule_6_is_the_gate_s() {
        // The gate checked the Host exactly; every other rule still holds.
        for values in [&["POWER.harness.test."][..], &["[::1]:8000"], &["a_b"]] {
            let mut request = request(&[]);
            for value in values {
                request
                    .headers_mut()
                    .append(header::HOST, value.parse().unwrap());
            }
            assert_eq!(admit_checked(&request), Ok(()), "{values:?}");
            assert_eq!(admit(&request, MCP), Err(Refusal::Host), "{values:?}");
        }
        let mut head = plain();
        *head.method_mut() = Method::HEAD;
        assert_eq!(admit_checked(&head), Err(Refusal::Method));
        let framed = request(&[("host", "a"), ("content-length", "0")]);
        assert_eq!(admit_checked(&framed), Err(Refusal::Body));
    }

    #[test]
    fn rule_7_no_body_and_no_framing() {
        for (name, value) in [
            ("content-length", "0"),
            ("content-length", "5"),
            ("transfer-encoding", "chunked"),
            ("expect", "100-continue"),
            ("upgrade", "websocket"),
        ] {
            let request = request(&[("host", "a"), (name, value)]);
            assert_eq!(admit(&request, MCP), Err(Refusal::Body), "{name}");
        }
        let mut with_body = plain();
        *with_body.body_mut() = Body::from("x");
        assert_eq!(admit(&with_body, MCP), Err(Refusal::Body));
        // Connection fields are hyper's business on both paths through the door.
        for value in ["close", "keep-alive", "Close"] {
            assert_eq!(
                admit(&request(&[("host", "a"), ("connection", value)]), MCP),
                Ok(())
            );
        }
    }

    #[test]
    fn rule_9_heads_up_to_16_kib() {
        // The estimate is the size of the head as written out.
        let pad = |length: usize| "a".repeat(length);
        let wire = |value: &str| {
            format!("GET /styles.css HTTP/1.1\r\nhost: 127.0.0.1:8000\r\nx-pad: {value}\r\n\r\n")
        };
        let padded = |value: &str| request(&[("host", "127.0.0.1:8000"), ("x-pad", value)]);
        assert_eq!(head_size(&padded("abc")), wire("abc").len());
        // The boundary: 16384 bytes pass, 16385 do not.
        let fits = pad(MAX_HEAD - wire("").len());
        assert_eq!(wire(&fits).len(), MAX_HEAD);
        assert_eq!(admit(&padded(&fits), MCP), Ok(()));
        let over = pad(MAX_HEAD - wire("").len() + 1);
        assert_eq!(admit(&padded(&over), MCP), Err(Refusal::HeadSize));
        // The heads h11 refused in the review: one large field, many fields, a long target.
        assert_eq!(admit(&padded(&pad(70_000)), MCP), Err(Refusal::HeadSize));
        let many: Vec<(String, String)> =
            (0..30).map(|at| (format!("x-h{at}"), pad(2500))).collect();
        let mut fields: Vec<(&str, &str)> = vec![("host", "a")];
        fields.extend(
            many.iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        );
        assert_eq!(admit(&request(&fields), MCP), Err(Refusal::HeadSize));
        let long = format!("/styles.css?q={}", pad(MAX_HEAD));
        assert_eq!(target(&long), Err(Refusal::HeadSize));
    }

    #[test]
    fn rule_8_at_most_one_range() {
        assert_eq!(
            admit(&request(&[("host", "a"), ("range", "bytes=0-1,3-4")]), MCP),
            Err(Refusal::Range)
        );
        assert_eq!(
            admit(
                &request(&[
                    ("host", "a"),
                    ("range", "bytes=0-1"),
                    ("range", "bytes=2-3")
                ]),
                MCP
            ),
            Err(Refusal::Range)
        );
        assert_eq!(
            admit(
                &request(&[
                    ("host", "a"),
                    ("range", "bytes=0-1"),
                    ("if-range", "x"),
                    ("if-range", "y")
                ]),
                MCP
            ),
            Ok(())
        );
        assert_eq!(
            admit(&request(&[("host", "a"), ("range", "items=5-")]), MCP),
            Ok(())
        );
    }
}
