//! The httpx transports of `proxy.py`: `Socks5hTransport`, `Socks4Transport`,
//! `HttpProxyTransport` (`proxy.py:603-1070`) and `AutoProxyTransport` (`proxy.py:1073`).

use std::sync::{Arc, Mutex, OnceLock};

use base64::Engine;
use logs_rs::port::api::ProviderRequest;

use super::config::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_READ_TIMEOUT, DEFAULT_WRITE_TIMEOUT, PROXY_RETRY_DELAY,
    ProxyConfig, ProxyFields, Timeouts,
};
use super::error::ProxyError;
use super::http::{
    BoxFuture, HeaderList, Request, Response, Transport, merge_headers, with_default_timeouts,
};
use super::socks::{BackendConfig, ResolveFn, Socks4Backend, Socks5hBackend};
use super::wire::{
    Body, Conn, LogFn, NetworkBackend, Origin, Pool, TcpBackend, default_log, read_head,
    send_request,
};

/// The `verify` argument: the TLS settings for origins reached through the proxy.
#[derive(Clone, Default)]
pub enum Verify {
    /// `True`: the Mozilla roots (certifi's bundle; webpki-roots here), HTTP/1.1 ALPN.
    #[default]
    Default,
    /// `False`: no certificate checks.
    Insecure,
    /// A prepared context.
    Config(Arc<rustls::ClientConfig>),
}

#[derive(Debug)]
struct NoVerify(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

static DEFAULT_TLS_CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
static INSECURE_TLS_CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
static DEFAULT_DIRECT_POOL: OnceLock<Arc<Pool>> = OnceLock::new();
static INSECURE_DIRECT_POOL: OnceLock<Arc<Pool>> = OnceLock::new();

impl Verify {
    /// `create_ssl_context(verify=...)` with `ssl_context.set_alpn_protocols(["http/1.1"])`.
    pub fn client_config(&self) -> Arc<rustls::ClientConfig> {
        match self {
            Verify::Config(config) => config.clone(),
            Verify::Default => Arc::clone(DEFAULT_TLS_CONFIG.get_or_init(|| {
                #[allow(deprecated)]
                let provider = Arc::new(rustls::crypto::ring::default_provider());
                let roots = rustls::RootCertStore::from_iter(
                    webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
                );
                let mut config = match rustls::ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                {
                    Ok(b) => b.with_root_certificates(roots).with_no_client_auth(),
                    Err(_) => rustls::ClientConfig::builder()
                        .with_root_certificates(rustls::RootCertStore::empty())
                        .with_no_client_auth(),
                };
                config.alpn_protocols = vec![b"http/1.1".to_vec()];
                Arc::new(config)
            })),
            Verify::Insecure => Arc::clone(INSECURE_TLS_CONFIG.get_or_init(|| {
                #[allow(deprecated)]
                let provider = Arc::new(rustls::crypto::ring::default_provider());
                let mut config = match rustls::ClientConfig::builder_with_provider(provider.clone())
                    .with_safe_default_protocol_versions()
                {
                    Ok(b) => b
                        .dangerous()
                        .with_custom_certificate_verifier(Arc::new(NoVerify(provider)))
                        .with_no_client_auth(),
                    Err(_) => return Verify::Default.client_config(),
                };
                config.alpn_protocols = vec![b"http/1.1".to_vec()];
                Arc::new(config)
            })),
        }
    }
}

/// The timeouts and endpoint of one protocol transport.
#[derive(Clone)]
pub struct ProxyEndpoint {
    pub proxy_host: String,
    pub proxy_port: u16,
    pub username: String,
    pub password: String,
    pub connect_timeout: f64,
    pub read_timeout: f64,
    pub write_timeout: f64,
    pub verify: Verify,
    /// `network_backend` (default: TCP).
    pub network_backend: Option<Arc<dyn NetworkBackend>>,
    pub log: LogFn,
}

impl ProxyEndpoint {
    /// An endpoint with the module's default timeouts.
    pub fn new(proxy_host: &str, proxy_port: u16) -> Self {
        ProxyEndpoint {
            proxy_host: proxy_host.to_string(),
            proxy_port,
            username: String::new(),
            password: String::new(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            read_timeout: DEFAULT_READ_TIMEOUT,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
            verify: Verify::Default,
            network_backend: None,
            log: default_log(),
        }
    }

    fn backend_config(&self) -> BackendConfig {
        BackendConfig {
            proxy_host: self.proxy_host.clone(),
            proxy_port: self.proxy_port,
            username: self.username.clone(),
            password: self.password.clone(),
            connect_timeout: self.connect_timeout,
            read_timeout: self.read_timeout,
            write_timeout: self.write_timeout,
            backend: self
                .network_backend
                .clone()
                .unwrap_or_else(|| Arc::new(TcpBackend)),
            log: self.log.clone(),
        }
    }

    fn timeouts(&self, request: &Request) -> Timeouts {
        with_default_timeouts(
            request.timeout,
            self.connect_timeout,
            self.read_timeout,
            self.write_timeout,
        )
    }
}

/// httpcore's origin checks, then the origin of `request`.
fn origin_of(request: &Request) -> Result<Origin, ProxyError> {
    let scheme = request.url.scheme.as_str();
    if scheme.is_empty() {
        return Err(ProxyError::new(
            "UnsupportedProtocol",
            "Request URL is missing an 'http://' or 'https://' protocol.",
        ));
    }
    if !matches!(scheme, "http" | "https" | "ws" | "wss") {
        return Err(ProxyError::new(
            "UnsupportedProtocol",
            format!("Request URL has an unsupported protocol '{scheme}://'."),
        ));
    }
    let port = request.url.port_or_default().unwrap_or(0);
    let port = u16::try_from(port)
        .map_err(|_| ProxyError::new("ConnectError", "port must be 0-65535."))?;
    Ok((scheme.to_string(), request.url.host.clone(), port))
}

/// The request line target and headers a connection sends for a request.
struct Outgoing<'a> {
    target: &'a str,
    headers: &'a HeaderList,
}

/// A request sent on a pooled or new connection: the response head, and its body to read
/// (`skip_body`: the connection closed instead).
async fn exchange(
    pool: &Arc<Pool>,
    (origin, mut conn): (Origin, Conn),
    request: &Request,
    Outgoing { target, headers }: Outgoing<'_>,
    timeouts: &Timeouts,
    skip_body: impl Fn(u16) -> bool,
) -> Result<(Response, Body), ProxyError> {
    send_request(
        &mut conn,
        &request.method,
        target,
        headers,
        &request.body,
        timeouts,
    )
    .await?;
    let received = read_head(&mut conn, &request.method, headers, timeouts).await?;
    if skip_body(received.response.status) {
        conn.close().await;
        return Ok((received.response, Body::given(Vec::new(), None)));
    }
    let body = Body::live(conn, received.body, timeouts.read, pool.clone(), origin);
    Ok((received.response, body))
}

/// `handle` over `handle_stream`: the body read into the response.
async fn read_whole(
    stream: impl Future<Output = Result<(Response, Body), ProxyError>>,
) -> Result<Response, ProxyError> {
    let (response, body) = stream.await?;
    Ok(body.read_into(response).await)
}

/// The tunnel kinds of the SOCKS transports.
#[derive(Clone)]
enum Tunnel {
    Socks5h(Socks5hBackend),
    Socks4(Socks4Backend),
}

/// `Socks5hTransport` / `Socks4Transport`: HTTP/1.1 over a SOCKS tunnel per origin.
pub struct SocksTransport {
    endpoint: ProxyEndpoint,
    tunnel: Tunnel,
    tls: Arc<rustls::ClientConfig>,
    pool: Arc<Pool>,
}

/// `Socks5hTransport(proxy_host, proxy_port, ...)`.
pub type Socks5hTransport = SocksTransport;
/// `Socks4Transport(proxy_host, proxy_port, ...)`.
pub type Socks4Transport = SocksTransport;

impl SocksTransport {
    /// `Socks5hTransport(...)`: the credentials are checked as for a socks5h `ProxyConfig`.
    pub fn socks5h(endpoint: ProxyEndpoint) -> Result<Self, ProxyError> {
        let tunnel = Tunnel::Socks5h(Socks5hBackend::new(endpoint.backend_config())?);
        Ok(Self::with(endpoint, tunnel))
    }

    /// `Socks4Transport(...)` (`resolve_ipv4`: the fallback resolver, the system's by default).
    pub fn socks4(
        endpoint: ProxyEndpoint,
        resolve_ipv4: Option<ResolveFn>,
    ) -> Result<Self, ProxyError> {
        let tunnel = Tunnel::Socks4(Socks4Backend::new(endpoint.backend_config(), resolve_ipv4)?);
        Ok(Self::with(endpoint, tunnel))
    }

    fn with(endpoint: ProxyEndpoint, tunnel: Tunnel) -> Self {
        SocksTransport {
            tls: endpoint.verify.client_config(),
            endpoint,
            tunnel,
            pool: Arc::default(),
        }
    }

    async fn send(&self, request: Request) -> Result<(Response, Body), ProxyError> {
        let timeouts = self.endpoint.timeouts(&request);
        let origin = origin_of(&request)?;
        let conn = match self.pool.take(&origin) {
            Some(conn) => conn,
            None => {
                let (host, port) = (request.url.host.as_str(), origin.2);
                let conn = match &self.tunnel {
                    Tunnel::Socks5h(b) => b.connect_tcp(host, port, timeouts.connect).await?,
                    Tunnel::Socks4(b) => b.connect_tcp(host, port, timeouts.connect).await?,
                };
                if origin.0 == "https" || origin.0 == "wss" {
                    conn.start_tls(self.tls.clone(), host, timeouts.connect)
                        .await?
                } else {
                    conn
                }
            }
        };
        let target = request.url.raw_path();
        let out = Outgoing {
            target: &target,
            headers: &request.headers,
        };
        let (response, body) =
            exchange(&self.pool, (origin, conn), &request, out, &timeouts, |s| {
                s == 502
            })
            .await?;
        if response.status == 502 {
            let host = &request.url.host;
            let e = &self.endpoint;
            return Err(match self.tunnel {
                Tunnel::Socks5h(_) => {
                    (e.log)(
                        "WARNING",
                        format!(
                            "Проксі {}:{} (SOCKS5h) отримав HTTP 502 Bad Gateway для {host} — \
                             стільникова мережа або вузол тимчасово недоступні",
                            e.proxy_host, e.proxy_port
                        ),
                    );
                    ProxyError::bad_gateway(
                        format!(
                            "HTTP 502 Bad Gateway через SOCKS5h ({host}): \
                             стільникова мережа або вузол тимчасово недоступні"
                        ),
                        502,
                    )
                }
                Tunnel::Socks4(_) => ProxyError::bad_gateway(
                    format!("HTTP 502 Bad Gateway через SOCKS4 ({host})"),
                    502,
                ),
            });
        }
        Ok((response, body))
    }
}

impl Transport for SocksTransport {
    fn handle(&self, request: Request) -> BoxFuture<'_, Result<Response, ProxyError>> {
        Box::pin(read_whole(self.send(request)))
    }

    fn handle_stream(
        &self,
        request: Request,
    ) -> BoxFuture<'_, Result<(Response, Body), ProxyError>> {
        Box::pin(self.send(request))
    }

    fn close(&self) {
        self.pool.clear();
    }
}

/// `HttpProxyTransport`: forward requests for `http://` origins, a CONNECT tunnel for the others.
pub struct HttpProxyTransport {
    endpoint: ProxyEndpoint,
    proxy_host: String,
    proxy_headers: HeaderList,
    has_auth: bool,
    /// httpx's own proxy (`httpx.Proxy`): no 407/502 mapping.
    plain: bool,
    backend: Arc<dyn NetworkBackend>,
    tls: Arc<rustls::ClientConfig>,
    pool: Arc<Pool>,
}

impl HttpProxyTransport {
    /// `HttpProxyTransport(...)`: the credentials are checked as for an http `ProxyConfig`.
    pub fn new(endpoint: ProxyEndpoint) -> Result<Self, ProxyError> {
        ProxyConfig::new(ProxyFields {
            proxy_type: Ok("http".into()),
            username: Some(endpoint.username.clone()),
            password: Some(endpoint.password.clone()),
            ..ProxyFields::default()
        })?;
        let proxy_host = py_net::idna::encode(&endpoint.proxy_host)
            .map_err(|e| idna_error(&endpoint.proxy_host, e.reason))?;
        let mut proxy_headers = Vec::new();
        if !endpoint.username.is_empty() {
            let pair = format!("{}:{}", endpoint.username, endpoint.password);
            let token = base64::engine::general_purpose::STANDARD.encode(pair.as_bytes());
            proxy_headers.push(("Proxy-Authorization".to_string(), format!("Basic {token}")));
        }
        Ok(HttpProxyTransport {
            has_auth: !endpoint.username.is_empty(),
            plain: false,
            backend: endpoint
                .network_backend
                .clone()
                .unwrap_or_else(|| Arc::new(TcpBackend)),
            tls: endpoint.verify.client_config(),
            proxy_host,
            proxy_headers,
            endpoint,
            pool: Arc::default(),
        })
    }

    /// The transport httpx builds for `proxy=httpx.Proxy(url, auth=(username, password))`
    /// (httpcore's `AsyncHTTPProxy`, as [`HttpProxyTransport::new`] without its credential
    /// checks and without turning a 407 or 502 into the original's proxy errors).
    pub fn plain(endpoint: ProxyEndpoint) -> Result<Self, ProxyError> {
        let checked = ProxyEndpoint {
            username: String::new(),
            password: String::new(),
            ..endpoint.clone()
        };
        let mut transport = Self::new(checked)?;
        if !endpoint.username.is_empty() {
            let pair = format!("{}:{}", endpoint.username, endpoint.password);
            let token = base64::engine::general_purpose::STANDARD.encode(pair.as_bytes());
            transport.proxy_headers =
                vec![("Proxy-Authorization".to_string(), format!("Basic {token}"))];
        }
        transport.has_auth = !endpoint.username.is_empty();
        transport.endpoint = endpoint;
        transport.plain = true;
        Ok(transport)
    }

    async fn connect(&self, timeouts: &Timeouts) -> Result<Conn, ProxyError> {
        self.backend
            .connect_tcp(&self.proxy_host, self.endpoint.proxy_port, timeouts.connect)
            .await
    }

    /// The CONNECT tunnel to `origin`, TLS started over it.
    async fn tunnel(&self, origin: &Origin, timeouts: &Timeouts) -> Result<Conn, ProxyError> {
        let mut conn = self.connect(timeouts).await?;
        let target = if origin.1.contains(':') {
            format!("[{}]:{}", origin.1, origin.2)
        } else {
            format!("{}:{}", origin.1, origin.2)
        };
        let defaults = vec![
            ("Host".to_string(), target.clone()),
            ("Accept".to_string(), "*/*".to_string()),
        ];
        let headers = merge_headers(&defaults, &self.proxy_headers);
        send_request(&mut conn, "CONNECT", &target, &headers, b"", timeouts).await?;
        let received = read_head(&mut conn, "CONNECT", &headers, timeouts).await?;
        let status = received.response.status;
        if !(200..=299).contains(&status) {
            let reason: String = received
                .response
                .reason
                .unwrap_or_default()
                .iter()
                .filter(|b| b.is_ascii())
                .map(|&b| char::from(b))
                .collect();
            conn.close().await;
            return Err(ProxyError::new("ProxyError", format!("{status} {reason}")));
        }
        conn.start_tls(self.tls.clone(), &origin.1, timeouts.connect)
            .await
    }

    async fn send(&self, request: &Request) -> Result<(Response, Body), ProxyError> {
        let timeouts = self.endpoint.timeouts(request);
        let origin = origin_of(request)?;
        let skip = |s: u16| !self.plain && (s == 407 || s == 502);
        if origin.0 == "http" || origin.0 == "ws" {
            let conn = match self.pool.take(&origin) {
                Some(conn) => conn,
                None => self.connect(&timeouts).await?,
            };
            let target = format!(
                "{}://{}{}",
                origin.0,
                request.url.netloc(),
                request.url.raw_path()
            );
            let headers = merge_headers(&self.proxy_headers, &request.headers);
            let out = Outgoing {
                target: &target,
                headers: &headers,
            };
            return exchange(&self.pool, (origin, conn), request, out, &timeouts, skip).await;
        }
        let conn = match self.pool.take(&origin) {
            Some(conn) => conn,
            None => self.tunnel(&origin, &timeouts).await?,
        };
        let target = request.url.raw_path();
        let out = Outgoing {
            target: &target,
            headers: &request.headers,
        };
        exchange(&self.pool, (origin, conn), request, out, &timeouts, skip).await
    }

    async fn handle_request(&self, request: Request) -> Result<(Response, Body), ProxyError> {
        if self.plain {
            return self.send(&request).await;
        }
        let e = &self.endpoint;
        let host = &request.url.host;
        let bad_gateway = || {
            (e.log)(
                "WARNING",
                format!(
                    "Проксі {}:{} повернув HTTP 502 Bad Gateway{} для {host} — \
                     стільникова мережа на телефоні тимчасово недоступна",
                    e.proxy_host, e.proxy_port, ""
                ),
            );
            ProxyError::bad_gateway(
                format!(
                    "HTTP проксі 502 Bad Gateway ({host}): \
                     стільникова мережа на телефоні тимчасово недоступна"
                ),
                502,
            )
        };
        let (response, body) = match self.send(&request).await {
            Ok(sent) => sent,
            Err(err) if err.is_a("ProxyError") => {
                if err.message.contains("407") {
                    return Err(ProxyError::auth("HTTP проксі відхилив авторизацію (407)"));
                }
                if err.message.contains("502") {
                    (e.log)(
                        "WARNING",
                        format!(
                            "Проксі {}:{} повернув HTTP 502 Bad Gateway (CONNECT) для {host} — \
                             стільникова мережа на телефоні тимчасово недоступна",
                            e.proxy_host, e.proxy_port
                        ),
                    );
                    return Err(ProxyError::bad_gateway(
                        format!(
                            "HTTP проксі 502 Bad Gateway ({host}): \
                             стільникова мережа на телефоні тимчасово недоступна"
                        ),
                        502,
                    ));
                }
                if self.has_auth {
                    return Err(ProxyError::new(
                        "ProxyTransportError",
                        "HTTP проксі не встановив тунель",
                    ));
                }
                return Err(err);
            }
            Err(err) => return Err(err),
        };
        match response.status {
            407 => Err(ProxyError::auth("HTTP проксі відхилив авторизацію (407)")),
            502 => Err(bad_gateway()),
            _ => Ok((response, body)),
        }
    }
}

impl Transport for HttpProxyTransport {
    fn handle(&self, request: Request) -> BoxFuture<'_, Result<Response, ProxyError>> {
        Box::pin(read_whole(self.handle_request(request)))
    }

    fn handle_stream(
        &self,
        request: Request,
    ) -> BoxFuture<'_, Result<(Response, Body), ProxyError>> {
        Box::pin(self.handle_request(request))
    }

    fn close(&self) {
        self.pool.clear();
    }
}

/// `httpx.AsyncHTTPTransport(verify=...)`: HTTP/1.1 straight to the origin over TCP (TLS for
/// `https://`), with httpcore's keep-alive pool. The timeouts are the request's.
pub struct DirectTransport {
    backend: Arc<dyn NetworkBackend>,
    tls: Arc<rustls::ClientConfig>,
    pool: Arc<Pool>,
    shared_pool: bool,
}

impl DirectTransport {
    pub fn new(verify: Verify) -> Self {
        let (pool, shared_pool) = match &verify {
            Verify::Default => (
                Arc::clone(DEFAULT_DIRECT_POOL.get_or_init(Arc::default)),
                true,
            ),
            Verify::Insecure => (
                Arc::clone(INSECURE_DIRECT_POOL.get_or_init(Arc::default)),
                true,
            ),
            Verify::Config(_) => (Arc::default(), false),
        };
        DirectTransport {
            backend: Arc::new(TcpBackend),
            tls: verify.client_config(),
            pool,
            shared_pool,
        }
    }

    /// [`DirectTransport::new`] over another network backend.
    pub fn with_backend(verify: Verify, backend: Arc<dyn NetworkBackend>) -> Self {
        DirectTransport {
            backend,
            tls: verify.client_config(),
            pool: Arc::default(),
            shared_pool: false,
        }
    }

    async fn send(&self, request: Request) -> Result<(Response, Body), ProxyError> {
        let timeouts = request.timeout;
        let origin = origin_of(&request)?;
        let conn = match self.pool.take(&origin) {
            Some(conn) => conn,
            None => {
                let host = request.url.host.as_str();
                let conn = self
                    .backend
                    .connect_tcp(host, origin.2, timeouts.connect)
                    .await?;
                if origin.0 == "https" || origin.0 == "wss" {
                    conn.start_tls(self.tls.clone(), host, timeouts.connect)
                        .await?
                } else {
                    conn
                }
            }
        };
        let target = request.url.raw_path();
        let out = Outgoing {
            target: &target,
            headers: &request.headers,
        };
        exchange(&self.pool, (origin, conn), &request, out, &timeouts, |_| {
            false
        })
        .await
    }
}

impl Transport for DirectTransport {
    fn handle(&self, request: Request) -> BoxFuture<'_, Result<Response, ProxyError>> {
        Box::pin(read_whole(self.send(request)))
    }

    fn handle_stream(
        &self,
        request: Request,
    ) -> BoxFuture<'_, Result<(Response, Body), ProxyError>> {
        Box::pin(self.send(request))
    }

    fn close(&self) {
        if !self.shared_pool {
            self.pool.clear();
        }
    }
}

/// `asyncio.sleep(delay)`.
pub type SleepFn = Arc<dyn Fn(f64) -> BoxFuture<'static, ()> + Send + Sync>;
/// `record_provider_request(**kwargs)`.
pub type RecordFn = Arc<dyn Fn(ProviderRequest) + Send + Sync>;

/// Where the transports and the health check sleep, record provider requests, log and read
/// the clocks; [`Hooks::default`] is the process's.
#[derive(Clone)]
pub struct Hooks {
    pub sleep: SleepFn,
    pub record: RecordFn,
    pub log: LogFn,
    /// `time.perf_counter()`.
    pub perf_counter: Arc<dyn Fn() -> f64 + Send + Sync>,
    /// `utcnow()`.
    pub utcnow: Arc<dyn Fn() -> jiff::Timestamp + Send + Sync>,
}

impl Default for Hooks {
    fn default() -> Self {
        let start = std::time::Instant::now();
        Hooks {
            sleep: Arc::new(|delay: f64| {
                Box::pin(async move {
                    if let Ok(d) = std::time::Duration::try_from_secs_f64(delay) {
                        tokio::time::sleep(d).await;
                    }
                })
            }),
            record: Arc::new(|request: ProviderRequest| {
                logs_rs::port::api::record_provider_request(request, None);
            }),
            log: default_log(),
            perf_counter: Arc::new(move || start.elapsed().as_secs_f64()),
            utcnow: Arc::new(jiff::Timestamp::now),
        }
    }
}

/// `AutoProxyTransport`: the configured protocols in turn on one port (socks5h, socks4, http),
/// retries while the phone's mobile network is down, credentials kept out of errors.
pub struct AutoProxyTransport {
    pub config: ProxyConfig,
    pub retries: i64,
    pub retry_delay: Option<f64>,
    last_protocol: Mutex<Option<String>>,
    socks5h: Arc<dyn Transport>,
    socks4: Arc<dyn Transport>,
    http: Arc<dyn Transport>,
    hooks: Hooks,
}

impl AutoProxyTransport {
    /// `AutoProxyTransport(config, verify=..., retries=..., retry_delay=...)`.
    pub fn new(
        config: ProxyConfig,
        verify: Verify,
        retries: i64,
        retry_delay: Option<f64>,
    ) -> Result<Self, ProxyError> {
        Self::with_backend(config, verify, retries, retry_delay, None, Hooks::default())
    }

    /// [`AutoProxyTransport::new`] with a `network_backend` and hooks. A protocol transport
    /// that cannot be made (an IDNA error of the proxy host, credentials) fails the
    /// construction, socks5h first, then socks4, then http, as in the original.
    pub fn with_backend(
        config: ProxyConfig,
        verify: Verify,
        retries: i64,
        retry_delay: Option<f64>,
        network_backend: Option<Arc<dyn NetworkBackend>>,
        hooks: Hooks,
    ) -> Result<Self, ProxyError> {
        let protocols = config.candidate_protocols();
        let port = u16::try_from(config.port).unwrap_or(0);
        let endpoint = |with_auth: bool, password: bool| ProxyEndpoint {
            username: if with_auth {
                config.username.clone()
            } else {
                String::new()
            },
            password: if with_auth && password {
                config.password.clone()
            } else {
                String::new()
            },
            connect_timeout: config.connect_timeout,
            read_timeout: config.read_timeout,
            write_timeout: config.write_timeout,
            verify: verify.clone(),
            network_backend: network_backend.clone(),
            log: hooks.log.clone(),
            ..ProxyEndpoint::new(&config.host, port)
        };
        let socks5h = SocksTransport::socks5h(endpoint(protocols.contains(&"socks5h"), true))?;
        let socks4 = SocksTransport::socks4(endpoint(true, false), None)?;
        let http = HttpProxyTransport::new(endpoint(protocols.contains(&"http"), true))?;
        Ok(Self::with_transports(
            config,
            retries,
            retry_delay,
            [Arc::new(socks5h), Arc::new(socks4), Arc::new(http)],
            hooks,
        ))
    }

    /// An `AutoProxyTransport` over the given socks5h, socks4 and http transports.
    pub fn with_transports(
        config: ProxyConfig,
        retries: i64,
        retry_delay: Option<f64>,
        [socks5h, socks4, http]: [Arc<dyn Transport>; 3],
        hooks: Hooks,
    ) -> Self {
        AutoProxyTransport {
            config,
            retries: retries.max(0),
            retry_delay,
            last_protocol: Mutex::new(None),
            socks5h,
            socks4,
            http,
            hooks,
        }
    }

    fn transport_for(&self, protocol: &str) -> &Arc<dyn Transport> {
        match protocol {
            "http" => &self.http,
            "socks4" => &self.socks4,
            _ => &self.socks5h,
        }
    }

    fn last(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.last_protocol.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn record(
        &self,
        request: &Request,
        protocol: &str,
        attempt: i64,
        reason: String,
        error: &ProxyError,
    ) {
        let target = request.url.to_string();
        let c = &self.config;
        (self.hooks.record)(ProviderRequest {
            source_id: logs_rs::port::api::infer_source_id(&[&target], ""),
            operation: "proxy_transport".into(),
            transport: "http".into(),
            channel: "proxy".into(),
            proxy_protocol: Some(protocol.into()),
            proxy_server: Some(format!("{}:{}", c.host, c.port)),
            attempt: Some(format!("{}/{}", attempt + 1, self.retries + 1)),
            status: "retry".into(),
            target,
            reason: Some(reason),
            error: Some(error.to_request_error()),
            ..ProviderRequest::default()
        });
    }

    async fn send(&self, request: Request) -> Result<(Response, Body), ProxyError> {
        let c = &self.config;
        let timeout = with_default_timeouts(
            request.timeout,
            c.connect_timeout,
            c.read_timeout,
            c.write_timeout,
        );
        let mut protocols = c.candidate_protocols();
        let last = self.last().clone();
        if let Some(last) = last.as_deref()
            && let Some(at) = protocols.iter().position(|p| *p == last)
            && at != 0
        {
            let p = protocols.remove(at);
            protocols.insert(0, p);
        }
        let mut last_error: Option<ProxyError> = None;
        let base_delay = self.retry_delay.unwrap_or(PROXY_RETRY_DELAY);
        let log = &self.hooks.log;
        for (index, protocol) in protocols.iter().enumerate() {
            let next = protocols.get(index + 1);
            let transport = self.transport_for(protocol);
            let mut attempt = 0;
            while attempt <= self.retries {
                let attempt_request = Request {
                    timeout,
                    ..request.clone()
                };
                let err = match transport.handle_stream(attempt_request).await {
                    Ok(sent) => {
                        *self.last() = Some(protocol.to_string());
                        return Ok(sent);
                    }
                    Err(err) => err,
                };
                if err.is_a("ProxyProtocolMismatchError") {
                    if let Some(next) = next {
                        log(
                            "INFO",
                            format!(
                                "Порт проксі {}:{} не відповів за {protocol} ({err}), перемикання на {next}",
                                c.host, c.port
                            ),
                        );
                        let reason = format!(
                            "Порт проксі не відповів за {protocol} — автоматичне перемикання на {next}"
                        );
                        self.record(&request, protocol, attempt, reason, &err);
                    }
                    last_error = Some(err);
                    break;
                }
                if err.is_a("ProxyCellularUnavailableError") {
                    if attempt < self.retries {
                        let delay = base_delay * (attempt + 1) as f64;
                        log(
                            "WARNING",
                            format!(
                                "Мобільна мережа на проксі {}:{} ({protocol}) тимчасово недоступна ({err}), \
                             повторна спроба {}/{} через {delay:.1} с",
                                c.host,
                                c.port,
                                attempt + 1,
                                self.retries
                            ),
                        );
                        let reason = format!(
                            "Стільникова мережа на телефоні-проксі тимчасово недоступна — повтор через {delay:.1} с"
                        );
                        self.record(&request, protocol, attempt, reason, &err);
                        if delay > 0.0 {
                            (self.hooks.sleep)(delay).await;
                        }
                        attempt += 1;
                        continue;
                    }
                    return Err(err);
                }
                if err.is_a("Socks5ProxyError") || err.is_a("Socks4ProxyError") {
                    if let Some(next) = next.filter(|_| c.proxy_type == "auto" && err.rep.is_none())
                    {
                        let upper = protocol.to_uppercase();
                        log(
                            "INFO",
                            format!(
                                "{upper} на {}:{} недоступний ({err}), спроба через {next}",
                                c.host, c.port
                            ),
                        );
                        let reason =
                            format!("{upper} недоступний — автоматичне перемикання на {next}");
                        self.record(&request, protocol, attempt, reason, &err);
                        last_error = Some(err);
                        break;
                    }
                    return Err(err);
                }
                let safe = c.redact_text(&err.message);
                if safe != err.message {
                    return Err(ProxyError::new("ProxyTransportError", safe));
                }
                return Err(err);
            }
        }
        Err(last_error.unwrap_or_else(|| {
            ProxyError::new(
                "ProxyTransportError",
                format!(
                    "Не вдалося виконати запит через проксі {}:{}",
                    c.host, c.port
                ),
            )
        }))
    }
}

impl Transport for AutoProxyTransport {
    fn handle(&self, request: Request) -> BoxFuture<'_, Result<Response, ProxyError>> {
        Box::pin(read_whole(self.send(request)))
    }

    fn handle_stream(
        &self,
        request: Request,
    ) -> BoxFuture<'_, Result<(Response, Body), ProxyError>> {
        Box::pin(self.send(request))
    }

    fn last_protocol(&self) -> Option<String> {
        self.last().clone()
    }

    fn close(&self) {
        self.socks5h.close();
        self.socks4.close();
        self.http.close();
    }
}

/// The `UnicodeEncodeError` of `host.encode("idna")`, with CPython 3.13's text. Inside
/// nameprep a prohibited character is found by checking the label's characters one by one
/// (exact unless mapping changed the length before it); a bidi violation names the whole
/// label.
fn idna_error(host: &str, reason: &str) -> ProxyError {
    let chars: Vec<char> = host.chars().collect();
    let (start, end, reason) =
        idna_span(host).unwrap_or_else(|| (0, chars.len(), reason.to_string()));
    let backslash = char::from(92u8);
    let message = match chars.get(start) {
        Some(&c) if end == start + 1 => {
            let code = u32::from(c);
            let escaped = match code {
                0..=0xff => format!("{backslash}x{code:02x}"),
                0x100..=0xffff => format!("{backslash}u{code:04x}"),
                _ => format!("{backslash}U{code:08x}"),
            };
            format!("'idna' codec can't encode character '{escaped}' in position {start}: {reason}")
        }
        _ => format!(
            "'idna' codec can't encode characters in position {start}-{}: {reason}",
            end.saturating_sub(1)
        ),
    };
    ProxyError::new("UnicodeEncodeError", message)
}

/// Where `host.encode("idna")` fails, in characters of `host`: the ASCII path checks every
/// label but the last for emptiness, then every label's length; the other path runs `ToASCII`
/// label by label.
fn idna_span(host: &str) -> Option<(usize, usize, String)> {
    if host.is_ascii() {
        let labels: Vec<&str> = host.split('.').collect();
        let mut offset = 0;
        for label in &labels[..labels.len() - 1] {
            if label.is_empty() {
                return Some((offset, offset + 1, "label empty".into()));
            }
            offset += label.len() + 1;
        }
        offset = 0;
        for label in &labels {
            if label.len() >= 64 {
                return Some((offset, offset + label.len(), "label too long".into()));
            }
            offset += label.len() + 1;
        }
        return None;
    }
    let dot = |c: char| matches!(u32::from(c), 0x2e | 0x3002 | 0xff0e | 0xff61);
    let mut labels: Vec<&str> = host.split(dot).collect();
    if labels.last().is_some_and(|l| l.is_empty()) {
        labels.pop();
    }
    let mut offset = 0;
    for label in labels {
        let n = label.chars().count();
        let span = |start: usize, end: usize, reason: &str| {
            Some((offset + start, offset + end, reason.to_string()))
        };
        if label.is_empty() {
            return span(0, 1, "label empty");
        }
        if let Err(e) = py_net::idna::encode(label) {
            // A prohibited character: the first one nameprep refuses on its own.
            let prohibited = |c: &char| {
                py_net::idna::nameprep(&c.to_string())
                    .is_err_and(|e| e.reason == "Invalid character")
            };
            return match (e.reason, py_net::idna::nameprep(label)) {
                ("label empty", _) => span(0, 1, e.reason),
                ("Invalid character", _) => {
                    match label.chars().enumerate().find(|(_, c)| prohibited(c)) {
                        Some((i, c)) => span(
                            i,
                            i + 1,
                            &format!("Invalid character {}", py_text::repr(&c.to_string())),
                        ),
                        None => span(0, n, e.reason),
                    }
                }
                ("Label starts with ACE prefix", _) => span(0, 4, e.reason),
                ("label too long", Ok(prepped)) if !label.is_ascii() => {
                    span(0, prepped.chars().count(), e.reason)
                }
                _ => span(0, n, e.reason),
            };
        }
        offset += n + 1;
    }
    None
}
