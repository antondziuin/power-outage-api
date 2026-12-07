//! JSON as the original's response classes write it with CPython's `json` module (the C
//! encoder): Starlette's `JSONResponse.render` (`ensure_ascii=False`, `allow_nan=False`,
//! `separators=(",", ":")`), app/fast_json.py's `json_response`, main.py's `invalid_request`
//! body (`json.dumps(..., ensure_ascii=True)` with the default separators), and FastAPI's
//! `jsonable_encoder` (the route result without a return annotation).
//!
//! * Dict keys keep their insertion order (`PyValue::Dict`); floats are `float.__repr__`; ints of
//!   any size are their digits, past 4300 digits `ValueError`; NaN and the infinities are
//!   `ValueError` without `allow_nan` and `NaN`/`Infinity`/`-Infinity` with it.
//! * Strings: `"`, `\`, `\b`, `\f`, `\n`, `\r`, `\t`, other C0 controls as `\u00XX` (lower-case
//!   hex); with `ensure_ascii` also U+007F and up as `\uXXXX`, astral characters as a surrogate
//!   pair; without it everything else as it is (U+007F, U+2028).
//! * Recursion: the C encoder enters one recursion level per list or dict, empty ones
//!   included. The levels left depend on the caller's stack: [`MODULE_LEVELS`] from module code,
//!   [`ASYNC_LEVELS`] in an async endpoint of app.main as production starts it (every route
//!   class), [`SYNC_LEVELS`] in a sync endpoint (run in the thread pool), measured by
//!   `make_response_fixtures.py` on deploy/iis_launcher.py's start path
//!   (`tests/fixtures/response_depth.json`, `paths`).
//!
//! The writer is iterative, so a deep value costs no Rust stack.

use indexmap::map::Iter as DictIter;
use py_value::{PyInt, PyValue};
use starlette_compat::Response;
use starlette_compat::response::response;

use crate::errors::Unhandled;
use crate::router::RouteClass;

/// Containers `json.dumps` nests when called from module code (CPython 3.13.9, Windows).
pub const MODULE_LEVELS: usize = 2998;
/// Containers `JSONResponse` nests when an async endpoint of app.main builds it as production
/// starts the original (deploy/iis_launcher.py: uvicorn 0.42's `Server.run` in the main thread;
/// the same for `APIRoute`, `PrivateRoute`, `_ProxyAdminRoute` and `BoundedBootstrapRoute`).
/// The event loop's C stack depends on the start: with `Server.run` in a worker thread it is
/// 2989 (`server_thread_paths` of the fixture).
pub const ASYNC_LEVELS: usize = 2991;
/// Containers `JSONResponse` nests when a sync endpoint (`def`, run in the thread pool) builds
/// it. The worker thread starts with its own stack, so this does not depend on the start.
pub const SYNC_LEVELS: usize = 2991;
/// CPython's `sys.get_int_max_str_digits()`.
pub const INT_MAX_STR_DIGITS: usize = 4300;

/// The options of a `json.dumps` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dumps {
    pub ensure_ascii: bool,
    pub allow_nan: bool,
    pub item_separator: &'static str,
    pub key_separator: &'static str,
}

/// `JSONResponse.render`: `ensure_ascii=False, allow_nan=False, separators=(",", ":")`.
pub const RESPONSE: Dumps = Dumps {
    ensure_ascii: false,
    allow_nan: false,
    item_separator: ",",
    key_separator: ":",
};

/// `json.dumps(value, ensure_ascii=True)` with every other argument at its default.
pub const DEFAULT_ASCII: Dumps = Dumps {
    ensure_ascii: true,
    allow_nan: true,
    item_separator: ", ",
    key_separator: ": ",
};

/// What `json.dumps` raises.
#[derive(Clone, Debug, PartialEq)]
pub enum DumpsError {
    /// `ValueError`: NaN or an infinity without `allow_nan`.
    OutOfRange(f64),
    /// `ValueError`: an int of more than 4300 digits.
    IntDigits,
    /// `RecursionError`: nested deeper than the levels left.
    Recursion,
}

impl DumpsError {
    pub fn class(&self) -> &'static str {
        match self {
            DumpsError::OutOfRange(_) | DumpsError::IntDigits => "ValueError",
            DumpsError::Recursion => "RecursionError",
        }
    }

    pub fn message(&self) -> String {
        match self {
            DumpsError::OutOfRange(x) => format!(
                "Out of range float values are not JSON compliant: {}",
                py_value::float_str(*x)
            ),
            DumpsError::IntDigits => format!(
                "Exceeds the limit ({INT_MAX_STR_DIGITS} digits) for integer string conversion; \
                 use sys.set_int_max_str_digits() to increase the limit"
            ),
            DumpsError::Recursion => {
                "maximum recursion depth exceeded while encoding a JSON object".to_string()
            }
        }
    }
}

impl From<DumpsError> for Unhandled {
    fn from(error: DumpsError) -> Self {
        Unhandled::new(error.class(), error.message())
    }
}

fn push_escaped(out: &mut String, text: &str, ensure_ascii: bool) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 || (ensure_ascii && u32::from(c) > 0x7e) => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `json.dumps(text)` of one string (`encode_basestring` or `encode_basestring_ascii`).
pub fn string(text: &str, ensure_ascii: bool) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    push_escaped(&mut out, text, ensure_ascii);
    out
}

fn push_scalar(out: &mut String, value: &PyValue, options: &Dumps) -> Result<(), DumpsError> {
    match value {
        PyValue::Null => out.push_str("null"),
        PyValue::Bool(true) => out.push_str("true"),
        PyValue::Bool(false) => out.push_str("false"),
        PyValue::Int(PyInt::Small(i)) => out.push_str(&i.to_string()),
        PyValue::Int(PyInt::Big(text)) => {
            if text.trim_start_matches('-').len() > INT_MAX_STR_DIGITS {
                return Err(DumpsError::IntDigits);
            }
            out.push_str(text);
        }
        PyValue::Float(x) if x.is_finite() => out.push_str(&py_value::float_str(*x)),
        PyValue::Float(x) if !options.allow_nan => return Err(DumpsError::OutOfRange(*x)),
        PyValue::Float(x) if x.is_nan() => out.push_str("NaN"),
        PyValue::Float(x) => out.push_str(if *x > 0.0 { "Infinity" } else { "-Infinity" }),
        PyValue::Str(text) => push_escaped(out, text, options.ensure_ascii),
        PyValue::List(_) | PyValue::Dict(_) => {}
    }
    Ok(())
}

enum Frame<'a> {
    List(std::slice::Iter<'a, PyValue>, bool),
    Dict(DictIter<'a, String, PyValue>, bool),
}

/// `json.dumps(value, ...)` with `options`, at most `levels` lists and dicts deep.
pub fn dumps(value: &PyValue, options: &Dumps, levels: usize) -> Result<String, DumpsError> {
    let mut out = String::new();
    let mut stack: Vec<Frame<'_>> = Vec::new();
    let mut next = Some(value);
    loop {
        if let Some(value) = next.take() {
            match value {
                PyValue::List(items) => {
                    if stack.len() >= levels {
                        return Err(DumpsError::Recursion);
                    }
                    out.push('[');
                    stack.push(Frame::List(items.iter(), true));
                }
                PyValue::Dict(map) => {
                    if stack.len() >= levels {
                        return Err(DumpsError::Recursion);
                    }
                    out.push('{');
                    stack.push(Frame::Dict(map.iter(), true));
                }
                scalar => push_scalar(&mut out, scalar, options)?,
            }
        }
        let Some(frame) = stack.last_mut() else {
            return Ok(out);
        };
        match frame {
            Frame::List(items, first) => match items.next() {
                Some(item) => {
                    if !std::mem::replace(first, false) {
                        out.push_str(options.item_separator);
                    }
                    next = Some(item);
                }
                None => {
                    out.push(']');
                    stack.pop();
                }
            },
            Frame::Dict(items, first) => match items.next() {
                Some((key, item)) => {
                    if !std::mem::replace(first, false) {
                        out.push_str(options.item_separator);
                    }
                    push_escaped(&mut out, key, options.ensure_ascii);
                    out.push_str(options.key_separator);
                    next = Some(item);
                }
                None => {
                    out.push('}');
                    stack.pop();
                }
            },
        }
    }
}

/// `JSONResponse.render(content)` in an async endpoint ([`ASYNC_LEVELS`]).
pub fn render(content: &PyValue) -> Result<Vec<u8>, DumpsError> {
    render_within(content, ASYNC_LEVELS)
}

/// `JSONResponse.render(content)` with `levels` recursion levels left.
pub fn render_within(content: &PyValue, levels: usize) -> Result<Vec<u8>, DumpsError> {
    dumps(content, &RESPONSE, levels).map(String::into_bytes)
}

/// `JSONResponse(content, status_code, headers)` built in an async endpoint; a `headers=`
/// item that latin-1 cannot carry is Starlette's `UnicodeEncodeError`.
pub fn json_response(
    content: &PyValue,
    status: u16,
    headers: &[(&str, &str)],
) -> Result<Response, Unhandled> {
    json_response_within(content, status, headers, ASYNC_LEVELS)
}

/// [`json_response`] with `levels` recursion levels left ([`SYNC_LEVELS`] in a sync endpoint).
pub fn json_response_within(
    content: &PyValue,
    status: u16,
    headers: &[(&str, &str)],
    levels: usize,
) -> Result<Response, Unhandled> {
    let body = render_within(content, levels)?;
    response(status, body, headers, Some("application/json")).map_err(Unhandled::from)
}

/// app/fast_json.py's `json_response(content, status_code, headers)`: `JSONResponse`, and only
/// on `TypeError` (a value json.dumps cannot write: a datetime, a set) `jsonable_encoder`
/// first. A `PyValue` holds no such value, so this is [`json_response_within`]; NaN stays the
/// `ValueError` it is in the original (not caught there either). The app's fast_json routes are
/// sync endpoints: pass [`SYNC_LEVELS`].
pub fn fast_json_response(
    content: &PyValue,
    status: u16,
    headers: &[(&str, &str)],
    levels: usize,
) -> Result<Response, Unhandled> {
    json_response_within(content, status, headers, levels)
}

/// The Python frames `jsonable_encoder` may nest in a route of this class (app.main as
/// production starts it; the same with `Server.run` in a worker thread): one per value, dict
/// keys included, so a list nested N deep around a scalar needs N + 1. Each route class wraps
/// the handler in one more coroutine.
pub fn jsonable_frames(class: RouteClass) -> usize {
    match class {
        RouteClass::Api => 966,
        RouteClass::Private | RouteClass::ProxyAdmin => 965,
        RouteClass::BoundedBootstrap => 964,
    }
}

/// FastAPI's `jsonable_encoder(value)` (`sqlalchemy_safe=True`): the same value without the
/// dict items whose key starts with `_sa`, at every level. `RecursionError` when the calls
/// would nest deeper than `frames` (see [`jsonable_frames`]).
pub fn jsonable_encoder(value: &PyValue, frames: usize) -> Result<PyValue, DumpsError> {
    encode(value, 1, frames)
}

fn encode(value: &PyValue, depth: usize, frames: usize) -> Result<PyValue, DumpsError> {
    if depth > frames {
        return Err(DumpsError::Recursion);
    }
    Ok(match value {
        PyValue::List(items) => PyValue::List(
            items
                .iter()
                .map(|item| encode(item, depth + 1, frames))
                .collect::<Result<_, _>>()?,
        ),
        PyValue::Dict(map) => {
            let mut out = indexmap::IndexMap::with_capacity(map.len());
            for (key, item) in map.iter().filter(|(key, _)| !key.starts_with("_sa")) {
                // The key is encoded first, one call deeper.
                if depth + 1 > frames {
                    return Err(DumpsError::Recursion);
                }
                out.insert(key.clone(), encode(item, depth + 1, frames)?);
            }
            PyValue::Dict(out)
        }
        scalar => scalar.clone(),
    })
}
