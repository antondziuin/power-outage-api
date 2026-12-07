//! The request side: `httpx.Request`/`httpx.Response` as the transports see them, the
//! [`Transport`] trait (`httpx.AsyncBaseTransport`), and httpx's header rules.

use std::future::Future;
use std::pin::Pin;

use super::config::Timeouts;
use super::error::ProxyError;
use super::url::Url;
use super::wire::Body;

/// A boxed `Send` future (the transports are used as trait objects).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Header pairs as httpx keeps them (`headers.raw`): names and values as latin-1 text, the
/// names in the caller's spelling.
pub type HeaderList = Vec<(String, String)>;

/// `name in headers` (case-insensitive).
pub fn has_header(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
}

/// `headers.get(name)`: every value of `name` joined with `", "`.
pub fn get_header(headers: &[(String, String)], name: &str) -> Option<String> {
    let found: Vec<&str> = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
        .collect();
    (!found.is_empty()).then(|| found.join(", "))
}

/// `headers.pop(name, None)`: every field of `name` removed.
pub fn pop_header(headers: &mut HeaderList, name: &str) {
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
}

/// `headers[name] = value`: the first field of `name` replaced in place, the others removed;
/// appended when absent.
pub fn set_header(headers: &mut HeaderList, name: &str, value: &str) {
    match headers
        .iter()
        .position(|(k, _)| k.eq_ignore_ascii_case(name))
    {
        Some(at) => {
            headers[at].1 = value.to_string();
            let mut seen = 0;
            headers.retain(|(k, _)| {
                if k.eq_ignore_ascii_case(name) {
                    seen += 1;
                    seen == 1
                } else {
                    true
                }
            });
        }
        None => headers.push((name.to_string(), value.to_string())),
    }
}

/// `Headers.update(other)`: every name of `other` removed, then `other` appended.
pub fn update_headers(headers: &mut HeaderList, other: &[(String, String)]) {
    for (name, _) in other {
        pop_header(headers, name);
    }
    headers.extend(other.iter().cloned());
}

/// `httpcore`'s `merge_headers(defaults, overrides)`: defaults whose name `overrides` has are
/// dropped, then the overrides follow.
pub fn merge_headers(defaults: &[(String, String)], overrides: &[(String, String)]) -> HeaderList {
    let mut out: HeaderList = defaults
        .iter()
        .filter(|(k, _)| !has_header(overrides, k))
        .cloned()
        .collect();
    out.extend(overrides.iter().cloned());
    out
}

/// What a transport receives (`httpx.Request` with its body read, `extensions["timeout"]`).
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub method: String,
    pub url: Url,
    pub headers: HeaderList,
    pub body: Vec<u8>,
    pub timeout: Timeouts,
}

impl Request {
    /// `httpx.Request(method, url, headers=headers, content=content)`: the method upper-cased,
    /// `Content-Length` for a non-empty body, `Host` (and `Content-Length: 0` for POST, PUT and
    /// PATCH without one) put first.
    pub fn build(
        method: &str,
        url: Url,
        headers: HeaderList,
        content: Option<Vec<u8>>,
        timeout: Timeouts,
    ) -> Request {
        let mut request = Request {
            method: method.to_uppercase(),
            url,
            headers,
            body: Vec::new(),
            timeout,
        };
        let body = content.unwrap_or_default();
        let mut defaults = Vec::new();
        if !body.is_empty() {
            defaults.push(("Content-Length".to_string(), body.len().to_string()));
        }
        request.body = body;
        request.prepare(&defaults);
        request
    }

    /// `Request._prepare(default_headers)`.
    pub fn prepare(&mut self, defaults: &[(String, String)]) {
        for (name, value) in defaults {
            if !has_header(&self.headers, name) {
                self.headers.push((name.clone(), value.clone()));
            }
        }
        let mut auto = Vec::new();
        if !has_header(&self.headers, "Host") && !self.url.host.is_empty() {
            auto.push(("Host".to_string(), self.url.netloc()));
        }
        let has_length = has_header(&self.headers, "Content-Length")
            || has_header(&self.headers, "Transfer-Encoding");
        if !has_length && matches!(self.method.as_str(), "POST" | "PUT" | "PATCH") {
            auto.push(("Content-Length".to_string(), "0".to_string()));
        }
        auto.append(&mut self.headers);
        self.headers = auto;
    }
}

/// What a transport returns: status, the status line's reason (`extensions["reason_phrase"]`,
/// when it had one), raw headers and the body as received (not decoded).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Response {
    pub status: u16,
    pub reason: Option<Vec<u8>>,
    pub http_version: String,
    pub headers: HeaderList,
    pub body: Vec<u8>,
    /// The error reading the body raised (httpx raises it when the caller reads the body, after
    /// the transport returned).
    pub body_error: Option<ProxyError>,
}

impl Response {
    pub fn new(status: u16, headers: HeaderList, body: Vec<u8>) -> Response {
        Response {
            status,
            reason: None,
            http_version: "HTTP/1.1".into(),
            headers,
            body,
            body_error: None,
        }
    }

    /// `response.reason_phrase`.
    pub fn reason_phrase(&self) -> String {
        py_httpx::response_reason(i64::from(self.status), self.reason.as_deref())
    }

    /// The headers as py-httpx reads them.
    pub fn py_headers(&self) -> py_httpx::Headers {
        py_httpx::Headers {
            raw: self
                .headers
                .iter()
                .map(|(k, v)| (latin1(k), latin1(v)))
                .collect(),
        }
    }
}

/// Latin-1 text to bytes (a character above U+00FF becomes `?`).
pub fn latin1(text: &str) -> Vec<u8> {
    text.chars()
        .map(|c| u8::try_from(u32::from(c)).unwrap_or(b'?'))
        .collect()
}

/// Bytes to latin-1 text.
pub fn from_latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

/// `httpx.AsyncBaseTransport`: `handle_async_request`.
pub trait Transport: Send + Sync {
    /// The response with its body read (`Response::body`, `Response::body_error`).
    fn handle(&self, request: Request) -> BoxFuture<'_, Result<Response, ProxyError>>;

    /// The response as the original's transport returns it: the head, and the body still to
    /// be read (`stream`). By default the body [`Transport::handle`] read.
    fn handle_stream(
        &self,
        request: Request,
    ) -> BoxFuture<'_, Result<(Response, Body), ProxyError>> {
        Box::pin(async move {
            let mut response = self.handle(request).await?;
            let body = Body::given(
                std::mem::take(&mut response.body),
                response.body_error.take(),
            );
            Ok((response, body))
        })
    }

    /// `getattr(transport, "last_protocol", None)`.
    fn last_protocol(&self) -> Option<String> {
        None
    }

    /// `aclose()`: idle connections closed.
    fn close(&self) {}
}

/// `_with_default_timeouts(extensions, connect, read, write)`: unset timeouts filled in, pool
/// from connect.
pub fn with_default_timeouts(timeout: Timeouts, connect: f64, read: f64, write: f64) -> Timeouts {
    Timeouts {
        connect: timeout.connect.or(Some(connect)),
        read: timeout.read.or(Some(read)),
        write: timeout.write.or(Some(write)),
        pool: timeout.pool.or(Some(connect)),
    }
}
