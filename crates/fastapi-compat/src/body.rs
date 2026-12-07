//! The request body: `BodyLimitMiddleware` (app/request_security.py:38-88) reading it, FastAPI
//! 0.135.2's `get_request_handler` (`fastapi/routing.py:351-440`) parsing it, and
//! `_validate_value_with_model_field` deciding an empty one.
//!
//! The middleware runs for every HTTP request, before routing: more than one `Content-Length`
//! field or one that is not ASCII digits after `bytes.strip()` is 400; more than 10 digits or a
//! value over the path's limit is 413 before any byte is read; then the body is read for at
//! most `BODY_READ_TIMEOUT` (15 s, one deadline for the whole body; 408 after it) and refused
//! with 413 as soon as the bytes received pass the limit (8 KiB for `/api/admin/login` and
//! `/api/client/auth/telegram`, 1 MiB elsewhere); a disconnect ends the request without an
//! answer. Only a route with a body parameter parses it: an empty body is no body; with a
//! `Content-Type` whose main type is `application` and subtype `json` or `*+json`
//! (`email.message.Message` rules) the bytes go through `json.loads`, else they stay bytes
//! (FastAPI's `strict_content_type`, the default). A `JSONDecodeError` is `json_invalid` at
//! `["body", e.pos]` (the position in decoded characters, COVERAGE quirk 4); any other error
//! of `json.loads` (a byte that does not decode, nesting past CPython's limit, an int of more
//! than 4300 digits) is `HTTPException(400, "There was an error parsing the body")`.

use std::pin::Pin;
use std::time::Duration;

use bytes::Buf;
use http_body::Body;
use py_value::PyValue;
use pydantic_compat::{ErrorDetail, Loc};
use starlette_compat::Response;
use starlette_compat::response::{http_exception, response};

use crate::router::BodyParam;

pub use request_security_rs::port::api::{
    BODY_READ_TIMEOUT, BodyCount, BodyRefusal, LOGIN_BODY_LIMIT, REQUEST_BODY_LIMIT, body_limit,
    check_content_length,
};

/// What `BodyLimitMiddleware` makes of a request's body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Received {
    /// The whole body, for the app.
    Body(Vec<u8>),
    /// The 400, 413 or 408 ([`BodyRefusal::response`]). The rest of the body was not read:
    /// [`drain`] it before the connection closes.
    Refused(BodyRefusal),
    /// The client went away (`http.disconnect`): no answer.
    Disconnected,
}

/// `BodyLimitMiddleware.__call__` for the request on `route_path` with these header fields:
/// the `Content-Length` check, then the body read within `BODY_READ_TIMEOUT`. A frame error is
/// a disconnect; trailers are ignored.
pub async fn read<B>(route_path: &str, headers: &[(Vec<u8>, Vec<u8>)], body: &mut B) -> Received
where
    B: Body + Unpin,
{
    let limit = body_limit(route_path);
    if let Err(refusal) = check_content_length(headers, limit) {
        return Received::Refused(refusal);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(BODY_READ_TIMEOUT);
    let mut count = BodyCount::new(limit);
    let mut buffer = Vec::new();
    loop {
        let frame = std::future::poll_fn(|context| Pin::new(&mut *body).poll_frame(context));
        match tokio::time::timeout_at(deadline, frame).await {
            Err(_) => return Received::Refused(BodyRefusal::Timeout),
            Ok(None) => return Received::Body(buffer),
            Ok(Some(Err(_))) => return Received::Disconnected,
            Ok(Some(Ok(frame))) => {
                let Ok(mut data) = frame.into_data() else {
                    continue;
                };
                if let Err(refusal) = count.add(data.remaining()) {
                    return Received::Refused(refusal);
                }
                while data.has_remaining() {
                    let chunk = data.chunk();
                    buffer.extend_from_slice(chunk);
                    let read = chunk.len();
                    data.advance(read);
                }
            }
        }
    }
}

/// How long [`drain`] reads (ADR-031 D6, the door's gate).
pub const DRAIN_TIME: Duration = Duration::from_secs(10);

/// Reads what is left of a body that was answered without being read (a 413 from the
/// `Content-Length`, a refusal), at most `limit` bytes for at most [`DRAIN_TIME`], so that the
/// client gets the answer instead of a reset (rust/harness/README.md, "Unread request bodies").
/// A body read to its end leaves the connection open; otherwise hyper closes it after the answer.
pub async fn drain<B>(body: &mut B, limit: usize)
where
    B: Body + Unpin,
{
    let deadline = tokio::time::Instant::now() + DRAIN_TIME;
    let mut received = 0usize;
    loop {
        let frame = std::future::poll_fn(|context| Pin::new(&mut *body).poll_frame(context));
        match tokio::time::timeout_at(deadline, frame).await {
            Ok(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    received = received.saturating_add(data.remaining());
                    if received > limit {
                        return;
                    }
                }
            }
            _ => return,
        }
    }
}

/// The first `content-type` field (`request.headers.get("content-type")`), latin-1 decoded.
pub fn content_type(headers: &[(Vec<u8>, Vec<u8>)]) -> Option<String> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(b"content-type"))
        .map(|(_, value)| starlette_compat::headers::from_latin1(value))
}

/// Whether FastAPI parses the body as JSON for this `Content-Type` value:
/// `email.message.Message.get_content_type()` (the part before `;`, `str.strip()`, lowered; not
/// exactly one `/` gives `text/plain`), then main type `application` and subtype `json` or one
/// ending in `+json`.
pub fn is_json(content_type: &str) -> bool {
    let value = content_type
        .split_once(';')
        .map_or(content_type, |(a, _)| a);
    let ctype = py_text::strip(value).to_lowercase();
    if ctype.matches('/').count() != 1 {
        return false;
    }
    let (main, sub) = ctype.split_once('/').unwrap_or_default();
    main == "application" && (sub == "json" || sub.ends_with("+json"))
}

/// The body as FastAPI hands it to validation.
#[derive(Clone, Debug, PartialEq)]
pub enum Payload {
    /// No bytes: the body parameter gets `None`.
    Empty,
    /// `json.loads(body)`.
    Json(PyValue),
    /// The bytes as they are (no JSON content type).
    Bytes(Vec<u8>),
}

/// Why the body could not be parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// `json.JSONDecodeError`: its `pos` (in decoded characters) and `msg`.
    JsonInvalid { pos: usize, msg: String },
    /// Any other exception of `json.loads`: the 400 of [`undecodable`].
    Undecodable,
    /// The JSON is valid but holds a lone surrogate (an escape like `\ud800`, or the bytes of
    /// one that `surrogatepass` decodes), which CPython keeps in a `str` and a Rust `String`
    /// cannot hold. The port cannot give the original's answer.
    LoneSurrogate,
}

impl ParseError {
    /// The `json_invalid` error FastAPI raises, at `["body", pos]`.
    pub fn detail(&self) -> Option<ErrorDetail> {
        match self {
            ParseError::JsonInvalid { pos, .. } => Some(ErrorDetail {
                kind: "json_invalid",
                loc: vec![Loc::Key("body".into()), Loc::Index(*pos)],
                msg: "JSON decode error".to_string(),
            }),
            _ => None,
        }
    }
}

/// `HTTPException(400, "There was an error parsing the body")` through FastAPI's handler.
pub fn undecodable() -> Response {
    // INFALLIBLE: no header.
    http_exception(400, "There was an error parsing the body", &[]).expect("no header")
}

/// Whether `data`, decoded with `encoding` as `json.loads(bytes)` does (`surrogatepass`), holds
/// a surrogate, which py-codecs turns into U+FFFD.
fn raw_surrogate(data: &[u8], encoding: &str) -> bool {
    let le = |bom: &[u8]| match encoding {
        "utf-16" | "utf-32" => data.starts_with(bom),
        name => name.ends_with("-le"),
    };
    match encoding {
        "utf-16" | "utf-16-le" | "utf-16-be" => {
            let le = le(&[0xFF, 0xFE]);
            let units = data.as_chunks::<2>().0.iter().map(|&pair| {
                if le {
                    u16::from_le_bytes(pair)
                } else {
                    u16::from_be_bytes(pair)
                }
            });
            char::decode_utf16(units).any(|unit| unit.is_err())
        }
        "utf-32" | "utf-32-le" | "utf-32-be" => {
            let le = le(&[0xFF, 0xFE, 0, 0]);
            data.as_chunks::<4>().0.iter().any(|&quad| {
                let unit = if le {
                    u32::from_le_bytes(quad)
                } else {
                    u32::from_be_bytes(quad)
                };
                (0xD800..=0xDFFF).contains(&unit)
            })
        }
        // 0xED leads only a 3-byte sequence; A0..BF after it encodes U+D800..U+DFFF.
        _ => data
            .windows(2)
            .any(|pair| pair[0] == 0xED && (0xA0..=0xBF).contains(&pair[1])),
    }
}

/// The C recursion levels `request.json()` has in the original as production starts it
/// (deploy/iis_launcher.py's main(): uvicorn 0.42 with httptools, `Server.run` in the main
/// thread; measured by make_fixtures.py through launcher_depth.py: tests/fixtures/depth.json),
/// where a direct call from Python code has `py_json::MAX_DEPTH` (2998). The boundary depends on
/// how the process was started: 2992 with `Server.run` in a worker thread, 2984 under the test
/// site's `python -m uvicorn` standby. CPython raises `RecursionError` (the 400) when entering
/// one more level inside `depth` open lists and dicts passes it: a container is a level; a NaN
/// or Infinity literal takes one more (its `parse_constant`); raising a `JSONDecodeError` takes
/// one (`Expecting value`, the scanner's `StopIteration`) or four (every other message, raised
/// by the C scanner itself).
pub const BODY_JSON_DEPTH: usize = 2994;

/// The levels a `JSONDecodeError` with this message takes to be raised.
fn raise_levels(msg: &str) -> usize {
    if msg == "Expecting value" { 1 } else { 4 }
}

/// Whether parsing the whole of `data` (valid JSON) entered more than [`BODY_JSON_DEPTH`]
/// levels ([`nesting`] of its text), the parsed value aside: a value `json.loads` built and then
/// dropped (that of a key repeated later in its object) counts, and a number that overflows to
/// infinity (`1e400`) takes no level of its own, unlike the `Infinity` literal. A body shorter
/// than that many bytes cannot nest so deep.
fn too_deep(data: &[u8]) -> bool {
    data.len() > BODY_JSON_DEPTH
        && py_codecs::decode(data, py_codecs::detect_encoding(data))
            .is_ok_and(|text| nesting(&text, usize::MAX).1 > BODY_JSON_DEPTH)
}

/// The nesting of the decoded text before character `pos`: the lists and dicts still open
/// there, and the deepest level the decoder entered on the way (the most lists and dicts open
/// at once; a NaN or Infinity literal one more, its `parse_constant`). A value that closed
/// before a later fault was built first: past [`BODY_JSON_DEPTH`] it raised `RecursionError`
/// before the scanner reached the fault.
fn nesting(text: &str, pos: usize) -> (usize, usize) {
    let (mut depth, mut deepest, mut in_string, mut escaped) = (0usize, 0usize, false, false);
    for c in text.chars().take(pos) {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '[' | '{' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            ']' | '}' => depth = depth.saturating_sub(1),
            // Outside a string only `NaN`, `Infinity` and `-Infinity` hold these letters; one
            // that does not complete is the fault itself, at or after `pos`.
            'N' | 'I' => deepest = deepest.max(depth + 1),
            _ => {}
        }
    }
    (depth, deepest)
}

/// `json.loads(body)` (bytes: `detect_encoding`, `surrogatepass`), with the error as FastAPI
/// sorts it, and CPython's `RecursionError` at [`BODY_JSON_DEPTH`].
pub fn loads(data: &[u8]) -> Result<PyValue, ParseError> {
    match py_codecs::json::loads_bytes(data) {
        Ok(_) if too_deep(data) => Err(ParseError::Undecodable),
        Ok(_) if raw_surrogate(data, py_codecs::detect_encoding(data)) => {
            Err(ParseError::LoneSurrogate)
        }
        Ok(value) => Ok(value),
        Err(error) if error.class == "JSONDecodeError" => {
            // "<msg>: line <n> column <n> (char <pos>)"
            let text = error.message.as_str();
            let (msg, place) = text.rsplit_once(": line ").unwrap_or((text, ""));
            let pos = place
                .rsplit_once("(char ")
                .and_then(|(_, rest)| rest.strip_suffix(')'))
                .and_then(|pos| pos.parse().ok());
            let decoded = py_codecs::decode(data, py_codecs::detect_encoding(data));
            let within = |text: &str, pos: usize| {
                let (open, deepest) = nesting(text, pos);
                deepest <= BODY_JSON_DEPTH && open + raise_levels(msg) <= BODY_JSON_DEPTH
            };
            match (pos, decoded) {
                (Some(pos), Ok(text)) if within(&text, pos) => Err(ParseError::JsonInvalid {
                    pos,
                    msg: msg.to_string(),
                }),
                _ => Err(ParseError::Undecodable),
            }
        }
        Err(error) if error.class == "ValueError" && error.message.contains("lone surrogate") => {
            Err(ParseError::LoneSurrogate)
        }
        Err(_) => Err(ParseError::Undecodable),
    }
}

/// FastAPI's reading of the body of a route with a body parameter (not a form): empty bytes
/// are [`Payload::Empty`]; a JSON content type parses; anything else stays bytes.
pub fn parse(headers: &[(Vec<u8>, Vec<u8>)], body: Vec<u8>) -> Result<Payload, ParseError> {
    if body.is_empty() {
        return Ok(Payload::Empty);
    }
    match content_type(headers) {
        Some(value) if !value.is_empty() && is_json(&value) => loads(&body).map(Payload::Json),
        _ => Ok(Payload::Bytes(body)),
    }
}

/// A body that reaches validation.
#[derive(Clone, Debug, PartialEq)]
pub enum BodyValue {
    Json(PyValue),
    Bytes(Vec<u8>),
}

/// `_validate_value_with_model_field` before the model: no body or JSON `null` is `missing` at
/// `["body"]` for a required body parameter and `None` for an optional one.
pub fn body_value(payload: Payload, param: BodyParam) -> Result<Option<BodyValue>, ErrorDetail> {
    let value = match payload {
        Payload::Empty | Payload::Json(PyValue::Null) => None,
        Payload::Json(value) => Some(BodyValue::Json(value)),
        Payload::Bytes(data) => Some(BodyValue::Bytes(data)),
    };
    match (value, param) {
        (None, BodyParam::Required) => Err(ErrorDetail {
            kind: "missing",
            loc: vec![Loc::Key("body".into())],
            msg: "Field required".into(),
        }),
        (value, _) => Ok(value),
    }
}

/// The input of a model body parameter: FastAPI validates with
/// `TypeAdapter.validate_python(value, from_attributes=True)`, so any input that is not a JSON
/// object (bytes, a list, a string, a number) is `model_attributes_type` at `["body"]`, not
/// `model_type` as `Model.model_validate` reports it (recorded: 2-admin-security-194, -196).
/// Nested models get the same type at their own location.
pub fn model_input(value: &BodyValue) -> Result<&PyValue, ErrorDetail> {
    match value {
        BodyValue::Json(value @ PyValue::Dict(_)) => Ok(value),
        _ => Err(ErrorDetail {
            kind: "model_attributes_type",
            loc: vec![Loc::Key("body".into())],
            msg: "Input should be a valid dictionary or object to extract fields from".into(),
        }),
    }
}

/// `MAX_BOOTSTRAP_BYTES` of app/subscription_bootstrap.py.
pub const MAX_BOOTSTRAP_BYTES: usize = 32 * 1024 * 1024;

/// `PRIVATE_HEADERS` of app/client_api.py.
pub const PRIVATE_HEADERS: [(&str, &str); 2] = [
    ("Cache-Control", "private, no-store"),
    ("Pragma", "no-cache"),
];

/// What `BoundedBootstrapRoute`'s handler does before the route's own handler.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Bootstrap<P, E> {
    /// Not a POST: the route runs as any other.
    Pass,
    /// A POST whose principal `require` gave, with a body within the cap: the route runs,
    /// `write_identity` gives this principal, then the body is parsed and validated.
    Authenticated(P),
    /// `require` raised: its `HTTPException` with `PRIVATE_HEADERS` merged over its own
    /// headers, before any byte of the body is looked at.
    Refused(E),
    /// More than `MAX_BOOTSTRAP_BYTES`: [`bootstrap_too_large`].
    TooLarge,
}

/// The order of `BoundedBootstrapRoute` (app/subscription_bootstrap.py:197-218): on POST,
/// authenticate first (`get_auth().require(request, BOOTSTRAP_SCOPE)`), then count the body
/// against `MAX_BOOTSTRAP_BYTES`; only then the route's handler (body parsing, validation, the
/// endpoint). `body_len` is the length of the body `BodyLimitMiddleware` buffered (1 MiB at
/// most, so the 32 MiB cap is never reached in the app: COVERAGE quirk 7).
pub fn bounded_bootstrap<P, E>(
    method: &str,
    body_len: usize,
    max: usize,
    authenticate: impl FnOnce() -> Result<P, E>,
) -> Bootstrap<P, E> {
    if method != "POST" {
        return Bootstrap::Pass;
    }
    match authenticate() {
        Err(error) => Bootstrap::Refused(error),
        Ok(_) if body_len > max => Bootstrap::TooLarge,
        Ok(principal) => Bootstrap::Authenticated(principal),
    }
}

/// `JSONResponse({"detail": {"code": "bootstrap_too_large"}}, status_code=413,
/// headers=PRIVATE_HEADERS)`.
pub fn bootstrap_too_large() -> Response {
    let body = br#"{"detail":{"code":"bootstrap_too_large"}}"#.to_vec();
    // INFALLIBLE: the header values are ASCII.
    response(413, body, &PRIVATE_HEADERS, Some("application/json")).expect("ASCII headers")
}
