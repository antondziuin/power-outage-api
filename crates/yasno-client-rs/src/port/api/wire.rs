//! What `httpx.AsyncClient.request(...)` (httpx 0.28.1) makes of a call of the original, and the
//! client that sends it ([`HttpxClient`], what `httpx.AsyncClient(timeout=..., verify=...,
//! **provider_http_options(settings))` is in the original).
//!
//! [`build_request`] gives the request a transport receives: the URL (`_merge_url` with the
//! default base URL, then `params=` merged), the headers (the client's defaults updated with the
//! call's, the cookie, the body's defaults, then `Host` and `Content-Length: 0`), and the body of
//! `json=` or `data=`. harness/ proves it against what an `httpx.MockTransport` receives.

use base64::Engine;
use proxy_rs::port::api::{
    ACCEPT_ENCODING, CookieJar, HeaderList, ProxyError, Request, Timeouts, Transport, USER_AGENT,
    Url, decode_content,
};
use py_value::PyValue;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// The body argument of a call: none, `json=value` or `data=dict`.
#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    Empty,
    Json(PyValue),
    Form(Vec<(String, PyValue)>),
}

/// One `client.request(method, url, headers=..., json=... | data=..., params=...)`.
#[derive(Clone, Debug, PartialEq)]
pub struct YasnoCall {
    pub method: String,
    pub url: String,
    pub headers: Option<Vec<(String, String)>>,
    pub body: Body,
    /// A dict of any values (`None` when the call passes no `params=`).
    pub params: Option<Vec<(String, PyValue)>>,
}

/// What the HTTP layer returns: the status, the raw header fields and the decoded content.
#[derive(Clone, Debug, Default)]
pub struct YasnoResponse {
    pub status: i64,
    pub headers: py_httpx::Headers,
    pub content: Vec<u8>,
}

/// `primitive_value_to_str(value)`.
pub fn primitive(value: &PyValue) -> String {
    match value {
        PyValue::Bool(true) => "true".into(),
        PyValue::Bool(false) => "false".into(),
        PyValue::Null => String::new(),
        other => other.py_str(),
    }
}

/// The pairs a dict gives `QueryParams` or `encode_urlencoded_data`: one per item of a list.
pub fn flatten(items: &[(String, PyValue)]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (key, value) in items {
        match value {
            PyValue::List(values) => out.extend(values.iter().map(|v| (key.clone(), primitive(v)))),
            other => out.push((key.clone(), primitive(other))),
        }
    }
    out
}

/// `urllib.parse.unquote(text)` (UTF-8, `errors="replace"`) of ASCII text.
fn unquote(text: &str) -> String {
    let bytes = text.as_bytes();
    let hex = |b: Option<&u8>| b.and_then(|b| char::from(*b).to_digit(16));
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if let (b'%', Some(high), Some(low)) =
            (bytes[i], hex(bytes.get(i + 1)), hex(bytes.get(i + 2)))
        {
            out.push(u8::try_from(high * 16 + low).unwrap_or(0));
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `_merge_url` with the default (empty) base URL: a relative URL keeps only its path and query.
fn merge_url(url: Url) -> Url {
    if url.is_absolute() {
        return url;
    }
    let raw = format!("/{}", url.raw_path().trim_start_matches('/'));
    let (path, query) = match raw.split_once('?') {
        Some((p, q)) => (p.to_string(), Some(q.to_string())),
        None => (raw, None),
    };
    Url {
        path,
        query,
        ..Url::default()
    }
}

/// `headers[name] = value` on an `httpx.Headers`: the first field replaced in place, the
/// others dropped; appended when absent.
fn set_header(headers: &mut HeaderList, name: &str, value: &str) {
    let mut seen = false;
    headers.retain_mut(|(k, v)| {
        if !k.eq_ignore_ascii_case(name) {
            return true;
        }
        let first = !seen;
        seen = true;
        if first {
            *k = name.to_string();
            *v = value.to_string();
        }
        first
    });
    if !seen {
        headers.push((name.to_string(), value.to_string()));
    }
}

/// `client.build_request(...)` of an `httpx.AsyncClient` whose default headers are `defaults`;
/// `cookie` gives the `Cookie` field the client's jar has for the URL.
pub fn build_request(
    call: &YasnoCall,
    defaults: &[(String, String)],
    timeout: Timeouts,
    cookie: impl FnOnce(&Url) -> Option<String>,
) -> Result<Request, ProxyError> {
    let mut url = merge_url(Url::parse(&call.url)?);
    let given = call.headers.as_deref().unwrap_or(&[]);
    if let Some(message) = py_httpx::request_header_error(given) {
        return Err(ProxyError::new("UnicodeEncodeError", message));
    }
    let mut headers: HeaderList = defaults
        .iter()
        .filter(|(k, _)| !given.iter().any(|(g, _)| g.eq_ignore_ascii_case(k)))
        .cloned()
        .collect();
    headers.extend(given.iter().cloned());
    if let Some(params) = &call.params {
        // `URL(url, params=params)`: the query replaced, removed by an empty dict.
        url.query = (!params.is_empty()).then(|| py_httpx::urlencode(&flatten(params)));
    }
    if let Some(value) = cookie(&url) {
        if let Some(message) = py_httpx::ascii_encode_error(&value) {
            return Err(ProxyError::new("UnicodeEncodeError", message));
        }
        set_header(&mut headers, "Cookie", &value);
    }
    let (body, content_type) = match &call.body {
        Body::Empty => (None, ""),
        Body::Json(value) => {
            let body =
                py_httpx::encode_json(value).map_err(|e| ProxyError::new(e.class, e.message))?;
            (Some(body), "application/json")
        }
        Body::Form(items) if items.is_empty() => (None, ""),
        Body::Form(items) => {
            let body = py_httpx::urlencode(&flatten(items)).into_bytes();
            (Some(body), "application/x-www-form-urlencoded")
        }
    };
    let mut body_defaults = Vec::new();
    if let Some(body) = &body {
        body_defaults.push(("Content-Length".to_string(), body.len().to_string()));
        body_defaults.push(("Content-Type".to_string(), content_type.to_string()));
    }
    let mut request = Request {
        method: call.method.to_uppercase(),
        url,
        headers,
        body: body.unwrap_or_default(),
        timeout,
    };
    request.prepare(&body_defaults);
    // `BasicAuth(url.username, url.password)` when the URL has either.
    let info = request.url.userinfo.clone();
    let (user, password) = info.split_once(':').unwrap_or((&info, ""));
    let (user, password) = (unquote(user), unquote(password));
    if !user.is_empty() || !password.is_empty() {
        let token = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        set_header(
            &mut request.headers,
            "Authorization",
            &format!("Basic {token}"),
        );
    }
    Ok(request)
}

/// `httpx.AsyncClient`'s default headers in the deployed venv.
pub fn default_headers() -> HeaderList {
    [
        ("Accept", "*/*"),
        ("Accept-Encoding", ACCEPT_ENCODING),
        ("Connection", "keep-alive"),
        ("User-Agent", USER_AGENT),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

/// The HTTP layer (`httpx.AsyncClient` in the original): sends one call.
pub trait YasnoHttp: Send + Sync {
    /// A failure of the call (an httpx exception in the original), passed on unchanged.
    type Error: std::fmt::Display + Send;
    fn request(
        &self,
        call: YasnoCall,
    ) -> impl Future<Output = Result<YasnoResponse, Self::Error>> + Send;
    /// `aclose()`.
    fn aclose(&self) -> impl Future<Output = ()> + Send;
}

/// `httpx.AsyncClient(timeout=..., transport=...)` without redirects: default headers, a cookie
/// jar, `Content-Encoding` decoded.
pub struct HttpxClient {
    pub headers: HeaderList,
    pub timeout: Timeouts,
    transport: std::sync::Arc<dyn Transport>,
    cookies: Mutex<CookieJar>,
    closed: AtomicBool,
    clock: Clock,
}

/// The cookie jar's clock: Unix seconds (`time.time()` of `http.cookiejar`).
pub type Clock = std::sync::Arc<dyn Fn() -> i64 + Send + Sync>;

impl HttpxClient {
    /// A client over `transport` with every timeout `timeout` seconds (`httpx.Timeout(timeout)`).
    pub fn new(transport: std::sync::Arc<dyn Transport>, timeout: f64) -> Self {
        HttpxClient {
            headers: default_headers(),
            timeout: Timeouts {
                connect: Some(timeout),
                read: Some(timeout),
                write: Some(timeout),
                pool: Some(timeout),
            },
            transport,
            cookies: Mutex::new(CookieJar::default()),
            closed: AtomicBool::new(false),
            clock: std::sync::Arc::new(|| jiff::Timestamp::now().as_second()),
        }
    }

    /// Read the cookie clock from `clock` (Unix seconds; rust/app's core mode: its clock,
    /// ADR-020), as proxy-rs's `ProxyClient::with_clock`.
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    fn jar(&self) -> std::sync::MutexGuard<'_, CookieJar> {
        self.cookies.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl YasnoHttp for HttpxClient {
    type Error = ProxyError;

    async fn request(&self, call: YasnoCall) -> Result<YasnoResponse, ProxyError> {
        let now = (self.clock)();
        let request = build_request(&call, &self.headers, self.timeout, |url| {
            let jar = self.jar();
            if jar.is_empty() {
                None
            } else {
                jar.header_for(url, now)
            }
        })?;
        if self.closed.load(Ordering::SeqCst) {
            return Err(ProxyError::new(
                "RuntimeError",
                "Cannot send a request, as the client has been closed.",
            ));
        }
        let url = request.url.clone();
        let mut response = self.transport.handle(request).await?;
        if url.scheme.is_empty() {
            // The cookie jar's `urllib.request.Request(str(url))` refuses a relative URL.
            let shown = py_text::repr(&url.to_string());
            return Err(ProxyError::new(
                "ValueError",
                format!("unknown url type: {shown}"),
            ));
        }
        self.jar().extract(&url, &response.headers, now);
        if let Some(e) = response.body_error.take() {
            return Err(e);
        }
        let content = decode_content(&response.headers, &response.body)?;
        Ok(YasnoResponse {
            status: i64::from(response.status),
            headers: response.py_headers(),
            content,
        })
    }

    async fn aclose(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.transport.close();
    }
}
