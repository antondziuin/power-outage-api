//! `accepts_gzip` and `IntegrationCompression` of app/integration_api.py:32-106: JSON answers
//! under `/api/integrations` of at least 8192 bytes get `Vary: Accept-Encoding`, and are
//! gzipped at level 5 with `mtime=0` on a blocking thread when the request accepts gzip.
//!
//! The gzip bytes are `gzip.compress(body, 5, mtime=0)` of CPython 3.13: zlib's deflate at
//! that level (windowBits 15, memLevel 8, default strategy, one `Z_FINISH` call over the whole
//! body), zlib's header with mtime 0 and the OS byte replaced by 255, then CRC-32 and the
//! length. flate2 runs stock zlib here (libz-sys, ADR-033 D2), the zlib CPython links.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use flate2::{Compress, Compression, Crc, FlushCompress, Status};
use http::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, VARY};
use http::{HeaderMap, HeaderValue, Request, Response};
use http_body::{Body, Frame, SizeHint};
use http_body_util::BodyExt;
use tower_layer::Layer;
use tower_service::Service;

use crate::BoxError;
use crate::blocking::Blocking;

/// `IntegrationCompression(prefix="/api/integrations")`.
pub const PREFIX: &str = "/api/integrations";
/// `GZIP_MINIMUM_BYTES`.
pub const GZIP_MINIMUM_BYTES: usize = 8192;
/// `GZIP_LEVEL`.
pub const GZIP_LEVEL: u32 = 5;

/// `accepts_gzip(header)`: the `Accept-Encoding` value lists `gzip`, `x-gzip` or `*` (the
/// first of these three present decides) with a quality above 0. Names and `q` are compared
/// after `str.strip()` and lower-casing, a later listing of a name replaces an earlier one, and
/// a quality `float()` cannot read is 0.
pub fn accepts_gzip(header: &str) -> bool {
    let mut qualities: Vec<(String, f64)> = Vec::new();
    for part in header.split(',') {
        let mut items = part.split(';').map(py_text::strip);
        let name = items.next().unwrap_or_default();
        let mut quality = 1.0;
        for parameter in items {
            let (key, value) = parameter.split_once('=').unwrap_or((parameter, ""));
            // `key.strip().lower() == "q"`: no character but `Q` lowers to `q`.
            if matches!(py_text::strip(key), "q" | "Q") {
                quality = py_text::parse_float(value).unwrap_or(0.0);
            }
        }
        if !name.is_empty() {
            // `qualities[name.lower()]`: only ASCII letters lower to the ASCII names asked
            // for below, so ASCII lowering decides the same.
            let name = name.to_ascii_lowercase();
            match qualities.iter_mut().find(|(n, _)| *n == name) {
                Some(entry) => entry.1 = quality,
                None => qualities.push((name, quality)),
            }
        }
    }
    for name in ["gzip", "x-gzip", "*"] {
        if let Some((_, quality)) = qualities.iter().find(|(n, _)| n == name) {
            return *quality > 0.0;
        }
    }
    false
}

/// A header value as Starlette's `Headers` gives it: the bytes decoded as latin-1.
pub fn latin1(value: &[u8]) -> String {
    value.iter().map(|&b| char::from(b)).collect()
}

/// `gzip.compress(data, level, mtime=0)` of CPython 3.13, byte for byte at levels 1-9 (more is
/// 9; the app uses 5). Level 0 is byte-identical only below 65534 bytes of input: past that,
/// zlib's stored blocks follow the output buffer, and CPython grows its buffer differently.
pub fn compress(data: &[u8], level: u32) -> io::Result<Vec<u8>> {
    let level = level.min(9);
    // zlib's gzip header: XFL 2 at level 9, 4 below level 2, else 0.
    let xfl = match level {
        9 => 2,
        0 | 1 => 4,
        _ => 0,
    };
    let mut out = Vec::with_capacity(data.len() / 4 + 64);
    out.extend_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, xfl, 255]);
    let mut deflate = Compress::new(Compression::new(level), false);
    loop {
        let consumed = usize::try_from(deflate.total_in()).unwrap_or(data.len());
        out.reserve(data.len().saturating_sub(consumed) / 2 + 4096);
        let status = deflate
            .compress_vec(
                &data[consumed.min(data.len())..],
                &mut out,
                FlushCompress::Finish,
            )
            .map_err(io::Error::other)?;
        if status == Status::StreamEnd {
            break;
        }
    }
    let mut crc = Crc::new();
    crc.update(data);
    out.extend_from_slice(&crc.sum().to_le_bytes());
    // ISIZE: the length modulo 2**32.
    out.extend_from_slice(&((data.len() & 0xffff_ffff) as u32).to_le_bytes());
    Ok(out)
}

/// Whether `path` (the raw request path) is `prefix` or below it, compared as the original
/// compares `scope["path"]`, the percent-decoded path. The prefix is ASCII and a decoded byte
/// that is not valid UTF-8 becomes U+FFFD, so comparing the decoded bytes decides the same.
pub fn under(prefix: &str, path: &str) -> bool {
    let decoded = starlette_compat::uvicorn::unquote_to_bytes(path.as_bytes());
    let prefix = prefix.as_bytes();
    decoded == prefix || (decoded.starts_with(prefix) && decoded.get(prefix.len()) == Some(&b'/'))
}

/// `MutableHeaders.add_vary_header(vary)`: the first `Vary` value with `, <vary>` appended
/// (or `vary` alone) replaces every `Vary` field, at the place of the first one.
pub fn add_vary_header(headers: &mut HeaderMap, vary: &str) {
    let value = match headers.get(VARY) {
        Some(existing) => [existing.as_bytes(), b", ", vary.as_bytes()].concat(),
        None => vary.as_bytes().to_vec(),
    };
    if let Ok(value) = HeaderValue::from_bytes(&value) {
        headers.insert(VARY, value);
    }
}

/// `IntegrationCompression` as a tower layer.
#[derive(Clone, Debug)]
pub struct IntegrationCompressionLayer {
    prefix: Arc<str>,
    blocking: Option<Blocking>,
}

impl Default for IntegrationCompressionLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl IntegrationCompressionLayer {
    /// `IntegrationCompression(app)`: prefix `/api/integrations`, compression on
    /// `tokio::task::spawn_blocking`.
    pub fn new() -> Self {
        Self::with_prefix(PREFIX)
    }

    pub fn with_prefix(prefix: &str) -> Self {
        IntegrationCompressionLayer {
            prefix: Arc::from(prefix),
            blocking: None,
        }
    }

    /// Compress on the application's tracked pool instead (`run_in_threadpool`).
    pub fn on(mut self, blocking: Blocking) -> Self {
        self.blocking = Some(blocking);
        self
    }
}

impl<S> Layer<S> for IntegrationCompressionLayer {
    type Service = IntegrationCompression<S>;

    fn layer(&self, inner: S) -> Self::Service {
        IntegrationCompression {
            inner,
            prefix: Arc::clone(&self.prefix),
            blocking: self.blocking.clone(),
        }
    }
}

/// The service [`IntegrationCompressionLayer`] makes.
#[derive(Clone, Debug)]
pub struct IntegrationCompression<S> {
    inner: S,
    prefix: Arc<str>,
    blocking: Option<Blocking>,
}

impl<S, ReqBody, ResBody> Service<Request<ReqBody>> for IntegrationCompression<S>
where
    S: Service<Request<ReqBody>, Response = Response<ResBody>>,
    S::Future: Send + 'static,
    ResBody: Body<Data = Bytes> + Send + 'static,
    ResBody::Error: Into<BoxError>,
{
    type Response = Response<CompressionBody<ResBody>>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request<ReqBody>) -> Self::Future {
        let scoped = under(&self.prefix, request.uri().path());
        // `Headers(scope=scope).get("accept-encoding", "")`: the first field.
        let compress = scoped
            && request
                .headers()
                .get(ACCEPT_ENCODING)
                .is_some_and(|value| accepts_gzip(&latin1(value.as_bytes())));
        let blocking = self.blocking.clone();
        let answer = self.inner.call(request);
        Box::pin(async move {
            let response = answer.await?;
            if !scoped {
                return Ok(response.map(CompressionBody::inner));
            }
            Ok(finish(response, compress, blocking).await)
        })
    }
}

/// The middleware's `buffered` and `_send` for one answer under the prefix.
pub async fn finish<B>(
    response: Response<B>,
    compress: bool,
    blocking: Option<Blocking>,
) -> Response<CompressionBody<B>>
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<BoxError>,
{
    let headers = response.headers();
    let json = headers
        .get(CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(b"application/json"));
    if headers.contains_key(CONTENT_ENCODING) || !json {
        return response.map(CompressionBody::inner);
    }
    let (mut parts, body) = response.into_parts();
    let mut body = match body.collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(error) => return Response::from_parts(parts, CompressionBody::failed(error.into())),
    };
    if body.len() >= GZIP_MINIMUM_BYTES {
        add_vary_header(&mut parts.headers, "Accept-Encoding");
        if compress {
            let data = body.clone();
            let task = move || compress_bytes(&data);
            let packed = match blocking {
                Some(pool) => pool.run(task).await,
                None => tokio::task::spawn_blocking(task).await,
            };
            match packed.map_err(io::Error::other).and_then(|r| r) {
                Ok(packed) => body = packed,
                Err(error) => {
                    return Response::from_parts(parts, CompressionBody::failed(error.into()));
                }
            }
            let headers = &mut parts.headers;
            headers.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            headers.insert(CONTENT_LENGTH, HeaderValue::from(body.len()));
        }
    }
    Response::from_parts(parts, CompressionBody::whole(body))
}

fn compress_bytes(data: &Bytes) -> io::Result<Bytes> {
    compress(data, GZIP_LEVEL).map(Bytes::from)
}

pin_project_lite::pin_project! {
    /// The body of an answer that passed the layer: the inner body as it was, the whole body
    /// read and maybe compressed, or the error that cut the inner body (the connection then
    /// ends without a complete answer).
    #[project = Projected]
    pub enum CompressionBody<B> {
        Inner { #[pin] body: B },
        Whole { data: Option<Bytes> },
        Failed { error: Option<BoxError> },
    }
}

impl<B> CompressionBody<B> {
    pub fn inner(body: B) -> Self {
        CompressionBody::Inner { body }
    }

    pub fn whole(data: Bytes) -> Self {
        let data = (!data.is_empty()).then_some(data);
        CompressionBody::Whole { data }
    }

    pub fn failed(error: BoxError) -> Self {
        CompressionBody::Failed { error: Some(error) }
    }
}

impl<B> Body for CompressionBody<B>
where
    B: Body<Data = Bytes>,
    B::Error: Into<BoxError>,
{
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        match self.project() {
            Projected::Inner { body } => body
                .poll_frame(cx)
                .map(|frame| frame.map(|f| f.map_err(Into::into))),
            Projected::Whole { data } => Poll::Ready(data.take().map(|d| Ok(Frame::data(d)))),
            Projected::Failed { error } => Poll::Ready(error.take().map(Err)),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            CompressionBody::Inner { body } => body.is_end_stream(),
            CompressionBody::Whole { data } => data.is_none(),
            CompressionBody::Failed { error } => error.is_none(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            CompressionBody::Inner { body } => body.size_hint(),
            CompressionBody::Whole { data } => {
                SizeHint::with_exact(data.as_ref().map_or(0, |d| d.len() as u64))
            }
            CompressionBody::Failed { .. } => SizeHint::default(),
        }
    }
}
