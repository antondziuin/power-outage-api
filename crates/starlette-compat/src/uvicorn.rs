//! What uvicorn 0.42.0 adds around the application's response, and how it decodes the path.
//!
//! * The status line: `HTTP/1.1 <code> <phrase>\r\n`, the phrase from `http.HTTPStatus` of the
//!   running CPython, empty for an unknown code (`h11_impl.py` `STATUS_PHRASES`,
//!   `httptools_impl.py` `STATUS_LINE`; both parsers write the same line).
//! * The head: `default_headers` first (`date`; the door's Python runs with
//!   `--no-server-header`), then the application's fields in order, `name: value\r\n`.
//!
//! Not here: when the request carries `Connection: close`, uvicorn appends a close field, and
//! the two parsers differ (h11: `Connection: close` at the end for any `close` token;
//! httptools: `connection: close` only for the exact value `close`). The edge leaves such
//! requests to the original.

use crate::date::{DateError, formatdate};
use crate::headers::RawHeaders;

/// `http.HTTPStatus(code).phrase` under CPython 3.13, or `""` (uvicorn's `ValueError` case).
///
/// CPython 3.13 took the RFC 9110 names. In the 3.12 source the phrases of 413
/// (`Request Entity Too Large`), 414 (`Request-URI Too Long`), 416
/// (`Requested Range Not Satisfiable`) and 422 (`Unprocessable Entity`) are the older ones, so
/// an original on 3.12 writes those (not run here: this machine has no 3.12).
pub fn reason_phrase(code: u16) -> &'static str {
    match code {
        100 => "Continue",
        101 => "Switching Protocols",
        102 => "Processing",
        103 => "Early Hints",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        203 => "Non-Authoritative Information",
        204 => "No Content",
        205 => "Reset Content",
        206 => "Partial Content",
        207 => "Multi-Status",
        208 => "Already Reported",
        226 => "IM Used",
        300 => "Multiple Choices",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        305 => "Use Proxy",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        407 => "Proxy Authentication Required",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Content Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        417 => "Expectation Failed",
        418 => "I'm a Teapot",
        421 => "Misdirected Request",
        422 => "Unprocessable Content",
        423 => "Locked",
        424 => "Failed Dependency",
        425 => "Too Early",
        426 => "Upgrade Required",
        428 => "Precondition Required",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        451 => "Unavailable For Legal Reasons",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        506 => "Variant Also Negotiates",
        507 => "Insufficient Storage",
        508 => "Loop Detected",
        510 => "Not Extended",
        511 => "Network Authentication Required",
        _ => "",
    }
}

/// The status line uvicorn writes, CRLF included (`HTTP/1.1 599 \r\n` for an unknown code).
pub fn status_line(code: u16) -> Vec<u8> {
    format!("HTTP/1.1 {code} {}\r\n", reason_phrase(code)).into_bytes()
}

/// The `date` value of `default_headers`: `formatdate(time.time(), usegmt=True)`.
pub fn date_value(now: f64) -> Result<String, DateError> {
    formatdate(now)
}

/// The response head as uvicorn writes it: the status line, `date`, the application's fields
/// in order (`name: value\r\n`), and the empty line. The names are written as given; Starlette
/// gives them lower-cased.
pub fn encode_head(code: u16, date: &str, headers: &RawHeaders) -> Vec<u8> {
    let mut out = status_line(code);
    out.extend_from_slice(b"date: ");
    out.extend_from_slice(date.as_bytes());
    out.extend_from_slice(b"\r\n");
    for (name, value) in headers.fields() {
        out.extend_from_slice(name);
        out.extend_from_slice(b": ");
        out.extend_from_slice(value);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// `urllib.parse.unquote_to_bytes`: `%` and two hex digits (either case) become one byte;
/// any other `%` stays as it is.
pub fn unquote_to_bytes(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        if text[at] == b'%'
            && let (Some(high), Some(low)) = (
                text.get(at + 1).copied().and_then(hex_value),
                text.get(at + 2).copied().and_then(hex_value),
            )
        {
            out.push(high << 4 | low);
            at += 3;
            continue;
        }
        out.push(text[at]);
        at += 1;
    }
    out
}

/// `scope["path"]` for a request target in origin form: uvicorn takes the part before the
/// first `?`, decodes it as ASCII and calls `urllib.parse.unquote` (UTF-8, U+FFFD for each
/// maximal invalid subsequence). `None` when the target has a byte above 0x7F: both of
/// uvicorn's parsers answer that request with their own 400.
///
/// The target must not carry a fragment or an absolute URL; the edge keeps those away from
/// Rust routes because h11 and httptools treat them differently.
pub fn decode_path(target: &[u8]) -> Option<String> {
    if !target.is_ascii() {
        return None;
    }
    let raw_path = target.split(|&b| b == b'?').next().unwrap_or_default();
    Some(String::from_utf8_lossy(&unquote_to_bytes(raw_path)).into_owned())
}
