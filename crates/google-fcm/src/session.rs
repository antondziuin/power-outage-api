//! The network half of `kd_google.py` / `yasno_google.py`: checkin and register3 over any HTTP
//! client that implements [`GoogleHttp`] (the original takes the provider's `httpx.AsyncClient`,
//! so the same proxy and trust store apply), `register_device`, and the MCS session `listen`
//! over any byte stream ([`listen_on`]) or the TLS socket to `mtalk.google.com:5228`
//! ([`listen`]). Request building and response handling are separate pure functions. The app's
//! own `classify_push` is passed in.

use std::borrow::Cow;
use std::future::Future;
use std::io;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use num_bigint::BigUint;
use py_json::JsonError;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::{
    self, ClientConfig, RootCertStore,
    pki_types::{CertificateDer, ServerName},
};

use super::*;

/// A POST the original sends with `httpx`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostRequest {
    pub url: String,
    /// The headers the original passes, in order (the client adds its own defaults).
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
    /// `follow_redirects=`; `None` leaves the client's default (httpx: no redirects).
    pub follow_redirects: Option<bool>,
}

/// What the client returns: the status and the raw body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub content: Vec<u8>,
}

impl HttpResponse {
    /// `response.text` for a UTF-8 (or unlabelled) body, invalid bytes replaced.
    pub fn text(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.content)
    }
}

/// The HTTP client checkin and register3 go through.
pub trait GoogleHttp {
    type Error;
    fn post(
        &self,
        request: PostRequest,
    ) -> impl Future<Output = Result<HttpResponse, Self::Error>> + Send;
}

/// Why registration failed.
#[derive(Debug)]
pub enum RegisterError<E> {
    /// `GoogleError` with its message.
    Google(String),
    /// The checkin response did not decode (`IndexError`, `struct.error`, ...).
    Proto(ProtoError),
    /// The HTTP client failed.
    Http(E),
    /// `KeyError: 'fcm_token'` (no register3 attempt was made: `attempts` was 0).
    NoToken,
}

impl<E> From<ProtoError> for RegisterError<E> {
    fn from(e: ProtoError) -> Self {
        Self::Proto(e)
    }
}

/// `text[:n]` in code points.
fn head(text: &str, n: usize) -> &str {
    text.char_indices().nth(n).map_or(text, |(i, _)| &text[..i])
}

/// Python's `str.strip()` whitespace.
pub fn py_strip(s: &str) -> &str {
    py_text::strip(s)
}

/// The checkin POST (`checkin_body` with the clock and the random generator).
pub fn checkin_request(
    app: &App,
    env: &Env,
    android_id: Option<u64>,
    sec_token: Option<u64>,
    digest: Option<&str>,
) -> PostRequest {
    PostRequest {
        url: format!("{CHECKIN_HOST}/checkin"),
        headers: vec![("Content-Type", "application/x-protobuf".into())],
        body: checkin_body(
            app,
            android_id,
            sec_token,
            digest.map(str::as_bytes),
            ((env.now_secs)() * 1000.0) as u64,
            env.randbelow,
        ),
        follow_redirects: None,
    }
}

/// The checkin response: the ids, or the original's `GoogleError`.
pub fn checkin_result<E>(response: &HttpResponse) -> Result<CheckinResponse, RegisterError<E>> {
    if response.status != 200 {
        let text = response.text();
        return Err(RegisterError::Google(format!(
            "checkin: HTTP {}: {}",
            response.status,
            head(&text, 200)
        )));
    }
    let out = parse_checkin_response(&response.content)?;
    if out.android_id.is_none() || out.security_token.is_none() {
        return Err(RegisterError::Google(
            "checkin: відповідь без android_id/security_token".into(),
        ));
    }
    Ok(out)
}

/// `checkin(http, android_id, sec_token, digest)`.
pub async fn checkin<H: GoogleHttp>(
    http: &H,
    app: &App,
    env: &Env,
    android_id: Option<u64>,
    sec_token: Option<u64>,
    digest: Option<&str>,
) -> Result<CheckinResponse, RegisterError<H::Error>> {
    let request = checkin_request(app, env, android_id, sec_token, digest);
    let response = http.post(request).await.map_err(RegisterError::Http)?;
    checkin_result(&response)
}

/// `urllib.parse.urlencode` of the form, as `httpx` sends `data=`.
pub fn form_urlencode(fields: &[(&str, String)]) -> Vec<u8> {
    let quote = |s: &str| -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                    char::from(b).to_string()
                }
                b' ' => "+".into(),
                b => format!("%{b:02X}"),
            })
            .collect()
    };
    let pairs: Vec<String> = fields
        .iter()
        .map(|(k, v)| format!("{}={}", quote(k), quote(v)))
        .collect();
    pairs.join("&").into_bytes()
}

/// The register3 POST.
pub fn register3_request(
    app: &App,
    android_id: u64,
    sec_token: u64,
    cert_sha1: &str,
) -> PostRequest {
    PostRequest {
        url: format!("{CHECKIN_HOST}/c2dm/register3"),
        headers: vec![
            (
                "Content-Type",
                "application/x-www-form-urlencoded;charset=UTF-8".into(),
            ),
            (
                "Authorization",
                format!("AidLogin {android_id}:{sec_token}"),
            ),
            (
                "User-Agent",
                "Android-GCM/1.5 (oriole AP1A.240505.004)".into(),
            ),
        ],
        body: form_urlencode(&register3_form(app, android_id, cert_sha1)),
        follow_redirects: Some(false),
    }
}

/// The register3 response: the FCM token after `token=` or `regtoken=`.
pub fn register3_result<E>(response: &HttpResponse) -> Result<String, RegisterError<E>> {
    let text = response.text();
    let text = py_strip(&text);
    let token = text
        .strip_prefix("regtoken=")
        .or_else(|| text.strip_prefix("token="));
    match token {
        Some(_) if response.status == 200 => {
            let (_, rest) = text.split_once('=').unwrap_or_default();
            Ok(py_strip(rest).to_string())
        }
        _ => Err(RegisterError::Google(format!(
            "register3: HTTP {}: {}",
            response.status,
            head(text, 200)
        ))),
    }
}

/// `register3(http, android_id, sec_token, cert_sha1)`.
pub async fn register3<H: GoogleHttp>(
    http: &H,
    app: &App,
    android_id: u64,
    sec_token: u64,
    cert_sha1: &str,
) -> Result<String, RegisterError<H::Error>> {
    let request = register3_request(app, android_id, sec_token, cert_sha1);
    let response = http.post(request).await.map_err(RegisterError::Http)?;
    register3_result(&response)
}

/// The Google device state the service keeps (`kd_meta` key `google`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GoogleState {
    pub android_id: Option<u64>,
    pub security_token: Option<u64>,
    pub digest: Option<String>,
    pub fcm_token: Option<String>,
    pub fcm_token_ts: Option<i64>,
    pub received_pids: Vec<String>,
}

impl GoogleState {
    /// `state.update(checkin_response)`.
    pub fn update(&mut self, r: CheckinResponse) {
        self.android_id = r.android_id.or(self.android_id);
        self.security_token = r.security_token.or(self.security_token);
        self.digest = r.digest.or(self.digest.take());
    }
}

/// `register_device(http, state, cert_sha1=, sleep=, attempts=)`: checkin twice when the
/// state has no device, then register3 with up to `attempts` tries on
/// `PHONE_REGISTRATION_ERROR` / `SERVICE_NOT_AVAILABLE`, sleeping 3 s doubling to 60 s and
/// checking in again between tries. Updates `state` as it goes.
pub async fn register_device<H: GoogleHttp>(
    http: &H,
    app: &App,
    env: &Env,
    state: &mut GoogleState,
    cert_sha1: Option<&str>,
    mut sleep: impl AsyncFnMut(f64),
    attempts: u32,
) -> Result<(), RegisterError<H::Error>> {
    let truthy = |v: Option<u64>| v.is_some_and(|v| v != 0);
    if !truthy(state.android_id) || !truthy(state.security_token) {
        let first = checkin(http, app, env, None, None, None).await?;
        state.update(first);
        let second = checkin(
            http,
            app,
            env,
            state.android_id,
            state.security_token,
            state.digest.as_deref(),
        )
        .await?;
        state.update(second);
    }
    if state.fcm_token.as_deref().is_some_and(|t| !t.is_empty()) {
        return Ok(());
    }
    let cert = cert_sha1.filter(|c| !c.is_empty()).unwrap_or(app.cert_sha1);
    let mut delay = 3.0_f64;
    for attempt in 0..attempts {
        let (aid, token) = (
            state.android_id.unwrap_or(0),
            state.security_token.unwrap_or(0),
        );
        match register3(http, app, aid, token, cert).await {
            Ok(fcm) => {
                state.fcm_token = Some(fcm);
                break;
            }
            Err(RegisterError::Google(message)) => {
                let transient = message.contains("PHONE_REGISTRATION_ERROR")
                    || message.contains("SERVICE_NOT_AVAILABLE");
                if attempt + 1 >= attempts || !transient {
                    return Err(RegisterError::Google(message));
                }
                sleep(delay).await;
                delay = (delay * 2.0).min(60.0);
                let fresh = checkin(
                    http,
                    app,
                    env,
                    state.android_id,
                    state.security_token,
                    state.digest.as_deref(),
                )
                .await?;
                state.update(fresh);
            }
            Err(other) => return Err(other),
        }
    }
    state.fcm_token_ts = Some((env.now_secs)() as i64);
    if state.fcm_token.is_none() {
        return Err(RegisterError::NoToken);
    }
    Ok(())
}

// ---------- MCS ----------

/// Why the MCS session ended.
#[derive(Debug)]
pub enum ListenError<E> {
    /// `ConnectionError("MCS: з'єднання закрито")`: the stream ended inside a read.
    Closed,
    /// `TimeoutError`: connect, the version byte or a payload took longer than `timeout`.
    Timeout,
    /// Any other socket or TLS error.
    Io(io::Error),
    /// `GoogleError` with its message.
    Google(String),
    /// A frame that did not decode.
    Proto(ProtoError),
    /// `RecursionError` from the `notification` JSON of a push.
    Json(JsonError),
    /// `KeyError`: the state has no `android_id` or `security_token`.
    MissingState(&'static str),
    /// `on_push` failed; the push was not acknowledged.
    Push(E),
}

impl<E> From<io::Error> for ListenError<E> {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            Self::Closed
        } else {
            Self::Io(e)
        }
    }
}

impl<E> From<ProtoError> for ListenError<E> {
    fn from(e: ProtoError) -> Self {
        Self::Proto(e)
    }
}

/// The idle time after which the client sends a heartbeat ping.
pub const HEARTBEAT_IDLE: Duration = Duration::from_secs(270);
pub const MAX_MCS_VARINT_BYTES: usize = 10;
pub const MAX_MCS_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// A frame header read that survives the heartbeat timeout (the shielded `header_task`).
#[derive(Default)]
struct Header {
    tag: Option<u8>,
    length: Vec<u8>,
}

fn varint_biguint(digits: &[u8]) -> BigUint {
    let mut limbs: Vec<u32> = Vec::with_capacity(digits.len() / 4 + 1);
    let mut acc: u64 = 0;
    let mut bits: u32 = 0;
    for &d in digits {
        acc |= u64::from(d & 0x7F) << bits;
        bits += 7;
        if bits >= 32 {
            limbs.push(acc as u32);
            acc >>= 32;
            bits -= 32;
        }
    }
    if acc > 0 {
        limbs.push(acc as u32);
    }
    BigUint::new(limbs)
}

impl Header {
    /// Reads one byte at a time (cancel safe): `(tag, length)` once complete.
    async fn read<S: AsyncRead + Unpin>(&mut self, stream: &mut S) -> io::Result<(u8, BigUint)> {
        loop {
            let mut byte = [0u8; 1];
            if stream.read(&mut byte).await? == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let Some(tag) = self.tag else {
                self.tag = Some(byte[0]);
                continue;
            };
            self.length.push(byte[0] & 0x7F);
            if self.length.len() > MAX_MCS_VARINT_BYTES && byte[0] & 0x80 != 0 {
                *self = Self::default();
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MCS: varint header too long",
                ));
            }
            if byte[0] & 0x80 == 0 {
                let length = varint_biguint(&self.length);
                *self = Self::default();
                return Ok((tag, length));
            }
        }
    }
}

/// `reader.readexactly(n)`: reads as the bytes arrive, so a huge length only fails at EOF
/// unless actual streamed bytes exceed [`MAX_MCS_FRAME_BYTES`].
async fn read_exact<S: AsyncRead + Unpin>(stream: &mut S, n: &BigUint) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    while BigUint::from(out.len()) < *n {
        let want = (n - BigUint::from(out.len()))
            .to_usize()
            .unwrap_or(usize::MAX)
            .min(chunk.len());
        let got = stream.read(&mut chunk[..want]).await?;
        if got == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if out.len() + got > MAX_MCS_FRAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MCS: frame exceeds maximum size",
            ));
        }
        out.extend_from_slice(&chunk[..got]);
    }
    Ok(out)
}

async fn with_timeout<T, E>(
    limit: Duration,
    f: impl Future<Output = io::Result<T>>,
) -> Result<T, ListenError<E>> {
    match tokio::time::timeout(limit, f).await {
        Ok(r) => r.map_err(ListenError::from),
        Err(_) => Err(ListenError::Timeout),
    }
}

async fn send<S: AsyncWrite + Unpin>(stream: &mut S, frame: &[u8]) -> io::Result<()> {
    stream.write_all(frame).await?;
    stream.flush().await
}

/// `listen` on a connected stream: logs in, then handles frames until `stop()` is true at the
/// top of the loop or the session fails. A push is acknowledged only after `on_push` succeeds;
/// the last 100 persistent ids are kept in `state.received_pids`. The stream is shut down
/// whatever the outcome.
pub async fn listen_on<S, E, P>(
    mut stream: S,
    state: &mut GoogleState,
    classify: impl FnMut(&DataMessage) -> Result<P, JsonError>,
    on_push: impl AsyncFnMut(P) -> Result<(), E>,
    stop: impl Fn() -> bool,
    timeout: Duration,
) -> Result<(), ListenError<E>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let result = session(&mut stream, state, classify, on_push, stop, timeout).await;
    let _ = stream.shutdown().await;
    result
}

async fn session<S, E, P>(
    stream: &mut S,
    state: &mut GoogleState,
    mut classify: impl FnMut(&DataMessage) -> Result<P, JsonError>,
    mut on_push: impl AsyncFnMut(P) -> Result<(), E>,
    stop: impl Fn() -> bool,
    timeout: Duration,
) -> Result<(), ListenError<E>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut received = state.received_pids.clone();
    let aid = state
        .android_id
        .ok_or(ListenError::MissingState("android_id"))?;
    let token = state
        .security_token
        .ok_or(ListenError::MissingState("security_token"))?;
    let mut login = vec![MCS_VERSION];
    login.extend(login_body(aid, token, &received));
    send(stream, &login).await?;
    let version = with_timeout(timeout, stream.read_u8()).await?;
    if version != 0 && version != MCS_VERSION {
        return Err(ListenError::Google(format!(
            "MCS: неочікуваний байт версії {version}"
        )));
    }
    let mut stream_id: u64 = 0;
    let mut header = Header::default();
    while !stop() {
        let (tag, length) = match tokio::time::timeout(HEARTBEAT_IDLE, header.read(stream)).await {
            Ok(r) => r?,
            Err(_) => {
                send(stream, &encode_frame(TAG_PING, &pvar(2, stream_id))).await?;
                continue;
            }
        };
        let payload = if Zero::is_zero(&length) {
            Vec::new()
        } else {
            with_timeout(timeout, read_exact(stream, &length)).await?
        };
        stream_id += 1;
        match tag {
            TAG_LOGIN_OK => {
                for field in pdecode(&payload) {
                    if field?.is(3) {
                        let shown = bytes_repr(&payload[..payload.len().min(200)]);
                        return Err(ListenError::Google(format!(
                            "MCS: логін відхилений: {shown}"
                        )));
                    }
                }
            }
            TAG_DATA => {
                let message = parse_data_message(&payload)?;
                let pid = message.get("persistent_id").unwrap_or_default().to_string();
                let push = classify(&message).map_err(ListenError::Json)?;
                on_push(push).await.map_err(ListenError::Push)?;
                if !pid.is_empty() {
                    received.push(pid);
                    let excess = received.len().saturating_sub(100);
                    received.drain(..excess);
                    state.received_pids = received.clone();
                }
                send(
                    stream,
                    &encode_frame(TAG_IQ, &stream_ack_payload(stream_id)),
                )
                .await?;
            }
            TAG_PING => send(stream, &encode_frame(TAG_ACK, &pvar(2, stream_id))).await?,
            TAG_CLOSE => {
                let shown = bytes_repr(&payload[..payload.len().min(100)]);
                return Err(ListenError::Google(format!(
                    "MCS: сервер закрив сесію: {shown}"
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Cached native root certificates loaded once per process so async callers do not rescan OS
/// certificate directories on every TLS context construction or MCS reconnect.
pub fn native_root_certs() -> &'static [CertificateDer<'static>] {
    static NATIVE: OnceLock<Vec<CertificateDer<'static>>> = OnceLock::new();
    NATIVE.get_or_init(|| rustls_native_certs::load_native_certs().certs)
}

/// `ssl.create_default_context()`: TLS 1.2 or later, the operating system's trust store.
pub fn default_tls_config() -> io::Result<Arc<ClientConfig>> {
    static DEFAULT: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    if let Some(config) = DEFAULT.get() {
        return Ok(config.clone());
    }
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(native_root_certs().iter().cloned());
    let config = tls_config(roots)?;
    let _ = DEFAULT.set(config.clone());
    Ok(config)
}

/// A client configuration (ring provider, TLS 1.2 and 1.3) trusting `roots`.
pub fn tls_config(roots: RootCertStore) -> io::Result<Arc<ClientConfig>> {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// `asyncio.open_connection(host, port, ssl=config, server_hostname=host)`, through the outbound
/// guard (net-guard, ADR-033 D18; a refused lookup is the `gaierror` hermetic.py raises).
pub async fn connect(
    host: &str,
    port: u16,
    config: Arc<ClientConfig>,
) -> io::Result<TlsStream<TcpStream>> {
    let name = ServerName::try_from(host.to_string()).map_err(io::Error::other)?;
    let tcp = net_guard::connect_host(host, port).await?;
    tokio_rustls::TlsConnector::from(config)
        .connect(name, tcp)
        .await
}

/// `listen(state, on_push, stop, timeout=)`: the MCS session on `mtalk.google.com:5228`, never
/// through a proxy, connected within `timeout`.
pub async fn listen<E, P>(
    state: &mut GoogleState,
    classify: impl FnMut(&DataMessage) -> Result<P, JsonError>,
    on_push: impl AsyncFnMut(P) -> Result<(), E>,
    stop: impl Fn() -> bool,
    timeout: Duration,
) -> Result<(), ListenError<E>> {
    let config = default_tls_config()?;
    let stream = with_timeout(timeout, connect(MCS_HOST, MCS_PORT, config)).await?;
    listen_on(stream, state, classify, on_push, stop, timeout).await
}
