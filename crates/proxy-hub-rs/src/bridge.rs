use std::sync::{Arc, RwLock};
use std::time::Duration;

use base64::Engine;
use proxy_rs::port::api::{
    BackendConfig, Conn, CountingBackend, NetworkBackend, ProxyConfig, ProxyError, Socks4Backend,
    Socks5hBackend, TcpBackend, TrafficCounter, Verify, default_log,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, watch};

use crate::client::ProxyLease;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_BRIDGE_CONNS: usize = 128;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub enum UpstreamRoute {
    /// Static HTTP/HTTPS proxy (e.g. local home proxy `http://127.0.0.1:18890`).
    StaticHttp(ProxyConfig),
    /// Dynamic ProxyHub lease (`http`, `https`, `socks4`, `socks5`, with optional user/pass).
    ProxyHub(ProxyLease),
    /// Explicitly rejects connections (fail-closed when no route is armed).
    Deny,
}

impl UpstreamRoute {
    pub fn channel_name(&self) -> &'static str {
        match self {
            Self::StaticHttp(_) => "home_proxy",
            Self::ProxyHub(_) => "proxyhub",
            Self::Deny => "deny",
        }
    }

    pub fn lease(&self) -> Option<&ProxyLease> {
        match self {
            Self::ProxyHub(l) => Some(l),
            _ => None,
        }
    }
}

struct ActiveRoute {
    route: UpstreamRoute,
    counter: Arc<TrafficCounter>,
}

/// In-process loopback HTTP/CONNECT proxy bridge (`127.0.0.1:<ephemeral>`) for Chromium.
///
/// Chromium launches ONCE pointed at `http://127.0.0.1:<port>` with
/// `--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1` so zero direct DNS/UDP/IP
/// leaks are possible, while upstream routing swaps instantaneously between Home Proxy and
/// any ProxyHub proxy (HTTP, HTTPS, SOCKS5+auth, SOCKS4) without relaunching Chromium.
#[derive(Clone)]
pub struct LoopbackProxyBridge {
    port: u16,
    active: Arc<RwLock<Arc<ActiveRoute>>>,
    total_counter: Arc<TrafficCounter>,
    shutdown_tx: Arc<watch::Sender<bool>>,
    verify: Verify,
}

impl LoopbackProxyBridge {
    pub async fn start(initial: UpstreamRoute) -> Result<Self, String> {
        Self::start_with_verify(initial, Verify::Default).await
    }

    pub async fn start_with_verify(initial: UpstreamRoute, verify: Verify) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("bind loopback proxy bridge: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("bridge local_addr: {e}"))?
            .port();
        let active = Arc::new(RwLock::new(Arc::new(ActiveRoute {
            route: initial,
            counter: Arc::new(TrafficCounter::new()),
        })));
        let total_counter = Arc::new(TrafficCounter::new());
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let shutdown_tx = Arc::new(shutdown_tx);
        let sem = Arc::new(Semaphore::new(MAX_BRIDGE_CONNS));

        let active_bg = Arc::clone(&active);
        let verify_bg = verify.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accept = listener.accept() => {
                        let (stream, _) = match accept {
                            Ok(v) => v,
                            Err(e) => {
                                log::debug!(target: "dtek.proxyhub.bridge", "accept error: {e}");
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                continue;
                            }
                        };
                        let permit = match Arc::clone(&sem).try_acquire_owned() {
                            Ok(p) => p,
                            Err(_) => {
                                drop(stream);
                                continue;
                            }
                        };
                        let current = Arc::clone(
                            &active_bg.read().unwrap_or_else(|e| e.into_inner()),
                        );
                        let verify_conn = verify_bg.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Err(e) = handle_client(stream, current, verify_conn).await {
                                log::debug!(target: "dtek.proxyhub.bridge", "tunnel ended: {e}");
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            port,
            active,
            total_counter,
            shutdown_tx,
            verify,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn proxy_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn set_route(&self, route: UpstreamRoute) {
        let mut guard = self.active.write().unwrap_or_else(|e| e.into_inner());
        let (sent, recv) = guard.counter.take_snapshot();
        self.total_counter.add_sent(sent);
        self.total_counter.add_received(recv);
        *guard = Arc::new(ActiveRoute {
            route,
            counter: Arc::new(TrafficCounter::new()),
        });
    }

    pub fn current_route(&self) -> UpstreamRoute {
        self.active
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .route
            .clone()
    }

    pub fn take_traffic(&self) -> (u64, u64) {
        let (sent, recv) = self
            .active
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .counter
            .take_snapshot();
        self.total_counter.add_sent(sent);
        self.total_counter.add_received(recv);
        (sent, recv)
    }

    /// Drains cumulative wire bytes across all route swaps since the previous call.
    pub fn take_total_traffic(&self) -> (u64, u64) {
        let (cur_sent, cur_recv) = self
            .active
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .counter
            .take_snapshot();
        let (acc_sent, acc_recv) = self.total_counter.take_snapshot();
        (
            acc_sent.saturating_add(cur_sent),
            acc_recv.saturating_add(cur_recv),
        )
    }

    pub fn peek_traffic(&self) -> (u64, u64) {
        let guard = self.active.read().unwrap_or_else(|e| e.into_inner());
        (guard.counter.bytes_sent(), guard.counter.bytes_received())
    }

    pub fn verify(&self) -> &Verify {
        &self.verify
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

async fn handle_client(
    mut client: TcpStream,
    active: Arc<ActiveRoute>,
    verify: Verify,
) -> Result<(), String> {
    let _ = client.set_nodelay(true);
    let (head_bytes, leftover) =
        tokio::time::timeout(HANDSHAKE_TIMEOUT, read_http_head(&mut client))
            .await
            .map_err(|_| "client head timeout".to_string())??;
    if head_bytes.is_empty() {
        return Ok(());
    }
    let head_str = String::from_utf8_lossy(&head_bytes);
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next().unwrap_or_default();
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or("HTTP/1.1");
    if method.is_empty() || target.is_empty() {
        let _ = client
            .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
            .await;
        return Err("malformed request line".to_string());
    }

    if matches!(active.route, UpstreamRoute::Deny) {
        let _ = client
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n")
            .await;
        return Err("route denied".to_string());
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = parse_host_port(target, 443)
            .ok_or_else(|| format!("invalid CONNECT target: {target}"))?;
        let upstream = open_tunnel(&active, &host, port, &verify).await;
        match upstream {
            Ok(conn) => {
                client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .map_err(|e| format!("write 200: {e}"))?;
                let (mut up_io, up_pending) = conn.into_parts();
                if !up_pending.is_empty() {
                    client
                        .write_all(&up_pending)
                        .await
                        .map_err(|e| format!("write pending: {e}"))?;
                }
                if !leftover.is_empty() {
                    up_io
                        .write_all(&leftover)
                        .await
                        .map_err(|e| format!("write leftover: {e}"))?;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut up_io).await;
                Ok(())
            }
            Err(e) => {
                let _ = client
                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n")
                    .await;
                Err(format!("upstream CONNECT failed: {e}"))
            }
        }
    } else {
        handle_plain_http(
            client, &active, &verify, method, target, version, &head_str, &leftover,
        )
        .await
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_plain_http(
    mut client: TcpStream,
    active: &Arc<ActiveRoute>,
    verify: &Verify,
    method: &str,
    target: &str,
    version: &str,
    head_str: &str,
    leftover: &[u8],
) -> Result<(), String> {
    let parsed = parse_http_uri(target);
    match &active.route {
        UpstreamRoute::StaticHttp(cfg) => {
            let port = u16::try_from(cfg.port).map_err(|_| "invalid proxy port".to_string())?;
            let mut conn = connect_counting(&cfg.host, port, &active.counter, 15.0)
                .await
                .map_err(|e| e.to_string())?;
            let auth = basic_auth_header(&cfg.username, &cfg.password);
            let rewritten =
                rewrite_http_request(method, target, version, head_str, auth.as_deref(), false);
            conn.write(rewritten.as_bytes(), Some(15.0))
                .await
                .map_err(|e| e.to_string())?;
            let (mut up_io, up_pending) = conn.into_parts();
            if !leftover.is_empty() {
                up_io
                    .write_all(leftover)
                    .await
                    .map_err(|e| format!("write body: {e}"))?;
            }
            if !up_pending.is_empty() {
                client
                    .write_all(&up_pending)
                    .await
                    .map_err(|e| format!("write pending: {e}"))?;
            }
            let _ = tokio::io::copy_bidirectional(&mut client, &mut up_io).await;
            Ok(())
        }
        UpstreamRoute::ProxyHub(lease) => {
            let proto = lease.normalized_protocol();
            if proto == "http" || proto == "https" {
                let mut conn = connect_counting(&lease.host, lease.port, &active.counter, 15.0)
                    .await
                    .map_err(|e| e.to_string())?;
                if lease.url.starts_with("https://") {
                    conn = conn
                        .start_tls(verify.client_config(), &lease.host, Some(15.0))
                        .await
                        .map_err(|e| e.to_string())?;
                }
                let auth = basic_auth_header(
                    lease.username.as_deref().unwrap_or_default(),
                    lease.password.as_deref().unwrap_or_default(),
                );
                let rewritten =
                    rewrite_http_request(method, target, version, head_str, auth.as_deref(), false);
                conn.write(rewritten.as_bytes(), Some(15.0))
                    .await
                    .map_err(|e| e.to_string())?;
                let (mut up_io, up_pending) = conn.into_parts();
                if !leftover.is_empty() {
                    up_io
                        .write_all(leftover)
                        .await
                        .map_err(|e| format!("write body: {e}"))?;
                }
                if !up_pending.is_empty() {
                    client
                        .write_all(&up_pending)
                        .await
                        .map_err(|e| format!("write pending: {e}"))?;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut up_io).await;
                Ok(())
            } else {
                let (host, port, origin_path) = parsed
                    .ok_or_else(|| format!("invalid absolute HTTP URI for SOCKS: {target}"))?;
                let conn = open_tunnel(active, &host, port, verify)
                    .await
                    .map_err(|e| e.to_string())?;
                let (mut up_io, up_pending) = conn.into_parts();
                let rewritten =
                    rewrite_http_request(method, &origin_path, version, head_str, None, true);
                up_io
                    .write_all(rewritten.as_bytes())
                    .await
                    .map_err(|e| format!("write socks http req: {e}"))?;
                if !leftover.is_empty() {
                    up_io
                        .write_all(leftover)
                        .await
                        .map_err(|e| format!("write body: {e}"))?;
                }
                if !up_pending.is_empty() {
                    client
                        .write_all(&up_pending)
                        .await
                        .map_err(|e| format!("write pending: {e}"))?;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut up_io).await;
                Ok(())
            }
        }
        UpstreamRoute::Deny => Err("route denied".to_string()),
    }
}

async fn open_tunnel(
    active: &Arc<ActiveRoute>,
    target_host: &str,
    target_port: u16,
    verify: &Verify,
) -> Result<Conn, ProxyError> {
    match &active.route {
        UpstreamRoute::StaticHttp(cfg) => {
            let port = u16::try_from(cfg.port)
                .map_err(|_| ProxyError::value("invalid static proxy port"))?;
            http_connect_tunnel(
                &cfg.host,
                port,
                false,
                &cfg.username,
                &cfg.password,
                target_host,
                target_port,
                &active.counter,
                verify,
                cfg.connect_timeout,
            )
            .await
        }
        UpstreamRoute::ProxyHub(lease) => {
            let proto = lease.normalized_protocol();
            let user = lease.username.as_deref().unwrap_or_default();
            let pass = lease.password.as_deref().unwrap_or_default();
            match proto.as_str() {
                "socks5" => {
                    let backend = Socks5hBackend::new(BackendConfig {
                        proxy_host: lease.host.clone(),
                        proxy_port: lease.port,
                        username: user.to_string(),
                        password: pass.to_string(),
                        connect_timeout: 12.0,
                        read_timeout: 20.0,
                        write_timeout: 20.0,
                        backend: Arc::new(CountingBackend::tcp(Arc::clone(&active.counter))),
                        log: default_log(),
                    })?;
                    backend
                        .connect_tcp(target_host, target_port, Some(15.0))
                        .await
                }
                "socks4" => {
                    let backend = Socks4Backend::new(
                        BackendConfig {
                            proxy_host: lease.host.clone(),
                            proxy_port: lease.port,
                            username: user.to_string(),
                            password: String::new(),
                            connect_timeout: 12.0,
                            read_timeout: 20.0,
                            write_timeout: 20.0,
                            backend: Arc::new(CountingBackend::tcp(Arc::clone(&active.counter))),
                            log: default_log(),
                        },
                        None,
                    )?;
                    backend
                        .connect_tcp(target_host, target_port, Some(15.0))
                        .await
                }
                _ => {
                    http_connect_tunnel(
                        &lease.host,
                        lease.port,
                        lease.url.starts_with("https://"),
                        user,
                        pass,
                        target_host,
                        target_port,
                        &active.counter,
                        verify,
                        12.0,
                    )
                    .await
                }
            }
        }
        UpstreamRoute::Deny => Err(ProxyError::new("ConnectError", "bridge route denied")),
    }
}

#[allow(clippy::too_many_arguments)]
async fn http_connect_tunnel(
    proxy_host: &str,
    proxy_port: u16,
    tls_to_proxy: bool,
    username: &str,
    password: &str,
    target_host: &str,
    target_port: u16,
    counter: &Arc<TrafficCounter>,
    verify: &Verify,
    timeout_secs: f64,
) -> Result<Conn, ProxyError> {
    let mut conn = connect_counting(proxy_host, proxy_port, counter, timeout_secs).await?;
    if tls_to_proxy {
        conn = conn
            .start_tls(verify.client_config(), proxy_host, Some(timeout_secs))
            .await?;
    }
    let authority = if target_host.contains(':') && !target_host.starts_with('[') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = basic_auth_header(username, password) {
        req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    req.push_str("Proxy-Connection: keep-alive\r\n\r\n");
    conn.write(req.as_bytes(), Some(timeout_secs)).await?;

    // Read upstream CONNECT response head.
    let mut head = Vec::with_capacity(512);
    loop {
        let chunk = conn.read(4096, Some(timeout_secs)).await?;
        if chunk.is_empty() {
            return Err(ProxyError::new(
                "ProxyError",
                "upstream proxy closed during CONNECT",
            ));
        }
        head.extend_from_slice(&chunk);
        if let Some(pos) = find_crlf_crlf(&head) {
            let status_bytes = &head[..pos];
            let leftover = head[pos + 4..].to_vec();
            let first_line = String::from_utf8_lossy(status_bytes);
            let code = first_line
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(0);
            if !(200..300).contains(&code) {
                return Err(ProxyError::new(
                    "ProxyError",
                    format!("upstream CONNECT rejected with HTTP {code}"),
                ));
            }
            let (io, mut pending) = conn.into_parts();
            if !leftover.is_empty() {
                let mut combined = leftover;
                combined.extend(pending);
                pending = combined;
            }
            return Ok(Conn::from_parts(io, pending));
        }
        if head.len() > MAX_HEADER_BYTES {
            return Err(ProxyError::new(
                "ProxyError",
                "upstream CONNECT response head too large",
            ));
        }
    }
}

async fn connect_counting(
    host: &str,
    port: u16,
    counter: &Arc<TrafficCounter>,
    timeout_secs: f64,
) -> Result<Conn, ProxyError> {
    let backend = CountingBackend::new(Arc::new(TcpBackend), Arc::clone(counter));
    backend.connect_tcp(host, port, Some(timeout_secs)).await
}

fn basic_auth_header(username: &str, password: &str) -> Option<String> {
    if username.is_empty() && password.is_empty() {
        return None;
    }
    let token = base64::engine::general_purpose::STANDARD
        .encode(format!("{username}:{password}").as_bytes());
    Some(format!("Basic {token}"))
}

fn rewrite_http_request(
    method: &str,
    target: &str,
    version: &str,
    head_str: &str,
    proxy_auth: Option<&str>,
    strip_proxy_headers: bool,
) -> String {
    let mut out = format!("{method} {target} {version}\r\n");
    let mut has_conn = false;
    for line in head_str.split("\r\n").skip(1) {
        if line.is_empty() {
            break;
        }
        let Some((name, _)) = line.split_once(':') else {
            continue;
        };
        let lower = name.trim().to_ascii_lowercase();
        if (lower == "proxy-connection" || lower == "proxy-authorization")
            && (strip_proxy_headers || proxy_auth.is_some())
        {
            continue;
        }
        if lower == "connection" {
            has_conn = true;
            out.push_str("Connection: close\r\n");
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    if !has_conn {
        out.push_str("Connection: close\r\n");
    }
    if let Some(auth) = proxy_auth {
        out.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    out.push_str("\r\n");
    out
}

async fn read_http_head(stream: &mut TcpStream) -> Result<(Vec<u8>, Vec<u8>), String> {
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 4096];
    loop {
        let n = stream
            .read(&mut tmp)
            .await
            .map_err(|e| format!("read client head: {e}"))?;
        if n == 0 {
            return Ok((Vec::new(), Vec::new()));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_crlf_crlf(&buf) {
            let head = buf[..pos + 4].to_vec();
            let rest = buf[pos + 4..].to_vec();
            return Ok((head, rest));
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err("client HTTP head exceeds limit".to_string());
        }
    }
}

fn find_crlf_crlf(data: &[u8]) -> Option<usize> {
    data.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_host_port(authority: &str, default_port: u16) -> Option<(String, u16)> {
    let authority = authority.trim();
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = if let Some(p) = tail.strip_prefix(':') {
            p.parse::<u16>().ok()?
        } else {
            default_port
        };
        return Some((host.to_string(), port));
    }
    if let Some((host, p)) = authority.rsplit_once(':')
        && let Ok(port) = p.parse::<u16>()
    {
        return Some((host.to_string(), port));
    }
    if authority.is_empty() {
        return None;
    }
    Some((authority.to_string(), default_port))
}

fn parse_http_uri(target: &str) -> Option<(String, u16, String)> {
    let rest = target
        .strip_prefix("http://")
        .or_else(|| target.strip_prefix("https://"))?;
    let default_port = if target.starts_with("https://") {
        443
    } else {
        80
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = parse_host_port(authority, default_port)?;
    Some((host, port, path.to_string()))
}
