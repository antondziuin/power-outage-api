//! `create_proxy_client` (`proxy.py:1247`): the `httpx.AsyncClient` the callers get, with the
//! httpx 0.28 client rules it relies on (default headers, cookies, redirects, decoding).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use base64::Engine;
use flate2::{Decompress, FlushDecompress, Status};

use super::config::{ProxyConfig, Timeouts};
use super::cookies::CookieJar;
use super::error::ProxyError;
use super::http::{
    HeaderList, Request, Response, Transport, get_header, has_header, pop_header, set_header,
    update_headers,
};
use super::transports::{AutoProxyTransport, Verify};
use super::url::Url;
use super::wire::Body;

/// `httpx`'s `User-Agent`.
pub const USER_AGENT: &str = "python-httpx/0.28.1";
/// `Accept-Encoding` of the deployed venv: no brotli or zstandard in requirements.lock.txt.
pub const ACCEPT_ENCODING: &str = "gzip, deflate";
pub const MAX_REDIRECTS: usize = 20;
/// Maximum number of stacked `Content-Encoding` layers (`gzip`/`deflate`) accepted.
pub const MAX_CONTENT_ENCODINGS: usize = 2;
/// Default cap on wire and decoded response body bytes buffered by `ProxyClient` and `ContentDecoder`.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
/// Cap on intermediate redirect bodies drained while following redirects.
pub const REDIRECT_MAX_RESPONSE_BYTES: usize = 256 * 1024;

const RESPONSE_TOO_LARGE_PREFIX: &str = "Response body exceeded maximum size of ";

fn decode_too_large(limit: usize) -> ProxyError {
    ProxyError::new(
        "DecodingError",
        format!("{RESPONSE_TOO_LARGE_PREFIX}{limit} bytes."),
    )
}

fn read_too_large(limit: usize) -> ProxyError {
    ProxyError::new(
        "ReadError",
        format!("{RESPONSE_TOO_LARGE_PREFIX}{limit} bytes."),
    )
}

fn is_decode_too_large(err: &ProxyError) -> bool {
    err.class == "DecodingError" && err.message.starts_with(RESPONSE_TOO_LARGE_PREFIX)
}

/// A response as the client returns it: the body decoded (`Content-Encoding`), the URL it
/// answers and the redirect responses before it.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientResponse {
    pub status: u16,
    pub reason_phrase: String,
    pub url: Url,
    pub headers: HeaderList,
    pub content: Vec<u8>,
    pub history: Vec<(u16, Url)>,
}

impl ClientResponse {
    /// `response.text`.
    pub fn text(&self) -> String {
        py_httpx::text(&self.py_headers(), &self.content)
    }

    pub fn py_headers(&self) -> py_httpx::Headers {
        Response::new(self.status, self.headers.clone(), Vec::new()).py_headers()
    }

    /// `response.raise_for_status()`.
    pub fn raise_for_status(&self) -> Result<(), ProxyError> {
        status_error(self.status, &self.reason_phrase, &self.url, &self.headers)
    }
}

/// The response body decoded as httpx does (`gzip`, `deflate`; other codings left as they are),
/// capped at [`DEFAULT_MAX_RESPONSE_BYTES`] and at most [`MAX_CONTENT_ENCODINGS`] stacked layers.
pub fn decode_content(headers: &[(String, String)], body: &[u8]) -> Result<Vec<u8>, ProxyError> {
    decode_content_with_limit(headers, body, DEFAULT_MAX_RESPONSE_BYTES)
}

/// [`decode_content`] with an explicit decoded byte cap.
pub fn decode_content_with_limit(
    headers: &[(String, String)],
    body: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>, ProxyError> {
    let mut decoder = ContentDecoder::with_limit(headers, max_bytes);
    let mut data = decoder.decode(body)?;
    data.extend(decoder.flush()?);
    Ok(data)
}

/// httpx's decoder for a response's `Content-Encoding` (`GZipDecoder`, `DeflateDecoder`, a
/// `MultiDecoder` of them, or identity), fed the body piece by piece with a strict layer and
/// decompressed-output cap.
pub struct ContentDecoder {
    steps: Vec<Inflater>,
    max_bytes: usize,
    produced: usize,
    too_many_encodings: bool,
}

/// `zlib.decompressobj` of one coding.
struct Inflater {
    z: Decompress,
    /// `DeflateDecoder.first_attempt`: a first piece that is not zlib is read as raw deflate.
    deflate_first: bool,
    ended: bool,
    produced: usize,
}

impl ContentDecoder {
    pub fn new(headers: &[(String, String)]) -> ContentDecoder {
        Self::with_limit(headers, DEFAULT_MAX_RESPONSE_BYTES)
    }

    pub fn with_limit(headers: &[(String, String)], max_bytes: usize) -> ContentDecoder {
        let codings: Vec<String> = headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
            .flat_map(|(_, v)| {
                v.split(',')
                    .map(|s| py_text::strip(s).to_lowercase())
                    .collect::<Vec<_>>()
            })
            .filter(|c| c == "gzip" || c == "deflate")
            .collect();
        if codings.len() > MAX_CONTENT_ENCODINGS {
            return ContentDecoder {
                steps: Vec::new(),
                max_bytes,
                produced: 0,
                too_many_encodings: true,
            };
        }
        let steps = codings.iter().rev().map(|coding| Inflater {
            z: if coding == "gzip" {
                Decompress::new_gzip(15)
            } else {
                Decompress::new(true)
            },
            deflate_first: coding == "deflate",
            ended: false,
            produced: 0,
        });
        ContentDecoder {
            steps: steps.collect(),
            max_bytes,
            produced: 0,
            too_many_encodings: false,
        }
    }

    /// Rejects stacked `Content-Encoding` headers above [`MAX_CONTENT_ENCODINGS`].
    pub fn check(&self) -> Result<(), ProxyError> {
        if self.too_many_encodings {
            return Err(ProxyError::new(
                "DecodingError",
                format!("Too many Content-Encoding layers (limit {MAX_CONTENT_ENCODINGS})."),
            ));
        }
        Ok(())
    }

    /// `decoder.decode(data)`.
    pub fn decode(&mut self, data: &[u8]) -> Result<Vec<u8>, ProxyError> {
        self.check()?;
        if self.steps.is_empty() {
            let next = self.produced.saturating_add(data.len());
            if next > self.max_bytes {
                return Err(decode_too_large(self.max_bytes));
            }
            self.produced = next;
            return Ok(data.to_vec());
        }
        let mut current = data.to_vec();
        for step in &mut self.steps {
            let budget = self.max_bytes.saturating_sub(step.produced);
            current = step.decode(&current, budget, self.max_bytes)?;
        }
        let next = self.produced.saturating_add(current.len());
        if next > self.max_bytes {
            return Err(decode_too_large(self.max_bytes));
        }
        self.produced = next;
        Ok(current)
    }

    /// `decoder.flush()`: zlib's flush adds nothing to what `decode` returned; a
    /// `MultiDecoder` feeds each step an empty piece first.
    pub fn flush(&mut self) -> Result<Vec<u8>, ProxyError> {
        self.check()?;
        let mut data = Vec::new();
        if self.steps.len() > 1 {
            for step in &mut self.steps {
                let budget = self.max_bytes.saturating_sub(step.produced);
                data = step.decode(&data, budget, self.max_bytes)?;
            }
            let next = self.produced.saturating_add(data.len());
            if next > self.max_bytes {
                return Err(decode_too_large(self.max_bytes));
            }
            self.produced = next;
        }
        Ok(data)
    }
}

impl Inflater {
    fn decode(
        &mut self,
        data: &[u8],
        max_out: usize,
        total_limit: usize,
    ) -> Result<Vec<u8>, ProxyError> {
        let first = std::mem::replace(&mut self.deflate_first, false);
        let result = match self.feed(data, max_out, total_limit) {
            Err(err) if first && !is_decode_too_large(&err) => {
                self.z = Decompress::new(false);
                self.feed(data, max_out, total_limit)
            }
            other => other,
        }?;
        self.produced = self.produced.saturating_add(result.len());
        Ok(result)
    }

    /// `decompressor.decompress(data)`: stops at the end of the stream (later data is
    /// ignored), keeps a truncated stream's output, and fails as soon as decompressed bytes
    /// would exceed `max_out`.
    fn feed(
        &mut self,
        data: &[u8],
        max_out: usize,
        total_limit: usize,
    ) -> Result<Vec<u8>, ProxyError> {
        let start = self.z.total_in();
        let initial_cap = data
            .len()
            .saturating_mul(2)
            .saturating_add(64)
            .min(max_out)
            .min(65_536);
        let mut out = Vec::with_capacity(initial_cap);
        let mut scratch = [0u8; 8192];
        while !self.ended {
            let before_in = self.z.total_in();
            let before_out = self.z.total_out();
            let consumed = usize::try_from(before_in - start)
                .unwrap_or(usize::MAX)
                .min(data.len());
            let remaining = max_out.saturating_sub(out.len());
            // Probe at most 1 byte past `max_out` so exact-size streams finish cleanly
            // while any overflow trips immediately without unbounded buffering.
            let step_cap = remaining.saturating_add(1).min(scratch.len());
            let status = self.z.decompress(
                &data[consumed..],
                &mut scratch[..step_cap],
                FlushDecompress::None,
            );
            let produced = usize::try_from(self.z.total_out() - before_out).unwrap_or(0);
            if out.len().saturating_add(produced) > max_out {
                return Err(decode_too_large(total_limit));
            }
            if produced > 0 {
                out.extend_from_slice(&scratch[..produced]);
            }
            match status {
                Ok(Status::StreamEnd) => self.ended = true,
                Ok(_) if self.z.total_in() == before_in && produced == 0 => break,
                Ok(_) => {}
                Err(e) => {
                    let msg = e.message().unwrap_or("invalid stored block lengths");
                    return Err(ProxyError::new(
                        "DecodingError",
                        format!("Error -3 while decompressing data: {msg}"),
                    ));
                }
            }
        }
        Ok(out)
    }
}

/// A response whose body is still to be read (`client.stream(...)`); dropping it closes the
/// connection when the body was not read to its end.
pub struct ClientStream {
    pub status: u16,
    pub reason_phrase: String,
    pub url: Url,
    pub headers: HeaderList,
    pub history: Vec<(u16, Url)>,
    body: Body,
    decoder: ContentDecoder,
    max_response_bytes: usize,
    raw_read: usize,
    /// `ByteChunker`'s buffer, and the pieces ready to be returned.
    buffer: Vec<u8>,
    ready: VecDeque<Vec<u8>>,
    finished: bool,
}

impl ClientStream {
    fn new(
        request: &Request,
        response: Response,
        body: Body,
        history: Vec<(u16, Url)>,
        max_response_bytes: usize,
    ) -> Self {
        ClientStream {
            status: response.status,
            reason_phrase: response.reason_phrase(),
            url: request.url.clone(),
            decoder: ContentDecoder::with_limit(&response.headers, max_response_bytes),
            headers: response.headers,
            history,
            body,
            max_response_bytes,
            raw_read: 0,
            buffer: Vec::new(),
            ready: VecDeque::new(),
            finished: false,
        }
    }

    /// `response.raise_for_status()`.
    pub fn raise_for_status(&self) -> Result<(), ProxyError> {
        status_error(self.status, &self.reason_phrase, &self.url, &self.headers)
    }

    /// `response.aiter_bytes(chunk_size)`: the decoded body in pieces of `chunk_size` bytes
    /// (the last one shorter), or as each received piece decodes with `None`; `None` at the end.
    pub async fn next_bytes(
        &mut self,
        chunk_size: Option<usize>,
    ) -> Result<Option<Vec<u8>>, ProxyError> {
        self.decoder.check()?;
        loop {
            if let Some(piece) = self.ready.pop_front() {
                return Ok(Some(piece));
            }
            if self.finished {
                return Ok(None);
            }
            match self.body.next().await? {
                Some(raw) => {
                    let next_raw = self.raw_read.saturating_add(raw.len());
                    if next_raw > self.max_response_bytes {
                        return Err(read_too_large(self.max_response_bytes));
                    }
                    self.raw_read = next_raw;
                    let decoded = self.decoder.decode(&raw)?;
                    self.chunk(decoded, chunk_size);
                }
                None => {
                    let decoded = self.decoder.flush()?;
                    self.chunk(decoded, chunk_size);
                    let rest = std::mem::take(&mut self.buffer);
                    if !rest.is_empty() {
                        self.ready.push_back(rest);
                    }
                    self.finished = true;
                }
            }
        }
    }

    /// `ByteChunker.decode(content)`.
    fn chunk(&mut self, decoded: Vec<u8>, chunk_size: Option<usize>) {
        match chunk_size.filter(|&size| size > 0) {
            None if decoded.is_empty() => {}
            None => self.ready.push_back(decoded),
            Some(size) => {
                self.buffer.extend(decoded);
                if self.buffer.len() >= size {
                    let rest = self.buffer.split_off(self.buffer.len() / size * size);
                    let whole = std::mem::replace(&mut self.buffer, rest);
                    self.ready.extend(whole.chunks(size).map(<[u8]>::to_vec));
                }
            }
        }
    }

    /// `response.aread()`: the rest of the body, decoded, capped at `max_response_bytes`.
    pub async fn read(mut self) -> Result<ClientResponse, ProxyError> {
        let mut content = Vec::new();
        while let Some(piece) = self.next_bytes(None).await? {
            if content.len().saturating_add(piece.len()) > self.max_response_bytes {
                return Err(decode_too_large(self.max_response_bytes));
            }
            content.extend(piece);
        }
        Ok(ClientResponse {
            status: self.status,
            reason_phrase: self.reason_phrase,
            url: self.url,
            headers: self.headers,
            content,
            history: self.history,
        })
    }
}

/// `raise_for_status()` of a response.
fn status_error(
    status: u16,
    reason_phrase: &str,
    url: &Url,
    headers: &[(String, String)],
) -> Result<(), ProxyError> {
    let headers = Response::new(status, headers.to_vec(), Vec::new()).py_headers();
    match py_httpx::status_error(i64::from(status), reason_phrase, &url.to_string(), &headers) {
        Some(message) => Err(ProxyError::new("HTTPStatusError", message)),
        None => Ok(()),
    }
}

/// The options of `create_proxy_client`.
#[derive(Clone)]
pub struct ClientOptions {
    pub headers: Option<HeaderList>,
    pub follow_redirects: bool,
    pub verify: Verify,
    pub transport: Option<Arc<dyn Transport>>,
    pub retries: i64,
    pub retry_delay: Option<f64>,
}

impl Default for ClientOptions {
    fn default() -> Self {
        ClientOptions {
            headers: None,
            follow_redirects: true,
            verify: Verify::Default,
            transport: None,
            retries: super::config::PROXY_RETRIES,
            retry_delay: None,
        }
    }
}

/// `httpx.AsyncClient(timeout=config.timeout(), follow_redirects=..., headers=...,
/// transport=..., trust_env=False)`.
pub struct ProxyClient {
    pub headers: HeaderList,
    pub timeout: Timeouts,
    pub follow_redirects: bool,
    pub transport: Arc<dyn Transport>,
    max_response_bytes: usize,
    cookies: Mutex<CookieJar>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

/// `create_proxy_client(config, ...)`: an [`AutoProxyTransport`] unless a transport is given
/// (its construction error raised).
pub fn create_proxy_client(
    config: &ProxyConfig,
    options: ClientOptions,
) -> Result<ProxyClient, ProxyError> {
    let transport: Arc<dyn Transport> = match options.transport {
        Some(transport) => transport,
        None => Arc::new(AutoProxyTransport::new(
            config.clone(),
            options.verify.clone(),
            options.retries,
            options.retry_delay,
        )?),
    };
    Ok(ProxyClient::new(
        transport,
        options.headers.as_deref(),
        config.timeout(),
        options.follow_redirects,
    ))
}

impl ProxyClient {
    /// `httpx.AsyncClient(headers=headers, timeout=timeout, follow_redirects=...,
    /// transport=transport, trust_env=False)`: httpx's default headers updated with `headers`.
    pub fn new(
        transport: Arc<dyn Transport>,
        headers: Option<&[(String, String)]>,
        timeout: Timeouts,
        follow_redirects: bool,
    ) -> ProxyClient {
        let mut default: HeaderList = [
            ("Accept", "*/*"),
            ("Accept-Encoding", ACCEPT_ENCODING),
            ("Connection", "keep-alive"),
            ("User-Agent", USER_AGENT),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        if let Some(extra) = headers {
            update_headers(&mut default, extra);
        }
        ProxyClient {
            headers: default,
            timeout,
            follow_redirects,
            transport,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            cookies: Mutex::new(CookieJar::default()),
            clock: Arc::new(|| jiff::Timestamp::now().as_second()),
        }
    }

    /// Cap wire and decoded response body bytes read by this client.
    pub fn with_max_response_bytes(mut self, max_response_bytes: usize) -> Self {
        self.max_response_bytes = max_response_bytes;
        self
    }

    /// Read the cookie clock from `clock` (Unix seconds).
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    fn jar(&self) -> std::sync::MutexGuard<'_, CookieJar> {
        self.cookies.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `Cookies(self.cookies).set_cookie_header(request)`: the jar's `Cookie` field unless the
    /// request has one. The request's headers are ASCII, so httpx encodes the field as ASCII:
    /// a cookie with other characters raises `UnicodeEncodeError` before anything is sent.
    fn cookie_header(&self, headers: &mut HeaderList, url: &Url) -> Result<(), ProxyError> {
        let jar = self.jar();
        if jar.is_empty() || has_header(headers, "Cookie") {
            return Ok(());
        }
        if let Some(value) = jar.header_for(url, (self.clock)()) {
            if let Some(message) = py_httpx::ascii_encode_error(&value) {
                return Err(ProxyError::new("UnicodeEncodeError", message));
            }
            set_header(headers, "Cookie", &value);
        }
        Ok(())
    }

    /// `client.get(url)`.
    pub async fn get(&self, url: &str) -> Result<ClientResponse, ProxyError> {
        self.request("GET", url, None, None).await
    }

    /// `client.request(method, url, headers=headers, content=content)`.
    pub async fn request(
        &self,
        method: &str,
        url: &str,
        headers: Option<&[(String, String)]>,
        content: Option<Vec<u8>>,
    ) -> Result<ClientResponse, ProxyError> {
        self.stream(method, url, headers, content)
            .await?
            .read()
            .await
    }

    /// `client.stream(method, url, headers=headers, content=content)`: the response with its
    /// body still to be read (the bodies of the redirects followed are read).
    pub async fn stream(
        &self,
        method: &str,
        url: &str,
        headers: Option<&[(String, String)]>,
        content: Option<Vec<u8>>,
    ) -> Result<ClientStream, ProxyError> {
        let url = merge_url(Url::parse(url)?);
        let mut merged = self.headers.clone();
        if let Some(extra) = headers {
            update_headers(&mut merged, extra);
        }
        self.cookie_header(&mut merged, &url)?;
        let mut request = Request::build(method, url, merged, content, self.timeout);
        // `BasicAuth(url.username, url.password)` when either is non-empty: each part of the
        // user info percent-decoded as UTF-8 with replacement, then encoded as UTF-8.
        let (user, password) = request
            .url
            .userinfo
            .split_once(':')
            .unwrap_or((&request.url.userinfo, ""));
        let user = String::from_utf8_lossy(&unquote(user)).into_owned();
        let password = String::from_utf8_lossy(&unquote(password)).into_owned();
        if !user.is_empty() || !password.is_empty() {
            let token =
                base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
            set_header(
                &mut request.headers,
                "Authorization",
                &format!("Basic {token}"),
            );
        }
        let mut history: Vec<(u16, Url)> = Vec::new();
        loop {
            if history.len() > MAX_REDIRECTS {
                return Err(ProxyError::new(
                    "TooManyRedirects",
                    "Exceeded maximum allowed redirects.",
                ));
            }
            let (response, body) = self.transport.handle_stream(request.clone()).await?;
            self.jar()
                .extract(&request.url, &response.headers, (self.clock)());
            let redirect = [301, 302, 303, 307, 308].contains(&response.status)
                && has_header(&response.headers, "Location");
            if !redirect {
                return Ok(ClientStream::new(
                    &request,
                    response,
                    body,
                    history,
                    self.max_response_bytes,
                ));
            }
            let next = self.redirect_request(&request, &response)?;
            if !self.follow_redirects {
                return Ok(ClientStream::new(
                    &request,
                    response,
                    body,
                    history,
                    self.max_response_bytes,
                ));
            }
            let status = response.status;
            let drain_limit = self.max_response_bytes.min(REDIRECT_MAX_RESPONSE_BYTES);
            ClientStream::new(&request, response, body, Vec::new(), drain_limit)
                .read()
                .await?;
            history.push((status, request.url.clone()));
            request = next;
        }
    }

    /// `_build_redirect_request`.
    fn redirect_request(
        &self,
        request: &Request,
        response: &Response,
    ) -> Result<Request, ProxyError> {
        let status = response.status;
        let mut method = request.method.clone();
        if (status == 303 || status == 302) && method != "HEAD" {
            method = "GET".into();
        }
        if status == 301 && method == "POST" {
            method = "GET".into();
        }
        let location = get_header(&response.headers, "Location").unwrap_or_default();
        let mut url = Url::parse(&location).map_err(|e| {
            ProxyError::new(
                "RemoteProtocolError",
                format!("Invalid URL in location header: {}.", e.message),
            )
        })?;
        if !url.scheme.is_empty() && url.host.is_empty() {
            url.host = request.url.host.clone();
        }
        if !url.is_absolute() {
            url = request.url.join(&url)?;
        }
        if request
            .url
            .fragment
            .as_deref()
            .is_some_and(|f| !f.is_empty())
            && url.fragment.as_deref().is_none_or(str::is_empty)
        {
            url.fragment = request.url.fragment.clone();
        }
        let mut headers = request.headers.clone();
        let same_origin = url.scheme == request.url.scheme
            && url.host == request.url.host
            && url.port_or_default() == request.url.port_or_default();
        if !same_origin {
            let https_upgrade = request.url.host == url.host
                && request.url.scheme == "http"
                && request.url.port_or_default() == Some(80)
                && url.scheme == "https"
                && url.port_or_default() == Some(443);
            if !https_upgrade {
                pop_header(&mut headers, "Authorization");
            }
            set_header(&mut headers, "Host", &url.netloc());
        }
        let to_get = method != request.method && method == "GET";
        if to_get {
            pop_header(&mut headers, "Content-Length");
            pop_header(&mut headers, "Transfer-Encoding");
        }
        pop_header(&mut headers, "Cookie");
        self.cookie_header(&mut headers, &url)?;
        Ok(Request {
            method,
            url,
            headers,
            body: if to_get {
                Vec::new()
            } else {
                request.body.clone()
            },
            timeout: request.timeout,
        })
    }
}

/// `urllib.parse.unquote` to bytes: `%XX` sequences decoded.
pub(super) fn unquote(text: &str) -> Vec<u8> {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |x: u8| char::from(x).to_digit(16);
        if b[i] == b'%'
            && let (Some(h), Some(l)) = (
                b.get(i + 1).and_then(|&x| hex(x)),
                b.get(i + 2).and_then(|&x| hex(x)),
            )
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// `_merge_url` with the default (empty) base URL: a relative URL keeps only its path.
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
