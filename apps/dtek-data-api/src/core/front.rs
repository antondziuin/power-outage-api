//! What the original answers before and around its routes, in core mode (routes plan slice E1:
//! the edge without an original). In door mode every request the edge's guard refuses goes to
//! the original (rust/app/README.md, "The edge"); core mode has none, so it answers each of
//! those classes itself, as the original's server and middlewares do:
//!
//! 1. [`server_and_gateway`], in front of the edge (`crate::core::guard`):
//!    * uvicorn's own `400 Invalid HTTP request received.` for a request line its httptools
//!      protocol refuses (a method llhttp does not know, an authority-form target, a URL
//!      `parse_url` refuses, a byte above 0x7F; `edge::scope` says which), written as
//!      `send_400_response` writes it: `date` (`--no-server-header`), `content-type`,
//!      `content-length`, `connection: close`;
//!    * `McpGateway` (app/mcp_server.py:106-140), which stands outside every other middleware
//!      but `SecurityHeaders`: its `400 Invalid Host header` (not exactly one ASCII `Host` that
//!      `_authority_host` takes), its `404 Not found` for every path of the dedicated MCP host
//!      but `/mcp` and for `/mcp` and `/mcp/` on any other host, and `/mcp` on the dedicated
//!      host itself, which `McpGateway._handle` answers (`crate::core::mcp`, slice R8; its body is
//!      read by [`read_capped`]);
//!    * the scope the application sees ([`CoreScope`]: the path and the raw query as uvicorn
//!      gives them) goes into the request's extensions, and the target becomes that path in
//!      origin form, percent-encoded again, with the raw query: an absolute-form target, an
//!      encoded slash or a path that does not decode as UTF-8 reach the gate and the units as
//!      the path Starlette routes.
//! 2. [`route`], for a request the admin gate let through (`edge::guard`), in the order of
//!    app/main.py's middlewares under `AdminGate`:
//!    * `BodyLimitMiddleware` (app/request_security.py:38-88): the `Content-Length` check (400,
//!      413), then the whole body read within `BODY_READ_TIMEOUT` (413, 408), before any route,
//!      with uvicorn's `100 Continue` first where hyper writes none (`server::Interim`); a
//!      client that goes away mid-body gets nothing, a body hyper's decoder refuses gets
//!      uvicorn's 400;
//!    * an answer made without reading the body goes out at once, and the body is read after it
//!      ([`read_after`]).
//!    * the router (`fastapi_compat::Router`, Starlette's `Router.app` over the app's route
//!      table): the 405 with `Allow` of the first partial match (HEAD on a GET route included,
//!      ADR-016), `redirect_slashes`' 307 and the router's 404 are answered here; a route it
//!      finds goes on to the wired units' router with the body read, whose fallback (the `core`
//!      unit's glue) answers the core's own routes or the not-ported 503.
//!
//! What hyper reads otherwise than httptools (a target with `"`, `<`, `>`, a backtick or bytes
//! that are not UTF-8, a head over `server::MAX_HEAD_BYTES`) keeps hyper's own answer, as in door
//! mode (rust/app/README.md, "What the door does", known limits).

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::http::{StatusCode, Uri};
use axum::response::Response;
use fastapi_compat::body::{Received, body_limit, check_content_length};
use fastapi_compat::router::{Answer, Head, Route, Router};
use fastapi_compat::table::ROUTES;

use crate::edge;

/// `scope["path"]` and `scope["query_string"]` of a request of core mode, as uvicorn's
/// httptools protocol gives them to the application (`edge::scope`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreScope {
    pub path: String,
    pub query: Vec<u8>,
}

/// The request target as the client sent it (its path and query as hyper read them), before
/// [`server_and_gateway`] put it into origin form: the fallback log's line names it, as the
/// door's does.
#[derive(Clone, Debug)]
pub struct Sent(pub String);

/// The route of the original's table that the router found for a request of core mode.
#[derive(Clone, Copy, Debug)]
pub struct Routed(pub &'static Route);

/// uvicorn's message for a request its parser refuses (`httptools_impl.py`).
const INVALID_REQUEST: &str = "Invalid HTTP request received.";
/// `PRIVATE_HEADERS` of app/mcp_server.py:26.
const MCP_PRIVATE_HEADERS: [(&str, &str); 2] = [
    ("Cache-Control", "private, no-store"),
    ("X-Content-Type-Options", "nosniff"),
];
/// `BodyLimitMiddleware`'s largest limit: what is read at most of a body answered unread.
pub const DRAIN_LIMIT: usize = fastapi_compat::body::REQUEST_BODY_LIMIT;
/// Maximum number of concurrent detached [`edge::drain`] tasks spawned by [`ReadAfter::drop`]
/// so a flood of refused slow-body requests cannot exhaust runtime or OS resources.
pub const MAX_DRAIN_TASKS: usize = 64;

fn drain_slots() -> &'static std::sync::Arc<tokio::sync::Semaphore> {
    static SLOTS: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> =
        std::sync::OnceLock::new();
    SLOTS.get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_DRAIN_TASKS)))
}

/// What [`server_and_gateway`] makes of a request.
pub enum Front {
    /// The answer of uvicorn or `McpGateway`, finished (or marked for the core's guard).
    Answer(Response),
    /// `/mcp` on the dedicated MCP host: `McpGateway._handle` (`crate::core::mcp`).
    Gateway(Request),
    /// `/api/workers/v1/ws`: authenticated remote worker WebSocket upgrade (`crate::core::workers`).
    WorkerWs(Request),
    /// On to the edge, with [`CoreScope`] in its extensions and its target in origin form.
    Edge(Request),
}

/// Step 1 of the module's list: uvicorn's 400, `McpGateway`, and the scope. `mcp_host` is
/// `Settings.mcp_host`; `date` is the clock's `date` value of this answer.
pub async fn server_and_gateway(mut request: Request, mcp_host: &str, date: &str) -> Front {
    let Some(scope) = edge::scope(&request) else {
        return Front::Answer(uvicorn_400(date));
    };
    let path = scope.path.clone();
    let Some(host) = edge::request_host(request.headers()) else {
        let answer = mcp_answer(400, "Invalid Host header");
        return Front::Answer(unread(request, answer, path).await);
    };
    let dedicated = !mcp_host.is_empty() && host == mcp_host;
    if dedicated || path == "/mcp" || path == "/mcp/" {
        if dedicated && path == "/mcp" {
            return Front::Gateway(request);
        }
        let answer = mcp_answer(404, "Not found");
        return Front::Answer(unread(request, answer, path).await);
    }
    if path == "/api/workers/v1/ws" {
        return Front::WorkerWs(request);
    }
    let sent = request
        .uri()
        .path_and_query()
        .map_or("/", |target| target.as_str())
        .to_string();
    request.extensions_mut().insert(Sent(sent));
    if let Some(uri) = origin_form(&scope.path, &scope.query) {
        *request.uri_mut() = uri;
    }
    request.extensions_mut().insert(CoreScope {
        path: scope.path,
        query: scope.query,
    });
    Front::Edge(request)
}

/// `JSONResponse({"detail": detail}, status_code=status, headers=PRIVATE_HEADERS)` of
/// `McpGateway`.
fn mcp_answer(status: u16, detail: &str) -> Option<starlette_compat::Response> {
    starlette_compat::response::json_detail(status, detail, &MCP_PRIVATE_HEADERS).ok()
}

/// uvicorn's `send_400_response`: no security headers (the application never ran), the
/// connection closed after it.
fn uvicorn_400(date: &str) -> Response {
    let mut response = Response::new(Body::from(INVALID_REQUEST));
    *response.status_mut() = StatusCode::BAD_REQUEST;
    let headers = response.headers_mut();
    let fields = [
        (header::DATE, date.to_string()),
        (
            header::CONTENT_TYPE,
            "text/plain; charset=utf-8".to_string(),
        ),
        (header::CONTENT_LENGTH, INVALID_REQUEST.len().to_string()),
        (header::CONNECTION, "close".to_string()),
    ];
    for (name, value) in fields {
        if let Ok(value) = HeaderValue::from_str(&value) {
            headers.append(name, value);
        }
    }
    response
}

/// Core mode's screen of what a connection sent until its first request head was complete
/// (`server::serve_core`): where uvicorn's httptools protocol refuses something in it
/// (`crate::core::wire::screen`), the bytes `send_400_response` writes, with the clock's `date`;
/// else the bytes for hyper.
pub fn screen(clock: crate::edge::Clock) -> crate::server::Screen {
    std::sync::Arc::new(move |read: &[u8]| {
        if let Some(bytes) = crate::core::wire::screen(read) {
            return Ok(bytes);
        }
        let Ok(date) = clock.date() else {
            return Ok(read.to_vec());
        };
        Err(format!(
            "HTTP/1.1 400 Bad Request\r\ndate: {date}\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{INVALID_REQUEST}",
            INVALID_REQUEST.len()
        )
        .into_bytes())
    })
}

/// Whether the client waits for `100 Continue` before it sends the body. hyper sends that
/// interim answer when a body is first read before the answer's head is written; uvicorn when
/// the application first calls `receive()`.
pub fn expects_continue(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::EXPECT)
        .iter()
        .any(|value| value.as_bytes().eq_ignore_ascii_case(b"100-continue"))
}

/// An answer made without reading the body, as the original's middleware makes it: the answer
/// goes out at once and the body is read after it ([`read_after`]).
async fn unread(
    request: Request,
    answer: Option<starlette_compat::Response>,
    route_path: String,
) -> Response {
    let (parts, body) = request.into_parts();
    match answer.and_then(|answer| edge::marked(answer, route_path)) {
        Some(response) => read_after(response, &parts.method, &parts.headers, body, DRAIN_LIMIT),
        None => internal_error("an answer of the front cannot be made"),
    }
}

/// `response` to a request whose `body` was not read, with the body read after it: once hyper
/// has the answer's head (when it lets go of the answer's body), at most `limit` bytes for at
/// most 10 s, as the harness's `run_original.py` reads what the original left unread. The client
/// gets the answer at once and not a reset; a body that arrives whole keeps the connection, as
/// uvicorn's parser reads it. hyper sends no `100 Continue` then, as the original does not: its
/// answer's head is already written. A HEAD answer loses its body inside axum before hyper
/// writes the head, so a HEAD request waiting for `100 Continue` is not read at all.
pub fn read_after(
    response: Response,
    method: &axum::http::Method,
    headers: &HeaderMap,
    body: Body,
    limit: usize,
) -> Response {
    if method == axum::http::Method::HEAD && expects_continue(headers) {
        return response;
    }
    after(response, body, limit)
}

/// What `McpGateway`'s `request.stream()` gives, read here: the whole body, the rest of a body
/// that passed the cap (the 413 goes out and the rest is read after it, [`after_started`]), a
/// read that exceeded [`fastapi_compat::body::BODY_READ_TIMEOUT`] (408, connection closed), or
/// the answer where none can be given (the client left: nothing; a body uvicorn's parser refuses:
/// its own 400).
pub enum Capped {
    Body(Vec<u8>),
    TooLarge(Body),
    Timeout,
    Gone(Response),
}

/// `request.stream()` for `McpGateway`, which stands in front of `BodyLimitMiddleware`: uvicorn's
/// `100 Continue` where hyper writes none (as [`route`] writes it), then the chunks until the end
/// or until they pass `cap` bytes, bounded by [`fastapi_compat::body::BODY_READ_TIMEOUT`] (15 s).
/// `date` is the clock's for uvicorn's 400.
pub async fn read_capped(
    parts: &axum::http::request::Parts,
    body: Body,
    cap: usize,
    date: Option<&str>,
) -> Capped {
    let timeout = std::time::Duration::from_secs_f64(fastapi_compat::body::BODY_READ_TIMEOUT);
    read_capped_within(parts, body, cap, date, timeout).await
}

/// [`read_capped`] with an explicit whole-body read timeout.
async fn read_capped_within(
    parts: &axum::http::request::Parts,
    body: Body,
    cap: usize,
    date: Option<&str>,
    timeout: std::time::Duration,
) -> Capped {
    if expects_continue(&parts.headers)
        && (hyper::body::Body::is_end_stream(&body)
            || parts.version == axum::http::Version::HTTP_10)
        && let Some(interim) = parts.extensions.get::<crate::server::Interim>()
    {
        interim.send_continue();
    }
    let mut body = Watched {
        body,
        malformed: false,
    };
    let deadline = tokio::time::Instant::now() + timeout;
    let mut raw = Vec::new();
    loop {
        let frame = std::future::poll_fn(|context| {
            hyper::body::Body::poll_frame(std::pin::Pin::new(&mut body), context)
        });
        let frame = match tokio::time::timeout_at(deadline, frame).await {
            Ok(frame) => frame,
            Err(_) => return Capped::Timeout,
        };
        match frame {
            None => return Capped::Body(raw),
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    if raw.len().saturating_add(data.len()) > cap {
                        return Capped::TooLarge(body.body);
                    }
                    raw.extend_from_slice(&data);
                }
            }
            Some(Err(_)) if body.malformed => {
                return Capped::Gone(match date {
                    Some(date) => uvicorn_400(date),
                    None => internal_error("the clock cannot be written as an HTTP date"),
                });
            }
            Some(Err(_)) => return Capped::Gone(disconnected()),
        }
    }
}

/// [`read_after`] for a body whose reading has begun (no `100 Continue` is due any more): the
/// rest is read after the answer, at most [`DRAIN_LIMIT`] bytes for at most 10 s.
pub fn after_started(response: Response, body: Body) -> Response {
    after(response, body, DRAIN_LIMIT)
}

/// [`read_after`] without its HEAD rule, for a body whose reading has begun.
fn after(response: Response, body: Body, limit: usize) -> Response {
    response.map(|answer| {
        Body::new(ReadAfter {
            answer,
            unread: Some((body, limit)),
        })
    })
}

/// An answer's body that reads the request's unread body once hyper lets go of it.
struct ReadAfter {
    answer: Body,
    unread: Option<(Body, usize)>,
}

impl hyper::body::Body for ReadAfter {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, axum::Error>>> {
        std::pin::Pin::new(&mut self.answer).poll_frame(context)
    }

    fn is_end_stream(&self) -> bool {
        self.answer.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.answer.size_hint()
    }
}

impl Drop for ReadAfter {
    fn drop(&mut self) {
        if let Some((body, limit)) = self.unread.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
            && let Ok(permit) = std::sync::Arc::clone(drain_slots()).try_acquire_owned()
        {
            runtime.spawn(async move {
                let _permit = permit;
                edge::drain(body, limit).await;
            });
        }
    }
}

/// The characters a path keeps unescaped in [`origin_form`]: RFC 3986's unreserved
/// characters, the sub-delimiters, `:`, `@` and `/`.
fn plain(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@/".contains(&byte)
}

/// `path` (decoded, as Starlette routes it) percent-encoded again as an origin-form target with
/// the raw `query`; `None` for a path that is not absolute (the asterisk form, `*`), or a
/// target `Uri` does not take: the request then keeps the target it came with.
pub fn origin_form(path: &str, query: &[u8]) -> Option<Uri> {
    if !path.starts_with('/') {
        return None;
    }
    let mut target = String::with_capacity(path.len() + query.len() + 1);
    for &byte in path.as_bytes() {
        if plain(byte) {
            target.push(char::from(byte));
        } else {
            target.push_str(&format!("%{byte:02X}"));
        }
    }
    if !query.is_empty() {
        target.push('?');
        target.push_str(std::str::from_utf8(query).ok()?);
    }
    Uri::try_from(target).ok()
}

/// Step 2 of the module's list, for a request the admin gate let through: `BodyLimitMiddleware`,
/// then the router. `Ok` is the request for the wired units' router (its body read, the route
/// found in its extensions); `Err` is the answer, marked for the edge's finish.
pub async fn route(request: Request) -> Result<Request, Box<Response>> {
    let Some(scope) = request.extensions().get::<CoreScope>().cloned() else {
        return Err(Box::new(internal_error(
            "a request of core mode without its scope",
        )));
    };
    let headers: Vec<(Vec<u8>, Vec<u8>)> = request
        .headers()
        .iter()
        .map(|(name, value)| (name.as_str().as_bytes().to_vec(), value.as_bytes().to_vec()))
        .collect();
    // The `Content-Length` check answers before any byte of the body is read.
    if let Err(refusal) = check_content_length(&headers, body_limit(&scope.path)) {
        return Err(Box::new(
            answer_unread(request, refusal.response(), scope.path).await,
        ));
    }
    let date = crate::core::of(&request).and_then(|core| core.clock.date().ok());
    let (parts, body) = request.into_parts();
    // `receive()` writes uvicorn's `100 Continue` for any request that asks for it; hyper writes
    // it only for a body that is not empty on HTTP/1.1, when it is first read.
    if expects_continue(&parts.headers)
        && (hyper::body::Body::is_end_stream(&body)
            || parts.version == axum::http::Version::HTTP_10)
        && let Some(interim) = parts.extensions.get::<crate::server::Interim>()
    {
        interim.send_continue();
    }
    let mut body = Watched {
        body,
        malformed: false,
    };
    let received = fastapi_compat::body::read(&scope.path, &headers, &mut body).await;
    let content = match received {
        Received::Body(content) => content,
        Received::Refused(refusal) => {
            // Read past the limit or too slowly: what is left is read after the answer, as the
            // harness's original reads it (the interim 100 went out with the first read).
            let request = Request::from_parts(parts, Body::empty());
            let answer = edge::answer(request, refusal.response(), scope.path).await;
            return Err(Box::new(after(answer, body.body, DRAIN_LIMIT)));
        }
        // A body uvicorn's parser refuses: its own 400, and the connection closed.
        Received::Disconnected if body.malformed => {
            return Err(Box::new(match date {
                Some(date) => uvicorn_400(&date),
                None => internal_error("the clock cannot be written as an HTTP date"),
            }));
        }
        // `http.disconnect`: BodyLimitMiddleware returns without an answer.
        Received::Disconnected => return Err(Box::new(disconnected())),
    };
    let request = Request::from_parts(parts, Body::from(Bytes::from(content.clone())));
    if let Some(core) = crate::core::of(&request)
        && let Some(answer) =
            super::workers::handle_admin(&core, request.method().as_str(), &scope.path, &content)
                .await
    {
        return Err(Box::new(edge::answer(request, answer, scope.path).await));
    }
    // `scope["scheme"]`: uvicorn's proxy headers (`X-Forwarded-Proto` from a trusted peer).
    let scheme = edge::scheme(&request);
    let head = Head {
        method: request.method().as_str(),
        path: &scope.path,
        query: &scope.query,
        scheme: &scheme,
        headers: &headers,
        server: None,
    };
    match Router::app().answer(&head) {
        Answer::Route { index, .. } => {
            let route = &ROUTES[index];
            let mut request = request;
            if let Some(uri) = routed_form(route.path, &scope.path, &scope.query) {
                *request.uri_mut() = uri;
            }
            request.extensions_mut().insert(Routed(route));
            Ok(request)
        }
        Answer::Response(answer) => Err(Box::new(edge::answer(request, answer, scope.path).await)),
        // `query_string.decode()` of a 307 raised: unreachable here, since hyper takes only
        // UTF-8 targets; the core leaves it unanswered as not ported.
        Answer::QueryNotUtf8 => Err(Box::new(crate::core::unproxied(request).await)),
    }
}

/// [`unread`] for an answer of `BodyLimitMiddleware` made from the `Content-Length` alone.
async fn answer_unread(
    request: Request,
    answer: starlette_compat::Response,
    route_path: String,
) -> Response {
    let (parts, body) = request.into_parts();
    let (method, headers) = (parts.method.clone(), parts.headers.clone());
    let request = Request::from_parts(parts, Body::empty());
    let response = edge::answer(request, answer, route_path).await;
    read_after(response, &method, &headers, body, DRAIN_LIMIT)
}

/// The target the wired units' router (axum) matches for a route Starlette found: the path
/// as it is, unless the route matched only without the path's final newline (Starlette's
/// `re.match` with `$` takes a path ending in `\n` for a route ending in a literal segment);
/// then without it. `None` keeps the target.
fn routed_form(template: &str, path: &str, query: &[u8]) -> Option<Uri> {
    if exact(template, path) {
        return None;
    }
    origin_form(path.strip_suffix('\n')?, query)
}

/// Whether `path` matches `template` segment by segment: a literal equal, a `{name}` any
/// segment that is not empty.
fn exact(template: &str, path: &str) -> bool {
    let mut parts = path.split('/');
    for segment in template.split('/') {
        let Some(part) = parts.next() else {
            return false;
        };
        let param = segment.starts_with('{') && segment.ends_with('}');
        if (param && part.is_empty()) || (!param && segment != part) {
            return false;
        }
    }
    parts.next().is_none()
}

/// The client went away while its body was read: nothing is written. Its body fails at once,
/// so hyper ends the connection before it writes the head it holds.
fn disconnected() -> Response {
    let mut response = Response::new(Body::new(Gone));
    *response.status_mut() = StatusCode::BAD_REQUEST;
    response
}

/// The body of [`disconnected`].
struct Gone;

impl hyper::body::Body for Gone {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, std::io::Error>>> {
        std::task::Poll::Ready(Some(Err(std::io::ErrorKind::ConnectionAborted.into())))
    }
}

/// A request body being read for `BodyLimitMiddleware`, which notes whether a failed read was
/// hyper refusing the body's framing (a chunk llhttp refuses as well) rather than the client
/// going away.
struct Watched {
    body: Body,
    malformed: bool,
}

impl hyper::body::Body for Watched {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, axum::Error>>> {
        let polled = std::pin::Pin::new(&mut self.body).poll_frame(context);
        if let std::task::Poll::Ready(Some(Err(error))) = &polled {
            self.malformed = malformed(error);
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

/// Whether a body's read failed on its framing: hyper's decoder reports what it refuses as
/// `InvalidInput` or `InvalidData`, and an early end or a broken connection otherwise.
fn malformed(error: &axum::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = source {
        if let Some(io) = error.downcast_ref::<std::io::Error>() {
            return matches!(
                io.kind(),
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData
            );
        }
        source = error.source();
    }
    false
}

fn internal_error(problem: &str) -> Response {
    crate::log::log!("core: {problem} (a bug of the core)");
    let mut response = Response::new(Body::from("core: internal error\n"));
    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderName;

    fn names(response: &Response) -> Vec<HeaderName> {
        response.headers().keys().cloned().collect()
    }

    #[test]
    fn a_decoded_path_goes_back_into_origin_form() {
        let uri = |path: &str, query: &str| {
            origin_form(path, query.as_bytes()).map(|uri| uri.to_string())
        };
        assert_eq!(uri("/admin", ""), Some("/admin".into()));
        assert_eq!(
            uri("/admin", "tab=users&q=%D1%84"),
            Some("/admin?tab=users&q=%D1%84".into())
        );
        assert_eq!(uri("/icons/a/b", ""), Some("/icons/a/b".into()));
        assert_eq!(uri("/icons/%", ""), Some("/icons/%25".into()));
        assert_eq!(uri("/icons/\u{fffd}", ""), Some("/icons/%EF%BF%BD".into()));
        assert_eq!(uri("/a b?#", ""), Some("/a%20b%3F%23".into()));
        assert_eq!(uri("/admin\n", ""), Some("/admin%0A".into()));
        assert_eq!(uri("*", ""), None);
        // Each decodes back to the path Starlette routes.
        for path in [
            "/icons/%",
            "/icons/\u{fffd}",
            "/a b?#",
            "/admin\n",
            "/\u{444}/x",
        ] {
            let target = origin_form(path, b"").expect(path).to_string();
            assert_eq!(
                starlette_compat::uvicorn::decode_path(target.as_bytes()).as_deref(),
                Some(path)
            );
        }
    }

    #[test]
    fn a_literal_route_found_through_the_final_newline_is_matched_without_it() {
        assert!(exact("/admin", "/admin"));
        assert!(!exact("/admin", "/admin\n"));
        assert!(exact("/icons/{name}", "/icons/x\n"));
        assert!(!exact("/icons/{name}", "/icons/"));
        assert!(!exact("/icons/{name}", "/icons/a/b"));
        assert_eq!(
            routed_form("/admin", "/admin\n", b"x=1").map(|uri| uri.to_string()),
            Some("/admin?x=1".into())
        );
        assert_eq!(routed_form("/icons/{name}", "/icons/x\n", b""), None);
    }

    #[test]
    fn uvicorn_s_400_is_written_as_send_400_response_writes_it() {
        let response = uvicorn_400("Fri, 20 Nov 2026 08:00:00 GMT");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            names(&response),
            [
                header::DATE,
                header::CONTENT_TYPE,
                header::CONTENT_LENGTH,
                header::CONNECTION
            ]
        );
        assert_eq!(response.headers()[header::CONTENT_LENGTH], "30");
    }

    #[test]
    fn only_100_continue_is_waited_for() {
        let mut headers = HeaderMap::new();
        assert!(!expects_continue(&headers));
        headers.insert(header::EXPECT, HeaderValue::from_static("100-Continue"));
        assert!(expects_continue(&headers));
        headers.insert(header::EXPECT, HeaderValue::from_static("x"));
        assert!(!expects_continue(&headers));
    }

    struct PendingBody;

    impl hyper::body::Body for PendingBody {
        type Data = Bytes;
        type Error = axum::Error;

        fn poll_frame(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, axum::Error>>> {
            std::task::Poll::Pending
        }
    }

    #[tokio::test]
    async fn read_capped_times_out_stalled_body() {
        let request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .body(Body::new(PendingBody))
            .expect("request");
        let (parts, body) = request.into_parts();
        let started = tokio::time::Instant::now();
        let result = read_capped_within(
            &parts,
            body,
            1024,
            None,
            std::time::Duration::from_millis(50),
        )
        .await;
        assert!(matches!(result, Capped::Timeout));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[tokio::test]
    async fn read_after_bounds_concurrent_drain_tasks() {
        let held = drain_slots()
            .acquire_many(u32::try_from(MAX_DRAIN_TASKS).expect("fits u32"))
            .await
            .expect("permits");
        assert_eq!(drain_slots().available_permits(), 0);
        let response = read_after(
            Response::new(Body::empty()),
            &axum::http::Method::POST,
            &HeaderMap::new(),
            Body::new(PendingBody),
            1024,
        );
        // Dropping while all drain slots are occupied drops the unread body without spawning.
        drop(response);
        assert_eq!(drain_slots().available_permits(), 0);
        drop(held);
        assert_eq!(drain_slots().available_permits(), MAX_DRAIN_TASKS);
    }
}
