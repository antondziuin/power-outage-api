//! The production HTTP clients of core mode (routes plan slice C1): the seams the unit crates
//! leave to their host, written over proxy-rs and http-client-rs, whose connectors go through the
//! outbound guard (net-guard, ADR-033 D18). Each is the `httpx.AsyncClient` the original builds:
//!
//! * [`LookupClient`]: `KyivGroupLookup._client()` (app/group_lookup.py:285-290), the `H` of
//!   `SourceService<H>`;
//! * [`KdIo`]: the I/O of `KdService` (app/kd_service.py, app/kd_client.py:83-88,
//!   app/kd_google.py): Kyiv Digital, Google checkin and register3, the push webhook and the MCS
//!   connection;
//! * [`YasnoHost`]: the host of `YasnoService` (app/yasno_service.py, app/yasno_client.py:118-127,
//!   app/yasno_google.py:521-528);
//! * [`TelegramWire`]: the wire transport of `TelegramSender` (app/notification_delivery.py:33-58,
//!   80-85), `httpx.AsyncHTTPTransport(retries=0)`.
//!
//! Every wall-clock read goes through the core's [`Clock`] (`POWER_TEST_NOW`, ADR-020).

use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

use config_rs::port::api::Settings;
use google_fcm::{HttpResponse, PostRequest};
use group_lookup_rs::port::api::{LookupBody, LookupHttp, LookupRequest, LookupResponse};
use kd_client_rs::port::api::{KdRequest, KdResponse};
use notification_delivery_rs::port::api::{
    ConnectionFailed, ResponseBody, TelegramHttp, TelegramRequest, TelegramResponse,
};
use proxy_rs::port::api::{
    Body, ClientStream, ContentDecoder, DirectTransport, ProxyClient, ProxyError, Request,
    Response as WireResponse, Timeouts, Transport, Url, Verify,
};
use py_value::{PyError, PyValue};
use service_rs::port::api::SourceService;
use yasno_client_rs::port::api::{HttpxClient, MetaStore, YasnoClient};
use yasno_db_rs::port::api::YasnoStore;
use yasno_service_rs::port::api::{Failure, Meta, OnPush};

use crate::edge::Clock;

/// `httpx.Timeout(seconds)`: every timeout the same.
pub fn timeouts(seconds: f64) -> Timeouts {
    Timeouts {
        connect: Some(seconds),
        read: Some(seconds),
        write: Some(seconds),
        pool: Some(seconds),
    }
}

/// `datetime.now(timezone.utc)` at the core's clock.
pub fn utc_clock(clock: Clock) -> db_rs::port::api::Clock {
    Arc::new(move || {
        jiff::Timestamp::from_nanosecond(i128::from(clock.now_ns()))
            .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
    })
}

/// `asyncio.sleep(seconds)`: a negative time is no wait, one too long for a `Duration` (or not a
/// number) never ends.
pub async fn sleep(seconds: f64) {
    match Duration::try_from_secs_f64(seconds.max(0.0)) {
        Ok(duration) => tokio::time::sleep(duration).await,
        Err(_) => std::future::pending().await,
    }
}

/// The `OSError` subclass Python raises for an I/O error of a socket or a TLS handshake.
fn os_error(error: &std::io::Error) -> PyError {
    use std::io::ErrorKind as K;
    let class = match error.kind() {
        K::ConnectionRefused => "ConnectionRefusedError",
        K::ConnectionReset => "ConnectionResetError",
        K::ConnectionAborted => "ConnectionAbortedError",
        K::TimedOut => "TimeoutError",
        _ => "OSError",
    };
    PyError::new(class, error.to_string())
}

/// `asyncio.wait_for(asyncio.open_connection(host, port, ssl=ssl.create_default_context(),
/// server_hostname=host), timeout)`, through google-fcm's guarded connector.
async fn open_tls(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>, PyError> {
    let config = google_fcm::default_tls_config().map_err(|e| os_error(&e))?;
    match tokio::time::timeout(timeout, google_fcm::connect(host, port, config)).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(error)) => Err(os_error(&error)),
        Err(_) => Err(PyError::new("TimeoutError", "")),
    }
}

/// A client over `transport` as `httpx.AsyncClient(timeout=..., headers=headers,
/// follow_redirects=False)` builds it.
fn client(
    transport: Arc<dyn Transport>,
    headers: Option<&[(String, String)]>,
    seconds: f64,
    clock: Clock,
) -> ProxyClient {
    ProxyClient::new(transport, headers, timeouts(seconds), false)
        .with_clock(super::clocks::whole_seconds(clock))
}

/// The transport of `httpx.AsyncClient(verify=verify, **provider_http_options(settings,
/// trust_env=trust_env))`.
fn provider_transport(
    settings: &Settings,
    verify: Verify,
    trust_env: bool,
) -> Result<Arc<dyn Transport>, ProxyError> {
    http_client_rs::port::api::provider_http_options(Some(settings), None, trust_env)?
        .transport(verify)
}

/// The headers of a [`ClientStream`] as py-httpx reads them.
fn py_headers(status: u16, headers: &[(String, String)]) -> py_httpx::Headers {
    WireResponse::new(status, headers.to_vec(), Vec::new()).py_headers()
}

// ---------- the Kyiv group lookup ----------

/// The settings the lookup's client reads: `self.settings` of `KyivGroupLookup`, which
/// `SourceService.update_proxy` replaces. Until the service exists, the settings it was built
/// with.
#[derive(Clone)]
pub struct LookupClient {
    initial: Arc<Settings>,
    clock: Clock,
    service: Arc<OnceLock<Weak<SourceService<LookupClient>>>>,
}

impl LookupClient {
    /// A client, and a handle to it for [`LookupClient::attach`] once the service exists.
    pub fn new(settings: Arc<Settings>, clock: Clock) -> LookupClient {
        LookupClient {
            initial: settings,
            clock,
            service: Arc::new(OnceLock::new()),
        }
    }

    /// Points the client at the service's settings once the service exists.
    pub fn attach(&self, service: &Arc<SourceService<LookupClient>>) {
        let _ = self.service.set(Arc::downgrade(service));
    }

    fn settings(&self) -> Arc<Settings> {
        match self.service.get().and_then(Weak::upgrade) {
            Some(service) => service.settings(),
            None => Arc::clone(&self.initial),
        }
    }
}

/// `response.aiter_bytes()` of a lookup response.
pub struct LookupStream(ClientStream);

impl LookupBody for LookupStream {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, (String, String)> {
        self.0
            .next_bytes(None)
            .await
            .map_err(|e| (e.class, e.message))
    }
}

/// `KyivGroupLookup`'s `LOOKUP_TIMEOUT_SECONDS`.
const LOOKUP_TIMEOUT: f64 = 15.0;

impl LookupHttp for LookupClient {
    type Body = LookupStream;

    /// `httpx.AsyncClient(timeout=15, follow_redirects=False, headers=CLIENT_HEADERS,
    /// **provider_http_options(self.settings, trust_env=False)).stream("GET", url)`; the
    /// default certificate check (`verify=True`).
    fn get(
        &self,
        request: LookupRequest,
    ) -> impl Future<Output = Result<LookupResponse<LookupStream>, (String, String)>> + Send {
        let (settings, clock) = (self.settings(), self.clock);
        async move {
            let fail = |e: ProxyError| (e.class, e.message);
            let transport = provider_transport(&settings, Verify::Default, false).map_err(fail)?;
            let client = client(transport, Some(&request.headers), LOOKUP_TIMEOUT, clock);
            let stream = client
                .stream("GET", &request.url, None, None)
                .await
                .map_err(fail)?;
            Ok(LookupResponse {
                status: i64::from(stream.status),
                reason: Some(stream.reason_phrase.clone().into_bytes()),
                headers: py_headers(stream.status, &stream.headers),
                body: LookupStream(stream),
            })
        }
    }
}

// ---------- Kyiv Digital ----------

/// The I/O of `KdService`: one `httpx.AsyncClient(timeout=settings.request_timeout,
/// verify=build_tls_context(settings.kd_ca_bundle), **provider_http_options(settings))`, made
/// on first use and again after `close`, shared by the API, Google's checkin and register3 and
/// the push webhook; the MCS connection; `asyncio.sleep`; `uuid.uuid4()`; the core's clock.
pub struct KdIo {
    settings: Arc<Settings>,
    clock: Clock,
    client: Mutex<Option<Arc<ProxyClient>>>,
}

impl KdIo {
    pub fn new(settings: Arc<Settings>, clock: Clock) -> KdIo {
        KdIo {
            settings,
            clock,
            client: Mutex::new(None),
        }
    }

    fn client(&self) -> Result<Arc<ProxyClient>, PyError> {
        let mut slot = self.client.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(client) = slot.as_ref() {
            return Ok(Arc::clone(client));
        }
        // `build_tls_context` logs a bundle it cannot load and goes on without it.
        let verify = kd_client_rs::port::api::build_tls_context(&self.settings.kd_ca_bundle)
            .map_or(Verify::Default, Verify::Config);
        let transport = provider_transport(&self.settings, verify, true).map_err(py)?;
        let seconds = self.settings.request_timeout;
        let made = Arc::new(client(transport, None, seconds, self.clock));
        *slot = Some(Arc::clone(&made));
        Ok(made)
    }

    /// The client with another timeout or redirect rule (`post(..., timeout=,
    /// follow_redirects=)`): the same transport, headers and pool.
    fn variant(&self, seconds: Option<f64>, follow: Option<bool>) -> Result<ProxyClient, PyError> {
        let base = self.client()?;
        let timeout = seconds.map_or(base.timeout, timeouts);
        let follow = follow.unwrap_or(base.follow_redirects);
        let headers = base.headers.clone();
        Ok(
            ProxyClient::new(Arc::clone(&base.transport), Some(&headers), timeout, follow)
                .with_clock(super::clocks::whole_seconds(self.clock)),
        )
    }
}

/// The headers of `json=`: the call's own, then `Content-Type` as httpx adds it.
fn json_headers(mut headers: Vec<(String, String)>) -> Vec<(String, String)> {
    if !headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("Content-Type"))
    {
        headers.push(("Content-Type".into(), "application/json".into()));
    }
    headers
}

/// A [`ProxyError`] passed on as the `httpx` exception it stands for.
fn py(e: ProxyError) -> PyError {
    PyError::new(
        address_service_rs::port::api::class_name(&e.class),
        e.message,
    )
}

impl kd_service_rs::port::api::Io for KdIo {
    type Stream = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

    async fn request(&self, request: KdRequest) -> Result<KdResponse, PyError> {
        let body = request.body().transpose()?;
        let url = match &request.params {
            Some(params) => py_httpx::with_params(&request.url, params),
            None => request.url.clone(),
        };
        let headers = match body {
            Some(_) => json_headers(request.headers.clone()),
            None => request.headers.clone(),
        };
        let client = self.client()?;
        let response = client
            .request(&request.method, &url, Some(&headers), body)
            .await
            .map_err(py)?;
        Ok(KdResponse {
            status: i64::from(response.status),
            headers: response.py_headers(),
            content: response.content,
        })
    }

    async fn post(&self, request: PostRequest) -> Result<HttpResponse, PyError> {
        let client = self.variant(None, request.follow_redirects)?;
        let headers: Vec<(String, String)> = request
            .headers
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect();
        let response = client
            .request("POST", &request.url, Some(&headers), Some(request.body))
            .await
            .map_err(py)?;
        Ok(HttpResponse {
            status: response.status,
            content: response.content,
        })
    }

    async fn webhook(&self, url: &str, body: Vec<u8>) -> Result<(), PyError> {
        let client = self.variant(Some(10.0), None)?;
        let headers = json_headers(Vec::new());
        client
            .request("POST", url, Some(&headers), Some(body))
            .await
            .map(drop)
            .map_err(py)
    }

    async fn close(&self) {
        let client = self
            .client
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(client) = client {
            client.transport.close();
        }
    }

    async fn connect(
        &self,
        host: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<Self::Stream, PyError> {
        open_tls(host, port, timeout).await
    }

    async fn sleep(&self, secs: f64) {
        sleep(secs).await;
    }

    fn uuid4(&self) -> Result<String, PyError> {
        kd_service_rs::port::api::os_uuid4()
    }

    fn clock(&self) -> db_rs::port::api::Clock {
        utc_clock(self.clock)
    }

    fn google_env(&self) -> google_fcm::Env {
        super::clocks::google_env()
    }
}

// ---------- YASNO ----------

/// `yasno_google.listen`'s `timeout=` (app/yasno_google.py:522).
const MCS_TIMEOUT: Duration = Duration::from_secs(30);
/// `yasno_google.register_device`'s `attempts=` (app/yasno_google.py:256).
const REGISTER_ATTEMPTS: u32 = 4;

/// The host of `YasnoService`: `YasnoClient(settings, store=store,
/// ca_bundle=settings.yasno_ca_bundle)` with its own `httpx.AsyncClient`, Google's checkin and
/// register3 and the push webhook over the same kind of client (`client._client`), the MCS
/// connection, `asyncio.sleep` and the core's clock.
pub struct YasnoHost {
    settings: Arc<Settings>,
    clock: Clock,
}

impl YasnoHost {
    pub fn new(settings: Arc<Settings>, clock: Clock) -> YasnoHost {
        YasnoHost { settings, clock }
    }

    /// An `httpx.AsyncClient` as `YasnoClient` makes it (the YASNO bundle, the provider route,
    /// `settings.request_timeout`), for the calls the original makes on `client._client`.
    fn http(&self, seconds: Option<f64>) -> Result<ProxyClient, ProxyError> {
        let verify = yasno_client_rs::port::api::build_tls_context(&self.settings.yasno_ca_bundle)
            .map_or(Verify::Default, Verify::Config);
        let transport = provider_transport(&self.settings, verify, true)?;
        let headers = yasno_client_rs::port::api::default_headers();
        let seconds = seconds.unwrap_or(self.settings.request_timeout);
        Ok(client(transport, Some(&headers), seconds, self.clock))
    }
}

/// Google's checkin and register3 over a YASNO client.
struct GoogleOverYasno(ProxyClient, Clock);

impl google_fcm::GoogleHttp for GoogleOverYasno {
    type Error = PyError;

    async fn post(&self, request: PostRequest) -> Result<HttpResponse, PyError> {
        let headers: Vec<(String, String)> = request
            .headers
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect();
        let response = match request.follow_redirects {
            Some(follow) if follow != self.0.follow_redirects => {
                let variant = ProxyClient::new(
                    Arc::clone(&self.0.transport),
                    Some(&self.0.headers),
                    self.0.timeout,
                    follow,
                )
                .with_clock(super::clocks::whole_seconds(self.1));
                variant
                    .request("POST", &request.url, Some(&headers), Some(request.body))
                    .await
            }
            _ => {
                self.0
                    .request("POST", &request.url, Some(&headers), Some(request.body))
                    .await
            }
        };
        let response = response.map_err(py)?;
        Ok(HttpResponse {
            status: response.status,
            content: response.content,
        })
    }
}

impl yasno_service_rs::port::api::Host for YasnoHost {
    type Client = yasno_service_rs::port::api::Client<HttpxClient>;

    fn client(&self, store: Arc<YasnoStore>) -> Result<Self::Client, Failure> {
        let meta: Arc<dyn MetaStore> = Arc::new(Meta(Arc::clone(&store)));
        let client = YasnoClient::from_settings((*self.settings).clone(), Some(meta), "")?
            .with_clock(super::clocks::whole_seconds(self.clock));
        Ok(yasno_service_rs::port::api::Client::new(client, store))
    }

    async fn register_device(
        &self,
        _client: &Self::Client,
        state: &mut indexmap::IndexMap<String, PyValue>,
        cert_sha1: Option<&str>,
    ) -> Result<(), Failure> {
        let http = GoogleOverYasno(self.http(None)?, self.clock);
        yasno_google_rs::port::api::state::register_device_in(
            &super::clocks::google_env(),
            &http,
            state,
            cert_sha1,
            sleep,
            REGISTER_ATTEMPTS,
        )
        .await
        .map_err(Failure::Py)
    }

    fn listen(
        &self,
        state: &mut indexmap::IndexMap<String, PyValue>,
        on_push: OnPush,
        stop: tokio::sync::watch::Receiver<bool>,
    ) -> impl Future<Output = Result<(), Failure>> + Send {
        listen_boxed(GoogleMcs, state, on_push, stop)
    }

    async fn webhook(
        &self,
        _client: &Self::Client,
        url: &str,
        event: &PyValue,
    ) -> Result<(), Failure> {
        let body = py_httpx::encode_json(event)?;
        let http = self.http(Some(10.0))?;
        let headers = json_headers(Vec::new());
        http.request("POST", url, Some(&headers), Some(body))
            .await
            .map(drop)
            .map_err(Failure::Http)
    }

    async fn sleep(&self, secs: f64) {
        sleep(secs).await;
    }

    async fn timer(&self, secs: f64) {
        sleep(secs).await;
    }

    fn clock(&self) -> db_rs::port::api::Clock {
        utc_clock(self.clock)
    }
}

/// The connection of an MCS session. A session over a stream type rustc knows only as this
/// trait's associated type is proved `Send` (as kd-service-rs's listener is); over the concrete
/// TLS stream, rustc reports a higher-ranked `Send` error inside google-fcm's session.
trait Mcs: Send + Sync + 'static {
    type Stream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static;
    fn connect(&self) -> impl Future<Output = Result<Self::Stream, PyError>> + Send;
}

/// `asyncio.open_connection(MCS_HOST, MCS_PORT, ssl=ssl.create_default_context())` within the
/// session's timeout.
struct GoogleMcs;

impl Mcs for GoogleMcs {
    type Stream = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

    fn connect(&self) -> impl Future<Output = Result<Self::Stream, PyError>> + Send {
        open_tls(google_fcm::MCS_HOST, google_fcm::MCS_PORT, MCS_TIMEOUT)
    }
}

/// The MCS session of `Host::listen`, boxed outside the trait.
fn listen_boxed<'a, M: Mcs>(
    mcs: M,
    state: &'a mut indexmap::IndexMap<String, PyValue>,
    on_push: OnPush,
    stop: tokio::sync::watch::Receiver<bool>,
) -> std::pin::Pin<Box<dyn Future<Output = Result<(), Failure>> + Send + 'a>> {
    Box::pin(async move {
        let stream = mcs.connect().await?;
        listen_mcs::<M>(stream, state, on_push, stop).await
    })
}

/// yasno-service-rs's `listen_mcs` (`yasno_google.listen` on a connected stream) in a form whose
/// future is `Send`, as `Host::listen` must be: that function's push handler is an async closure
/// that borrows the state, which rustc cannot prove `Send` for. Here the handler is a plain
/// closure over shared copies; the state the caller gave gets `received_pids` back after each
/// push and when the session ends, also when it is cancelled (`MirrorBack`), so the caller's
/// `finally` saves what the original saves.
async fn listen_mcs<M: Mcs>(
    mut stream: M::Stream,
    state: &mut indexmap::IndexMap<String, PyValue>,
    on_push: OnPush,
    stop: tokio::sync::watch::Receiver<bool>,
) -> Result<(), Failure> {
    use tokio::io::AsyncWriteExt as _;
    use yasno_google_rs::port::api as yg;
    let mut device = match yg::state::listen_state(state) {
        Ok(device) => device,
        Err(e) => {
            let _ = stream.shutdown().await;
            return Err(e.into());
        }
    };
    let shared = Arc::new(Mutex::new((device.received_pids.clone(), state.clone())));
    let mirror = MirrorBack {
        shared: Arc::clone(&shared),
        state,
    };
    let session = Arc::new(Session::<M> {
        on_push,
        shared,
        mcs: std::marker::PhantomData,
    });
    let handle = move |push: yg::Push| {
        let session = Arc::clone(&session);
        async move {
            let pid = push.persistent_id.clone().unwrap_or_default();
            // The call's borrow of `on_push` ends before the await.
            let pushed = (session.on_push)(yg::state::push_dict(push));
            pushed.await?;
            if !pid.is_empty() {
                let mut guard = session
                    .shared
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let (received, state) = &mut *guard;
                received.push(pid);
                received.drain(..received.len().saturating_sub(100));
                let pids = received.iter().map(|p| PyValue::Str(p.clone())).collect();
                state.insert("received_pids".into(), PyValue::List(pids));
            }
            Ok::<(), Failure>(())
        }
    };
    let stopped = move || *stop.borrow();
    let env = super::clocks::google_env();
    let result = yg::listen_on_in(&env, stream, &mut device, handle, stopped, MCS_TIMEOUT)
        .await
        .map_err(listen_error);
    drop(mirror);
    result
}

/// The received ids and the caller's state, as a session updates them.
type Shared = Arc<Mutex<(Vec<String>, indexmap::IndexMap<String, PyValue>)>>;

/// What the push handler of [`listen_mcs`] shares with the session. It carries the connector's
/// type: a handler that captures only concrete types (an `Arc<dyn Fn>` among them) makes rustc
/// fail to prove the session's future `Send` ("higher-ranked lifetime error"), one whose
/// captures depend on the type parameter does not.
struct Session<M> {
    on_push: OnPush,
    shared: Shared,
    mcs: std::marker::PhantomData<fn() -> M>,
}

/// Copies the state a session updated back into the caller's when the session ends or is
/// dropped.
struct MirrorBack<'a> {
    shared: Shared,
    state: &'a mut indexmap::IndexMap<String, PyValue>,
}

impl Drop for MirrorBack<'_> {
    fn drop(&mut self) {
        let guard = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(pids) = guard.1.get("received_pids") {
            self.state.insert("received_pids".into(), pids.clone());
        }
    }
}

/// yasno-service-rs's mapping of a session's end to the original's exception.
fn listen_error(e: google_fcm::ListenError<Failure>) -> Failure {
    use google_fcm::ListenError;
    use yasno_google_rs::port::api as yg;
    let py = |class, message: String| Failure::Py(PyError::new(class, message));
    match e {
        ListenError::Closed => py("ConnectionError", "MCS: з'єднання закрито".into()),
        ListenError::Timeout => py("TimeoutError", String::new()),
        ListenError::Io(e) => py("OSError", e.to_string()),
        ListenError::Google(m) => py(yg::YASNO_ERROR, m),
        ListenError::Proto(e) => yg::state::proto_error(e).into(),
        ListenError::Json(e) => py(e.class, e.message),
        ListenError::MissingState(key) => py("KeyError", py_text::repr(key)),
        ListenError::Push(e) => e,
    }
}

// ---------- Telegram ----------

/// `TelegramSender`'s `httpx.Timeout(10)`.
const TELEGRAM_TIMEOUT: f64 = 10.0;

/// The wire transport of `_TelegramTransport`: `httpx.AsyncHTTPTransport(retries=0)`, direct,
/// with the default certificate check. Every failure is "Telegram connection failed".
pub struct TelegramWire(DirectTransport);

impl TelegramWire {
    pub fn new() -> TelegramWire {
        TelegramWire(DirectTransport::new(Verify::Default))
    }
}

impl Default for TelegramWire {
    fn default() -> Self {
        TelegramWire::new()
    }
}

/// `response.aiter_bytes()` of a Telegram answer: the body as it arrives, decoded.
pub struct TelegramBody {
    body: Body,
    decoder: ContentDecoder,
    done: bool,
}

impl ResponseBody for TelegramBody {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, ConnectionFailed> {
        loop {
            if self.done {
                return Ok(None);
            }
            match self.body.next().await.map_err(|_| ConnectionFailed)? {
                Some(raw) => {
                    let decoded = self.decoder.decode(&raw).map_err(|_| ConnectionFailed)?;
                    if !decoded.is_empty() {
                        return Ok(Some(decoded));
                    }
                }
                None => {
                    self.done = true;
                    let rest = self.decoder.flush().map_err(|_| ConnectionFailed)?;
                    if !rest.is_empty() {
                        return Ok(Some(rest));
                    }
                }
            }
        }
    }
}

impl TelegramHttp for TelegramWire {
    type Body = TelegramBody;

    async fn post(
        &self,
        request: TelegramRequest,
    ) -> Result<TelegramResponse<TelegramBody>, ConnectionFailed> {
        let url = Url::parse(&request.url).map_err(|_| ConnectionFailed)?;
        // The headers are httpx's, already in the order the client prepared them.
        let wire = Request {
            method: "POST".into(),
            url,
            headers: request.headers,
            body: request.body,
            timeout: timeouts(TELEGRAM_TIMEOUT),
        };
        let (response, body) = self
            .0
            .handle_stream(wire)
            .await
            .map_err(|_| ConnectionFailed)?;
        Ok(TelegramResponse {
            status: i64::from(response.status),
            headers: response.py_headers(),
            body: TelegramBody {
                decoder: ContentDecoder::new(&response.headers),
                body,
                done: false,
            },
        })
    }

    async fn aclose(&self) {
        self.0.close();
    }
}

#[cfg(test)]
mod tests;
