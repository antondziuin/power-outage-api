//! The original's error answers (routes plan section 4 item 5):
//!
//! * FastAPI's `http_exception_handler` for an `HTTPException` with any detail (a str, a dict
//!   such as `{"code": ...}`, a list; `None` is the status phrase) and its headers, which a
//!   route class may merge with its own (`{**(exc.headers or {}), **PRIVATE_HEADERS}`):
//!   [`HttpException`].
//! * The three bodies of a `RequestValidationError`: app/main.py:1063-1075 `invalid_request`
//!   (every `APIRoute`), app/client_api.py:28-43 `PrivateRoute` (its own 422) and
//!   app/proxy.py:1540-1551 `_ProxyAdminRoute` (an `HTTPException(422, ...)`):
//!   [`invalid_request`], [`private_invalid`], [`proxy_invalid`].
//! * app/main.py:1078-1083 `unhandled`, the 500 of any other exception, and its
//!   `log.exception` record, with the `uvicorn.error` record that follows it because
//!   `ServerErrorMiddleware` raises the exception again after the answer: [`unhandled`],
//!   [`unhandled_logs`].
//!
//! These answers are what the handlers return; the edge's finish step (rust/app) then applies
//! the security headers as app/security_headers.py's middleware does (`tests/response.rs`
//! checks that against app.main's whole stack).

use indexmap::IndexMap;
use logs_rs::port::api::LogRecord;
use py_value::{PyInt, PyValue};
use starlette_compat::response::response;
use starlette_compat::uvicorn::reason_phrase;
use starlette_compat::{NotLatin1, Response};

use crate::body::PRIVATE_HEADERS;
use crate::json::{DEFAULT_ASCII, dumps, json_response};
use crate::router::RouteClass;
use crate::{ErrorDetail, Loc};

/// An exception the original raises while it answers: the request ends in main.py's
/// [`unhandled`] 500. `class` and `message` are what `traceback` prints last.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unhandled {
    pub class: &'static str,
    pub message: String,
}

impl Unhandled {
    pub fn new(class: &'static str, message: impl Into<String>) -> Self {
        Unhandled {
            class,
            message: message.into(),
        }
    }

    /// `traceback.format_exception_only`: `<class>: <message>`.
    pub fn exception_line(&self) -> String {
        format!("{}: {}", self.class, self.message)
    }
}

impl From<NotLatin1> for Unhandled {
    /// `str.encode("latin-1")`'s `UnicodeEncodeError` (Starlette encodes every header).
    fn from(error: NotLatin1) -> Self {
        let chars: Vec<char> = error.0.chars().collect();
        let start = chars.iter().position(|c| u32::from(*c) > 0xff).unwrap_or(0);
        let run = chars[start..]
            .iter()
            .take_while(|c| u32::from(**c) > 0xff)
            .count();
        let place = if run <= 1 {
            let code = chars.get(start).map_or(0, |c| u32::from(*c));
            let escape = if code > 0xffff {
                format!("\\U{code:08x}")
            } else {
                format!("\\u{code:04x}")
            };
            format!("character '{escape}' in position {start}")
        } else {
            format!("characters in position {start}-{}", start + run - 1)
        };
        Unhandled::new(
            "UnicodeEncodeError",
            format!("'latin-1' codec can't encode {place}: ordinal not in range(256)"),
        )
    }
}

/// The `msg` main.py's `invalid_request` gives every error.
pub const INVALID_MESSAGE: &str = "Некоректне значення";
/// The detail of `PrivateRoute`'s 422.
pub const PRIVATE_INVALID: &str = "Некоректні поля запиту";
/// The detail of `_ProxyAdminRoute`'s 422.
pub const PROXY_INVALID: &str = "Некоректні параметри проксі";
/// The detail of main.py's 500.
pub const UNHANDLED_DETAIL: &str = "Внутрішня помилка сервера";
/// main.py's logger (`logging.getLogger("dtek.api")`).
pub const API_LOGGER: &str = "dtek.api";
/// uvicorn's logger of an exception that left the application.
pub const UVICORN_LOGGER: &str = "uvicorn.error";
/// `logging.ERROR`.
pub const ERROR: i64 = 40;

/// FastAPI's `is_body_allowed_for_status_code`.
pub fn body_allowed(status: u16) -> bool {
    !(status < 200 || matches!(status, 204 | 205 | 304))
}

/// `fastapi.HTTPException(status_code, detail, headers)`.
#[derive(Clone, Debug, PartialEq)]
pub struct HttpException {
    pub status: u16,
    pub detail: PyValue,
    /// The `headers=` dict as given (a repeated key keeps its first place and its last value
    /// when the answer is built; keys compare case-sensitively there and are lowered after).
    pub headers: Vec<(String, String)>,
}

impl HttpException {
    /// `HTTPException(status, detail)`; a `None` detail is `http.HTTPStatus(status).phrase`,
    /// which raises `ValueError` for a status `http.HTTPStatus` does not know.
    pub fn new(status: u16, detail: Option<PyValue>) -> Result<Self, Unhandled> {
        let detail = match detail {
            Some(detail) => detail,
            None => match reason_phrase(status) {
                "" => {
                    return Err(Unhandled::new(
                        "ValueError",
                        format!("{status} is not a valid HTTPStatus"),
                    ));
                }
                phrase => PyValue::Str(phrase.to_string()),
            },
        };
        Ok(HttpException {
            status,
            detail,
            headers: Vec::new(),
        })
    }

    /// `HTTPException(status, detail_text)`.
    pub fn text(status: u16, detail: &str) -> Self {
        HttpException {
            status,
            detail: PyValue::Str(detail.to_string()),
            headers: Vec::new(),
        }
    }

    /// `headers=`: the exception's own headers.
    pub fn with_headers(mut self, headers: &[(&str, &str)]) -> Self {
        self.headers = headers
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        self
    }

    /// `exc.headers = {**(exc.headers or {}), **extra}` (PrivateRoute, BoundedBootstrapRoute):
    /// a key of `extra` already there keeps its place and takes the new value.
    pub fn merge_headers(&mut self, extra: &[(&str, &str)]) {
        for (key, value) in extra {
            match self.headers.iter_mut().find(|(k, _)| k == key) {
                Some(item) => item.1 = (*value).to_string(),
                None => self
                    .headers
                    .push(((*key).to_string(), (*value).to_string())),
            }
        }
    }

    /// FastAPI's `http_exception_handler`: `JSONResponse({"detail": detail}, status, headers)`,
    /// or for a status without a body a bare `Response(status_code, headers=headers)`. A detail
    /// `JSONResponse` cannot write (NaN) raises inside the handler: the app's 500.
    pub fn response(&self) -> Result<Response, Unhandled> {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        if !body_allowed(self.status) {
            return Ok(response(self.status, Vec::new(), &headers, None)?);
        }
        let mut content = IndexMap::new();
        content.insert("detail".to_string(), self.detail.clone());
        json_response(&PyValue::Dict(content), self.status, &headers)
    }
}

fn loc_part(part: &Loc) -> PyValue {
    match part {
        Loc::Key(key) => PyValue::Str(key.chars().take(80).collect()),
        Loc::Index(index) => PyValue::Int(match i64::try_from(*index) {
            Ok(index) => PyInt::Small(index),
            Err(_) => PyInt::Big(index.to_string()),
        }),
    }
}

/// The body of main.py's `invalid_request`: at most 20 errors, each `{"type": type[:80],
/// "loc": loc[:5] (str parts cut to 80 characters, ints kept), "msg": "Некоректне значення"}`,
/// as `json.dumps({"detail": errors}, ensure_ascii=True)`.
pub fn invalid_request_body(errors: &[ErrorDetail]) -> Vec<u8> {
    let items = errors
        .iter()
        .take(20)
        .map(|error| {
            let mut item = IndexMap::new();
            item.insert(
                "type".to_string(),
                PyValue::Str(error.kind.chars().take(80).collect()),
            );
            item.insert(
                "loc".to_string(),
                PyValue::List(error.loc.iter().take(5).map(loc_part).collect()),
            );
            item.insert("msg".to_string(), PyValue::Str(INVALID_MESSAGE.to_string()));
            PyValue::Dict(item)
        })
        .collect();
    let mut top = IndexMap::new();
    top.insert("detail".to_string(), PyValue::List(items));
    // INFALLIBLE: three levels of str and int, no float.
    dumps(&PyValue::Dict(top), &DEFAULT_ASCII, usize::MAX)
        .map(String::into_bytes)
        .unwrap_or_default()
}

/// `{"Cache-Control": "no-store", **security_headers(route_path)}`, the headers of main.py's
/// own 422 and 500.
fn no_store_secure(route_path: &str) -> Vec<(&'static str, String)> {
    let mut headers = vec![("Cache-Control", "no-store".to_string())];
    headers.extend(security_headers_rs::port::api::security_headers(route_path));
    headers
}

/// main.py's `invalid_request` for a `RequestValidationError` of a route at `route_path`:
/// `Response(body, 422, media_type="application/json", headers={"Cache-Control": "no-store",
/// **security_headers(route_path)})`. The errors are `exc.errors()` in order.
pub fn invalid_request(route_path: &str, errors: &[ErrorDetail]) -> Result<Response, NotLatin1> {
    let headers = no_store_secure(route_path);
    let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
    response(
        422,
        invalid_request_body(errors),
        &headers,
        Some("application/json"),
    )
}

/// `PrivateRoute`'s answer to a `RequestValidationError`: `JSONResponse({"detail":
/// "Некоректні поля запиту"}, 422, headers=PRIVATE_HEADERS)` (the submitted values are not
/// echoed).
pub fn private_invalid() -> Response {
    let mut content = IndexMap::new();
    content.insert(
        "detail".to_string(),
        PyValue::Str(PRIVATE_INVALID.to_string()),
    );
    // INFALLIBLE: a str detail and ASCII headers.
    json_response(&PyValue::Dict(content), 422, &PRIVATE_HEADERS).unwrap_or_else(|_| Response {
        status: 422,
        headers: starlette_compat::RawHeaders::new(),
        body: Vec::new(),
    })
}

/// `_ProxyAdminRoute`'s answer to a `RequestValidationError`: `HTTPException(422,
/// "Некоректні параметри проксі")`, which FastAPI's handler answers without headers.
pub fn proxy_invalid() -> HttpException {
    HttpException::text(422, PROXY_INVALID)
}

/// Whether a route of `class` runs `PrivateRoute`'s handler: `BoundedBootstrapRoute`
/// subclasses it (app/subscription_bootstrap.py:197).
pub fn is_private(class: RouteClass) -> bool {
    matches!(class, RouteClass::Private | RouteClass::BoundedBootstrap)
}

/// The answer to a `RequestValidationError` of a route of `class` at `route_path` (the errors
/// in `exc.errors()` order): [`invalid_request`] for an `APIRoute`, [`private_invalid`] for
/// `PrivateRoute` and `BoundedBootstrapRoute`, [`proxy_invalid`] through FastAPI's handler for
/// `_ProxyAdminRoute`.
pub fn validation_answer(
    class: RouteClass,
    route_path: &str,
    errors: &[ErrorDetail],
) -> Result<Response, Unhandled> {
    match class {
        RouteClass::Api => Ok(invalid_request(route_path, errors)?),
        RouteClass::Private | RouteClass::BoundedBootstrap => Ok(private_invalid()),
        RouteClass::ProxyAdmin => proxy_invalid().response(),
    }
}

/// The answer to an `HTTPException` an endpoint or a dependency of a route of `class` raised:
/// `PrivateRoute` merges its headers into the exception's first
/// (`exc.headers = {**(exc.headers or {}), **PRIVATE_HEADERS}`), then FastAPI's
/// `http_exception_handler` answers.
pub fn exception_answer(
    class: RouteClass,
    mut exception: HttpException,
) -> Result<Response, Unhandled> {
    if is_private(class) {
        exception.merge_headers(&PRIVATE_HEADERS);
    }
    exception.response()
}

/// main.py's `unhandled`: `JSONResponse(status_code=500, content={"detail": "Внутрішня
/// помилка сервера"}, headers={"Cache-Control": "no-store", **security_headers(route_path)})`.
/// It runs in `ServerErrorMiddleware`, outside every user middleware, which is why it carries
/// the security headers itself.
pub fn unhandled(route_path: &str) -> Result<Response, NotLatin1> {
    let headers = no_store_secure(route_path);
    let headers: Vec<(&str, &str)> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut content = IndexMap::new();
    content.insert(
        "detail".to_string(),
        PyValue::Str(UNHANDLED_DETAIL.to_string()),
    );
    let body = crate::json::render(&PyValue::Dict(content)).unwrap_or_default();
    response(500, body, &headers, Some("application/json"))
}

/// One log record the original writes (name, level and `getMessage()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorLog {
    pub name: &'static str,
    pub level: i64,
    pub message: String,
}

impl ErrorLog {
    /// The record for logs-rs's handlers. `exc_text` is the formatted exception the original
    /// appends (its Python traceback, which a Rust caller cannot reproduce; `None` writes the
    /// message line alone).
    pub fn record<'a>(&'a self, created_ns: i64, exc_text: Option<&'a str>) -> LogRecord<'a> {
        LogRecord {
            created_ns,
            level: self.level,
            name: self.name,
            message: &self.message,
            exc_text,
            stack_info: None,
        }
    }
}

/// The records of an unhandled exception, in order: main.py's `log.exception("Необроблена
/// помилка на %s", request.scope.get("path"))` (`path` is the scope's decoded path; `None`
/// prints `None`), then uvicorn's `logger.error("Exception in ASGI application\n",
/// exc_info=exc)`, because `ServerErrorMiddleware` raises the exception again after the 500.
/// Both carry the exception's traceback.
pub fn unhandled_logs(path: Option<&str>) -> [ErrorLog; 2] {
    [
        ErrorLog {
            name: API_LOGGER,
            level: ERROR,
            message: format!("Необроблена помилка на {}", path.unwrap_or("None")),
        },
        ErrorLog {
            name: UVICORN_LOGGER,
            level: ERROR,
            message: "Exception in ASGI application\n".to_string(),
        },
    ]
}
