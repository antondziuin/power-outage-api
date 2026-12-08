//! The network under the transports: a stream with httpcore's per-operation timeouts and
//! exceptions, the TCP backend (`AnyIOBackend`), TLS (`start_tls`), the HTTP/1.1 exchange of
//! httpcore over h11 0.16, and the keep-alive pool.

use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use super::config::Timeouts;
use super::error::ProxyError;
use super::http::{BoxFuture, HeaderList, Response, from_latin1, latin1};

/// `log.<level>(message)` on the `dtek.proxy` logger; levels are `"INFO"` and `"WARNING"`.
pub type LogFn = Arc<dyn Fn(&str, String) + Send + Sync>;

/// The `log` crate, target `dtek.proxy`.
pub fn default_log() -> LogFn {
    Arc::new(|level: &str, message: String| match level {
        "WARNING" => log::warn!(target: "dtek.proxy", "{message}"),
        "INFO" => log::info!(target: "dtek.proxy", "{message}"),
        _ => log::debug!(target: "dtek.proxy", "{message}"),
    })
}

/// A byte stream a connection runs over (TCP, or TLS over it).
pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// `AsyncNetworkStream`: reads and writes with a timeout each, httpcore's exceptions.
pub struct Conn {
    io: Box<dyn Io>,
    /// Bytes received but not used by the last response (h11's receive buffer).
    pending: Vec<u8>,
}

/// `anyio.fail_after(seconds)`: a non-positive or NaN timeout expires at once, one too large
/// for a `Duration` never does.
fn duration(seconds: Option<f64>) -> Option<Duration> {
    let s = seconds?;
    if s.is_nan() || s <= 0.0 {
        return Some(Duration::ZERO);
    }
    Duration::try_from_secs_f64(s).ok()
}

async fn timed<T>(
    seconds: Option<f64>,
    fut: impl std::future::Future<Output = T>,
    timeout_class: &str,
) -> Result<T, ProxyError> {
    match duration(seconds) {
        Some(d) => tokio::time::timeout(d, fut)
            .await
            .map_err(|_| ProxyError::new(timeout_class, "")),
        None => Ok(fut.await),
    }
}

impl Conn {
    pub fn new(io: impl Io + 'static) -> Conn {
        Conn {
            io: Box::new(io),
            pending: Vec::new(),
        }
    }

    /// `stream.read(max_bytes, timeout)`: `b""` at the end of the stream.
    pub async fn read(&mut self, max: usize, timeout: Option<f64>) -> Result<Vec<u8>, ProxyError> {
        if !self.pending.is_empty() {
            let n = max.min(self.pending.len());
            return Ok(self.pending.drain(..n).collect());
        }
        let mut buf = vec![0; max];
        let n = timed(timeout, self.io.read(&mut buf), "ReadTimeout")
            .await?
            .map_err(|_| ProxyError::new("ReadError", ""))?;
        buf.truncate(n);
        Ok(buf)
    }

    /// `stream.write(buffer, timeout)`.
    pub async fn write(&mut self, data: &[u8], timeout: Option<f64>) -> Result<(), ProxyError> {
        if data.is_empty() {
            return Ok(());
        }
        let io = &mut self.io;
        let send = async move {
            io.write_all(data).await?;
            io.flush().await
        };
        timed(timeout, send, "WriteTimeout")
            .await?
            .map_err(|_| ProxyError::new("WriteError", ""))
    }

    /// `_read_exact(stream, count, timeout)`: up to `count` bytes, fewer at the end of the stream.
    pub async fn read_exact(
        &mut self,
        count: usize,
        timeout: Option<f64>,
    ) -> Result<Vec<u8>, ProxyError> {
        let mut buf = Vec::with_capacity(count);
        while buf.len() < count {
            let chunk = self.read(count - buf.len(), timeout).await?;
            if chunk.is_empty() {
                break;
            }
            buf.extend(chunk);
        }
        Ok(buf)
    }

    /// `stream.aclose()`.
    pub async fn close(&mut self) {
        let _ = self.io.shutdown().await;
    }

    /// One read of up to 64 KiB into the receive buffer (httpcore's read, then h11's
    /// `receive_data`): `false` at the end of the stream.
    async fn fill(&mut self, timeout: Option<f64>) -> Result<bool, ProxyError> {
        let mut buf = vec![0; READ_NUM_BYTES];
        let n = timed(timeout, self.io.read(&mut buf), "ReadTimeout")
            .await?
            .map_err(|_| ProxyError::new("ReadError", ""))?;
        self.pending.extend_from_slice(&buf[..n]);
        Ok(n > 0)
    }

    /// Whether the peer sent data or closed while the connection was idle (httpcore's
    /// `is_readable` check of the socket before reusing it; bytes h11 already holds do not
    /// count).
    pub fn is_readable(&mut self) -> bool {
        let mut byte = [0u8; 1];
        let mut buf = ReadBuf::new(&mut byte);
        let mut cx = Context::from_waker(Waker::noop());
        match std::pin::Pin::new(&mut self.io).poll_read(&mut cx, &mut buf) {
            Poll::Pending => false,
            Poll::Ready(Ok(())) => {
                self.pending.extend(buf.filled());
                true
            }
            Poll::Ready(Err(_)) => true,
        }
    }

    /// `stream.start_tls(ssl_context, server_hostname, timeout)`.
    pub async fn start_tls(
        self,
        config: Arc<rustls::ClientConfig>,
        server_hostname: &str,
        timeout: Option<f64>,
    ) -> Result<Conn, ProxyError> {
        if !self.pending.is_empty() {
            return Err(protocol_error("trailing data after CONNECT response"));
        }
        let name = rustls::pki_types::ServerName::try_from(server_hostname.to_string())
            .map_err(|e| ProxyError::new("ConnectError", e.to_string()))?;
        let connector = tokio_rustls::TlsConnector::from(config);
        let tls = timed(timeout, connector.connect(name, self.io), "ConnectTimeout")
            .await?
            .map_err(|e| {
                // anyio maps a closed or reset stream to ConnectError(""); a TLS error keeps its
                // text (OpenSSL's in the original, rustls's here).
                let tls_error = e.get_ref().is_some_and(|inner| inner.is::<rustls::Error>());
                ProxyError::new(
                    "ConnectError",
                    if tls_error {
                        e.to_string()
                    } else {
                        String::new()
                    },
                )
            })?;
        Ok(Conn::new(tls))
    }

    /// Unwraps the underlying `Io` stream and any unread buffered bytes (used by raw tunneling bridges).
    pub fn into_parts(self) -> (Box<dyn Io>, Vec<u8>) {
        (self.io, self.pending)
    }

    /// Reconstructs a `Conn` from an `Io` stream and already-buffered bytes.
    pub fn from_parts(io: Box<dyn Io>, pending: Vec<u8>) -> Conn {
        Conn { io, pending }
    }
}

/// Atomic wire byte counters attached to a [`NetworkBackend`] via [`CountingBackend`].
#[derive(Debug, Default)]
pub struct TrafficCounter {
    bytes_sent: std::sync::atomic::AtomicU64,
    bytes_received: std::sync::atomic::AtomicU64,
}

impl TrafficCounter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_sent(&self, n: u64) {
        self.bytes_sent
            .fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn add_received(&self, n: u64) {
        self.bytes_received
            .fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn bytes_sent(&self) -> u64 {
        self.bytes_sent.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn bytes_received(&self) -> u64 {
        self.bytes_received
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Atomically returns `(bytes_sent, bytes_received)` and resets both counters to zero.
    pub fn take_snapshot(&self) -> (u64, u64) {
        (
            self.bytes_sent
                .swap(0, std::sync::atomic::Ordering::Relaxed),
            self.bytes_received
                .swap(0, std::sync::atomic::Ordering::Relaxed),
        )
    }
}

struct CountingIo {
    inner: Box<dyn Io>,
    counter: Arc<TrafficCounter>,
}

impl AsyncRead for CountingIo {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let res = std::pin::Pin::new(&mut *self.inner).poll_read(cx, buf);
        let delta = buf.filled().len().saturating_sub(before);
        if delta > 0 {
            self.counter.add_received(delta as u64);
        }
        res
    }
}

impl AsyncWrite for CountingIo {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let res = std::pin::Pin::new(&mut *self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &res
            && *n > 0
        {
            self.counter.add_sent(*n as u64);
        }
        res
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut *self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut *self.inner).poll_shutdown(cx)
    }
}

/// Wraps any [`NetworkBackend`] to count wire bytes sent and received into a [`TrafficCounter`].
#[derive(Clone)]
pub struct CountingBackend {
    inner: Arc<dyn NetworkBackend>,
    counter: Arc<TrafficCounter>,
}

impl CountingBackend {
    pub fn new(inner: Arc<dyn NetworkBackend>, counter: Arc<TrafficCounter>) -> Self {
        CountingBackend { inner, counter }
    }

    pub fn tcp(counter: Arc<TrafficCounter>) -> Self {
        Self::new(Arc::new(TcpBackend), counter)
    }
}

impl NetworkBackend for CountingBackend {
    fn connect_tcp<'a>(
        &'a self,
        host: &'a str,
        port: u16,
        timeout: Option<f64>,
    ) -> BoxFuture<'a, Result<Conn, ProxyError>> {
        let counter = Arc::clone(&self.counter);
        Box::pin(async move {
            let conn = self.inner.connect_tcp(host, port, timeout).await?;
            let (io, pending) = conn.into_parts();
            Ok(Conn::from_parts(
                Box::new(CountingIo {
                    inner: io,
                    counter,
                }),
                pending,
            ))
        })
    }
}

/// `AsyncNetworkBackend.connect_tcp`.
pub trait NetworkBackend: Send + Sync {
    fn connect_tcp<'a>(
        &'a self,
        host: &'a str,
        port: u16,
        timeout: Option<f64>,
    ) -> BoxFuture<'a, Result<Conn, ProxyError>>;
}

/// `AnyIOBackend`: a TCP connection over tokio.
pub struct TcpBackend;

impl NetworkBackend for TcpBackend {
    fn connect_tcp<'a>(
        &'a self,
        host: &'a str,
        port: u16,
        timeout: Option<f64>,
    ) -> BoxFuture<'a, Result<Conn, ProxyError>> {
        Box::pin(async move { timed(timeout, connect_tcp(host, port), "ConnectTimeout").await? })
    }
}

/// anyio's `happy_eyeballs_delay`.
const HAPPY_EYEBALLS_DELAY: Duration = Duration::from_millis(250);

/// `anyio.connect_tcp(host, port)`: the resolved addresses with the first IPv6 one first and
/// the first IPv4 one after it, one attempt started every 250 ms (or as soon as the one before
/// it failed), the first connection kept and the other attempts cancelled. Names and
/// connections go through net-guard (ADR-033 D18); anyio hands getaddrinfo the encoded host, so
/// a refused lookup names it as bytes.
async fn connect_tcp(host: &str, port: u16) -> Result<Conn, ProxyError> {
    let found = net_guard::resolve(host, port).await.map_err(|error| {
        let text = match net_guard::refusal(&error) {
            Some(refused) => refused.text_with(&bytes_repr(host.as_bytes())),
            None if cfg!(windows) => "[Errno 11001] getaddrinfo failed".to_string(),
            None => "[Errno -2] Name or service not known".to_string(),
        };
        ProxyError::new("ConnectError", text)
    })?;
    let (mut v6, mut v4) = (false, false);
    let mut addrs: Vec<std::net::SocketAddr> = Vec::new();
    for addr in found {
        if addr.is_ipv6() && !v6 {
            v6 = true;
            addrs.insert(0, addr);
        } else if addr.is_ipv4() && !v4 && v6 {
            v4 = true;
            addrs.insert(1, addr);
        } else {
            addrs.push(addr);
        }
    }
    let connected = |stream: tokio::net::TcpStream| {
        let _ = stream.set_nodelay(true);
        Conn::new(stream)
    };
    let failed = || ProxyError::new("ConnectError", "All connection attempts failed");
    if let [addr] = addrs[..] {
        // One address: one attempt, awaited here.
        return net_guard::connect(addr)
            .await
            .map(connected)
            .map_err(|_| failed());
    }
    // Dropping the set cancels the attempts still running.
    let mut attempts = tokio::task::JoinSet::new();
    for (i, addr) in addrs.into_iter().enumerate() {
        attempts.spawn(async move { (i, net_guard::connect(addr).await) });
        let next_after = tokio::time::Instant::now() + HAPPY_EYEBALLS_DELAY;
        loop {
            match tokio::time::timeout_at(next_after, attempts.join_next()).await {
                Ok(Some(Ok((_, Ok(stream))))) => return Ok(connected(stream)),
                Ok(Some(Ok((j, Err(_))))) if j == i => break,
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
    }
    while let Some(joined) = attempts.join_next().await {
        if let Ok((_, Ok(stream))) = joined {
            return Ok(connected(stream));
        }
    }
    Err(failed())
}

/// h11's limit on an incomplete event (httpcore's `MAX_INCOMPLETE_EVENT_SIZE`).
const MAX_INCOMPLETE: usize = 100 * 1024;
const READ_NUM_BYTES: usize = 64 * 1024;

fn protocol_error(message: impl Into<String>) -> ProxyError {
    ProxyError::new("RemoteProtocolError", message)
}

/// h11's `bytearray` repr of received bytes in its error messages.
fn bytearray_repr(line: &[u8]) -> String {
    format!("bytearray({})", bytes_repr(line))
}

/// `repr(bytes)`.
fn bytes_repr(line: &[u8]) -> String {
    let mut out = String::from("b");
    let quote = if line.contains(&b'\'') && !line.contains(&b'"') {
        '"'
    } else {
        '\''
    };
    out.push(quote);
    for &b in line {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b if char::from(b) == quote => {
                out.push('\\');
                out.push(quote);
            }
            0x20..=0x7e => out.push(char::from(b)),
            _ => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out.push(quote);
    out
}

fn is_token(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

fn ows(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

/// A parsed status line and header block.
struct Head {
    status: u16,
    reason: Vec<u8>,
    version: String,
    headers: HeaderList,
}

/// h11's response head parser over complete lines (the blank line excluded).
fn parse_head(lines: &[Vec<u8>]) -> Result<Head, ProxyError> {
    let status_line = lines.first().map_or(&b""[..], Vec::as_slice);
    let bad = || {
        protocol_error(format!(
            "illegal status line: {}",
            bytearray_repr(status_line)
        ))
    };
    let rest = status_line.strip_prefix(b"HTTP/").ok_or_else(bad)?;
    if rest.len() < 7
        || !rest[0].is_ascii_digit()
        || rest[1] != b'.'
        || !rest[2].is_ascii_digit()
        || rest[3] != b' '
    {
        return Err(bad());
    }
    let code = &rest[4..7];
    if !code.iter().all(u8::is_ascii_digit) {
        return Err(bad());
    }
    let reason = match &rest[7..] {
        [] => Vec::new(),
        [b' ', tail @ ..] => tail.to_vec(),
        _ => return Err(bad()),
    };
    // h11's reason-phrase: any byte but NUL and the whitespace other than space and tab.
    if reason.iter().any(|&b| b == 0 || matches!(b, 0x0a..=0x0d)) {
        return Err(bad());
    }
    let status = u16::from(code[0] - b'0') * 100
        + u16::from(code[1] - b'0') * 10
        + u16::from(code[2] - b'0');
    let version = from_latin1(&rest[..3]);
    Ok(Head {
        status,
        reason,
        version,
        headers: parse_headers(&lines[1..])?,
    })
}

/// h11's `_decode_header_lines` and the checks its events make of `Content-Length` and
/// `Transfer-Encoding`.
fn parse_headers(lines: &[Vec<u8>]) -> Result<HeaderList, ProxyError> {
    // `_obsolete_line_fold`: a line that starts with space or tab continues the one before.
    let mut folded: Vec<Vec<u8>> = Vec::new();
    for line in lines {
        if line.first().is_some_and(|&b| ows(b)) {
            let Some(last) = folded.last_mut() else {
                return Err(protocol_error("continuation line at start of headers"));
            };
            last.push(b' ');
            last.extend(line.iter().copied().skip_while(|&b| ows(b)));
        } else {
            folded.push(line.to_vec());
        }
    }
    let mut headers: HeaderList = Vec::new();
    let (mut length, mut chunked) = (None::<Vec<u8>>, false);
    for line in &folded {
        let illegal = || protocol_error(format!("illegal header line: {}", bytearray_repr(line)));
        let colon = line.iter().position(|&b| b == b':').ok_or_else(illegal)?;
        let name = &line[..colon];
        if name.is_empty() || !name.iter().all(|&b| is_token(b)) {
            return Err(illegal());
        }
        let value = &line[colon + 1..];
        let start = value.iter().position(|&b| !ows(b)).unwrap_or(value.len());
        let end = value
            .iter()
            .rposition(|&b| !ows(b))
            .map_or(start, |e| e + 1);
        let value = &value[start..end.max(start)];
        // field-vchar: any byte but NUL and whitespace; only spaces and tabs between them.
        if value.iter().any(|&b| b == 0 || matches!(b, 0x0a..=0x0d)) {
            return Err(illegal());
        }
        let lower = name.to_ascii_lowercase();
        if lower == b"content-length" {
            let parts: Vec<Vec<u8>> = value
                .split(|&b| b == b',')
                .map(|p| {
                    p.iter()
                        .copied()
                        .skip_while(|b| b.is_ascii_whitespace())
                        .collect::<Vec<u8>>()
                })
                .map(|mut p| {
                    while p.last().is_some_and(u8::is_ascii_whitespace) {
                        p.pop();
                    }
                    p
                })
                .collect();
            if parts.iter().any(|p| *p != parts[0]) {
                return Err(protocol_error("conflicting Content-Length headers"));
            }
            let v = parts[0].clone();
            if v.is_empty() || !v.iter().all(u8::is_ascii_digit) || v.len() > 20 {
                return Err(protocol_error("bad Content-Length"));
            }
            match &length {
                None => {
                    headers.push((from_latin1(name), from_latin1(&v)));
                    length = Some(v);
                }
                Some(seen) if *seen != v => {
                    return Err(protocol_error("conflicting Content-Length headers"));
                }
                Some(_) => {}
            }
        } else if lower == b"transfer-encoding" {
            if chunked {
                return Err(protocol_error("multiple Transfer-Encoding headers"));
            }
            let v = value.to_ascii_lowercase();
            if v != b"chunked" {
                return Err(protocol_error(
                    "Only Transfer-Encoding: chunked is supported",
                ));
            }
            chunked = true;
            headers.push((from_latin1(name), from_latin1(&v)));
        } else {
            headers.push((from_latin1(name), from_latin1(value)));
        }
    }
    Ok(headers)
}

/// The comma-separated, lower-cased values of a header (h11's `get_comma_header`).
fn comma_values(headers: &[(String, String)], name: &str) -> Vec<String> {
    headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(name))
        .flat_map(|(_, v)| {
            v.split(',')
                .map(|s| s.trim_matches([' ', '\t']).to_ascii_lowercase())
                .collect::<Vec<_>>()
        })
        .filter(|s| !s.is_empty())
        .collect()
}

fn get_value(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
}

/// One HTTP/1.1 request on `conn`, as httpcore's `AsyncHTTP11Connection` sends it.
pub async fn send_request(
    conn: &mut Conn,
    method: &str,
    target: &str,
    headers: &[(String, String)],
    body: &[u8],
    timeout: &Timeouts,
) -> Result<(), ProxyError> {
    if method.is_empty() || !method.bytes().all(is_token) {
        return Err(ProxyError::new(
            "LocalProtocolError",
            format!("Illegal method {method:?}"),
        ));
    }
    if target.is_empty() || target.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err(ProxyError::new(
            "LocalProtocolError",
            format!("Illegal request target {target:?}"),
        ));
    }
    let mut head = format!("{method} {target} HTTP/1.1\r\n").into_bytes();
    let host_first = headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("host"));
    let others = headers
        .iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("host"));
    for (k, v) in host_first.chain(others) {
        let kb = latin1(k);
        if kb.is_empty() || !kb.iter().all(|&b| is_token(b)) {
            return Err(ProxyError::new(
                "LocalProtocolError",
                format!("Illegal header name {k:?}"),
            ));
        }
        let vb = latin1(v);
        if vb.iter().any(|&b| matches!(b, 0 | b'\r' | b'\n')) {
            return Err(ProxyError::new(
                "LocalProtocolError",
                "Illegal header value",
            ));
        }
        head.extend(kb);
        head.extend(b": ");
        head.extend(vb);
        head.extend(b"\r\n");
    }
    head.extend(b"\r\n");
    conn.write(&head, timeout.write).await?;
    conn.write(body, timeout.write).await
}

/// `ReceiveBuffer.maybe_extract_lines`: the lines up to the first blank one (`\n\r?\n`), each
/// without its `\r`; `Some([])` when the buffer starts with a blank line.
fn extract_lines(buf: &mut Vec<u8>) -> Option<Vec<Vec<u8>>> {
    for blank in [&b"\n"[..], b"\r\n"] {
        if buf.starts_with(blank) {
            buf.drain(..blank.len());
            return Some(Vec::new());
        }
    }
    let mut i = 0;
    let end = loop {
        let nl = i + buf[i..].iter().position(|&b| b == b'\n')?;
        if buf.get(nl + 1) == Some(&b'\n') {
            break nl + 2;
        }
        if buf.get(nl + 1..nl + 3) == Some(&b"\r\n"[..]) {
            break nl + 3;
        }
        i = nl + 1;
    };
    let out: Vec<u8> = buf.drain(..end).collect();
    let mut lines: Vec<Vec<u8>> = out
        .split(|&b| b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l).to_vec())
        .collect();
    lines.truncate(lines.len().saturating_sub(2));
    Some(lines)
}

/// `ReceiveBuffer.maybe_extract_next_line`: the bytes up to and including the first `\r\n`.
fn extract_next_line(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let at = buf.windows(2).position(|w| w == b"\r\n")?;
    Some(buf.drain(..at + 2).collect())
}

/// `ReceiveBuffer.maybe_extract_at_most(count)`.
fn extract_at_most(buf: &mut Vec<u8>, count: usize) -> Option<Vec<u8>> {
    if buf.is_empty() {
        return None;
    }
    Some(buf.drain(..count.min(buf.len())).collect())
}

/// An h11 event of the response body.
enum Event {
    Data(Vec<u8>),
    End,
}

/// h11's body readers: `ContentLengthReader`, `ChunkedReader`, `Http10Reader`.
enum Reader {
    Length { length: usize, remaining: usize },
    Chunked(Chunked),
    UntilClose,
    Done,
}

/// `ChunkedReader`'s state.
#[derive(Default)]
struct Chunked {
    in_chunk: usize,
    /// How much of the `\r\n` after a chunk is still to come.
    discard: usize,
    trailer: bool,
}

/// `chunk_header`: `[0-9A-Fa-f]{1,20}(;.*)?[ \t]*\r\n`, the size; `None` when it does not match.
fn chunk_size(line: &[u8]) -> Option<usize> {
    let body = line.strip_suffix(b"\r\n")?;
    let digits = body.iter().take_while(|b| b.is_ascii_hexdigit()).count();
    let rest = &body[digits..];
    let tail_ok = match rest.first() {
        Some(b';') => !rest.contains(&b'\n'),
        _ => rest.iter().all(|&b| ows(b)),
    };
    if digits == 0 || digits > 20 || !tail_ok {
        return None;
    }
    let size = u128::from_str_radix(&from_latin1(&body[..digits]), 16).unwrap_or(u128::MAX);
    Some(usize::try_from(size).unwrap_or(usize::MAX))
}

impl Chunked {
    fn step(&mut self, buf: &mut Vec<u8>) -> Result<Option<Event>, ProxyError> {
        if self.trailer {
            let Some(lines) = extract_lines(buf) else {
                return Ok(None);
            };
            parse_headers(&lines)?;
            return Ok(Some(Event::End));
        }
        if self.discard > 0 {
            let expected = &b"\r\n"[2 - self.discard..];
            let Some(data) = extract_at_most(buf, self.discard) else {
                return Ok(None);
            };
            if data[..] != expected[..data.len()] {
                return Err(protocol_error(format!(
                    "malformed chunk footer: {} (expected {})",
                    bytearray_repr(&data),
                    bytes_repr(expected)
                )));
            }
            self.discard -= data.len();
            if self.discard > 0 {
                return Ok(None);
            }
        }
        if self.in_chunk == 0 {
            let Some(line) = extract_next_line(buf) else {
                return Ok(None);
            };
            self.in_chunk = chunk_size(&line).ok_or_else(|| {
                protocol_error(format!("illegal chunk header: {}", bytearray_repr(&line)))
            })?;
            if self.in_chunk == 0 {
                self.trailer = true;
                return self.step(buf);
            }
        }
        let Some(data) = extract_at_most(buf, self.in_chunk) else {
            return Ok(None);
        };
        self.in_chunk -= data.len();
        if self.in_chunk == 0 {
            self.discard = 2;
        }
        Ok(Some(Event::Data(data)))
    }
}

/// How the rest of a response is read: h11's reader, whether the connection can be used again
/// afterwards, and whether the peer closed it (`_receive_buffer_closed`).
pub struct BodyReader {
    reader: Reader,
    keep_alive: bool,
    closed: bool,
}

impl BodyReader {
    /// The reader's next event; `None` is h11's `NEED_DATA`.
    fn step(&mut self, buf: &mut Vec<u8>) -> Result<Option<Event>, ProxyError> {
        Ok(match &mut self.reader {
            Reader::Done | Reader::Length { remaining: 0, .. } => Some(Event::End),
            Reader::Length { remaining, .. } => extract_at_most(buf, *remaining).map(|data| {
                *remaining -= data.len();
                Event::Data(data)
            }),
            Reader::UntilClose => extract_at_most(buf, usize::MAX).map(Event::Data),
            Reader::Chunked(chunked) => chunked.step(buf)?,
        })
    }

    /// The reader's `read_eof()`.
    fn read_eof(&self) -> Result<Event, ProxyError> {
        match self.reader {
            Reader::Length { length, remaining } => Err(protocol_error(format!(
                "peer closed connection without sending complete message body (received {} bytes, expected {length})",
                length - remaining
            ))),
            Reader::Chunked(_) => Err(protocol_error(
                "peer closed connection without sending complete message body (incomplete chunked read)",
            )),
            _ => Ok(Event::End),
        }
    }
}

/// The next piece of the body (an h11 `Data` event, as httpcore yields it), `None` at its end:
/// h11's `next_event` with httpcore's reads of 64 KiB in between.
async fn read_chunk(
    conn: &mut Conn,
    body: &mut BodyReader,
    timeout: Option<f64>,
) -> Result<Option<Vec<u8>>, ProxyError> {
    loop {
        let mut event = body.step(&mut conn.pending)?;
        if event.is_none() && conn.pending.is_empty() && body.closed {
            event = Some(body.read_eof()?);
        }
        match event {
            Some(Event::Data(data)) => return Ok(Some(data)),
            Some(Event::End) => {
                body.reader = Reader::Done;
                return Ok(None);
            }
            None if conn.pending.len() > MAX_INCOMPLETE => {
                return Err(protocol_error("Receive buffer too long"));
            }
            None if body.closed => {
                return Err(protocol_error("peer unexpectedly closed connection"));
            }
            None => body.closed = !conn.fill(timeout).await?,
        }
    }
}

/// A response head received; its body is read with [`Body`].
pub struct Received {
    pub response: Response,
    pub body: BodyReader,
}

/// Reads a response head (1xx informational responses skipped), as httpcore's
/// `_receive_response` over h11's `maybe_read_from_SEND_RESPONSE_server`.
pub async fn read_head(
    conn: &mut Conn,
    method: &str,
    request_headers: &[(String, String)],
    timeout: &Timeouts,
) -> Result<Received, ProxyError> {
    loop {
        let Some(lines) = extract_lines(&mut conn.pending) else {
            if conn.pending.first().is_some_and(|&b| b < 0x21) {
                return Err(protocol_error("illegal request line"));
            }
            if conn.pending.len() > MAX_INCOMPLETE {
                return Err(protocol_error("Receive buffer too long"));
            }
            if !conn.fill(timeout.read).await? {
                return Err(protocol_error(
                    "Server disconnected without sending a response.",
                ));
            }
            continue;
        };
        if lines.is_empty() {
            return Err(protocol_error("no response line received"));
        }
        let head = parse_head(&lines)?;
        if (100..200).contains(&head.status) && head.status != 101 {
            continue;
        }
        let chunked = head
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding"));
        let length = get_value(&head.headers, "content-length");
        let ambiguous_framing = chunked && length.is_some();
        let reader = if method == "HEAD"
            || head.status == 204
            || head.status == 304
            || (method == "CONNECT" && (200..300).contains(&head.status))
        {
            Reader::Length {
                length: 0,
                remaining: 0,
            }
        } else if chunked {
            Reader::Chunked(Chunked::default())
        } else if let Some(n) = length {
            let n = n
                .parse()
                .map_err(|_| protocol_error("bad Content-Length"))?;
            Reader::Length {
                length: n,
                remaining: n,
            }
        } else {
            Reader::UntilClose
        };
        let close = |headers: &[(String, String)]| {
            comma_values(headers, "connection")
                .iter()
                .any(|v| v == "close")
        };
        let keep_alive = !ambiguous_framing
            && !close(request_headers)
            && !close(&head.headers)
            && head.version.as_str() >= "1.1";
        return Ok(Received {
            response: Response {
                status: head.status,
                reason: Some(head.reason),
                http_version: format!("HTTP/{}", head.version),
                headers: head.headers,
                body: Vec::new(),
                body_error: None,
            },
            body: BodyReader {
                keep_alive: keep_alive && !matches!(reader, Reader::UntilClose),
                reader,
                closed: false,
            },
        });
    }
}

/// A response body still to be read: httpcore's response stream over a live connection (put
/// back into its pool at the end of the body when it can be used again, closed otherwise or
/// when dropped before), or a body a transport already holds.
pub struct Body(BodyState);

enum BodyState {
    Given {
        data: Option<Vec<u8>>,
        error: Option<ProxyError>,
    },
    Live(Box<Live>),
}

struct Live {
    conn: Conn,
    reader: BodyReader,
    timeout: Option<f64>,
    pool: Arc<Pool>,
    origin: Origin,
}

impl Body {
    /// A body already read: `data` in one piece, then `error` when reading it failed.
    pub fn given(data: Vec<u8>, error: Option<ProxyError>) -> Body {
        Body(BodyState::Given {
            data: (!data.is_empty()).then_some(data),
            error,
        })
    }

    /// The body of `received` on `conn`, read with the `read` timeout.
    pub fn live(
        conn: Conn,
        received: BodyReader,
        timeout: Option<f64>,
        pool: Arc<Pool>,
        origin: Origin,
    ) -> Body {
        Body(BodyState::Live(Box::new(Live {
            conn,
            reader: received,
            timeout,
            pool,
            origin,
        })))
    }

    /// The next piece of the body as received (`aiter_raw`), `None` at its end.
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>, ProxyError> {
        let live = match &mut self.0 {
            BodyState::Given { data, error } => {
                if let Some(data) = data.take() {
                    return Ok(Some(data));
                }
                return error.take().map_or(Ok(None), Err);
            }
            BodyState::Live(live) => live,
        };
        let outcome = read_chunk(&mut live.conn, &mut live.reader, live.timeout).await;
        if let Ok(Some(data)) = outcome {
            return Ok(Some(data));
        }
        let done = std::mem::replace(
            &mut self.0,
            BodyState::Given {
                data: None,
                error: None,
            },
        );
        if let (Ok(None), BodyState::Live(mut live)) = (&outcome, done) {
            if live.reader.keep_alive {
                live.pool.put(live.origin, live.conn);
            } else {
                live.conn.close().await;
            }
        }
        outcome
    }

    /// Default maximum body size buffered by [`Body::read_into`] (32 MiB).
    pub const DEFAULT_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

    /// The rest of the body read into `response` (`body`, and `body_error` when reading failed
    /// or exceeded [`Body::DEFAULT_MAX_BODY_BYTES`]).
    pub async fn read_into(self, response: Response) -> Response {
        self.read_into_limited(response, Self::DEFAULT_MAX_BODY_BYTES)
            .await
    }

    /// The rest of the body read into `response`, stopping with a `ReadError` in
    /// `response.body_error` once buffered bytes would exceed `max_bytes`.
    pub async fn read_into_limited(mut self, mut response: Response, max_bytes: usize) -> Response {
        loop {
            match self.next().await {
                Ok(Some(data)) => {
                    if response.body.len().saturating_add(data.len()) > max_bytes {
                        response.body_error = Some(ProxyError::new(
                            "ReadError",
                            format!("Response body exceeded maximum size of {max_bytes} bytes."),
                        ));
                        break;
                    }
                    response.body.extend(data);
                }
                Ok(None) => break,
                Err(e) => {
                    response.body_error = Some(e);
                    break;
                }
            }
        }
        response
    }
}

// The origin a pooled connection serves: scheme, host, port.
pub type Origin = (String, String, u16);

/// httpcore's keep-alive pool (`DEFAULT_LIMITS`: 20 idle connections, 5 s expiry).
#[derive(Default)]
pub struct Pool {
    idle: Mutex<Vec<(Origin, Conn, Instant)>>,
}

const MAX_KEEPALIVE: usize = 32;
const KEEPALIVE_EXPIRY: Duration = Duration::from_secs(45);

impl Pool {
    fn idle(&self) -> std::sync::MutexGuard<'_, Vec<(Origin, Conn, Instant)>> {
        self.idle.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// An idle connection to `origin` that has not expired and was not closed by the peer.
    pub fn take(&self, origin: &Origin) -> Option<Conn> {
        let mut idle = self.idle();
        idle.retain_mut(|(_, conn, since)| {
            since.elapsed() <= KEEPALIVE_EXPIRY && !conn.is_readable()
        });
        let at = idle.iter().position(|(o, _, _)| o == origin)?;
        Some(idle.remove(at).1)
    }

    pub fn put(&self, origin: Origin, conn: Conn) {
        let mut idle = self.idle();
        if idle.len() >= MAX_KEEPALIVE {
            idle.remove(0);
        }
        idle.push((origin, conn, Instant::now()));
    }

    pub fn clear(&self) {
        self.idle().clear();
    }
}
