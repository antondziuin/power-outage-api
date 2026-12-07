//! SOCKS4/SOCKS4a and SOCKS5h: the CONNECT packets and the network backends that open a
//! tunnel through the proxy (`proxy.py:380-852`).

use std::sync::Arc;

use py_net::ipaddress::{Ipv4, Ipv6};
use py_text::PyInt;

use super::config::{ProxyConfig, ProxyFields};
use super::error::{ProxyError, hex2_lower};
use super::http::BoxFuture;
use super::wire::{Conn, LogFn, NetworkBackend};

pub const SOCKS4_VERSION: u8 = 0x04;
pub const SOCKS4_CMD_CONNECT: u8 = 0x01;
pub const SOCKS4_REPLY_GRANTED: u8 = 0x5A;
pub const SOCKS5_VERSION: u8 = 0x05;
pub const SOCKS5_AUTH_NONE: u8 = 0x00;
pub const SOCKS5_AUTH_PASSWORD: u8 = 0x02;
pub const SOCKS5_CMD_CONNECT: u8 = 0x01;
pub const SOCKS5_ATYP_IPV4: u8 = 0x01;
pub const SOCKS5_ATYP_DOMAIN: u8 = 0x03;
pub const SOCKS5_ATYP_IPV6: u8 = 0x04;

/// `SOCKS4_REPLY_CODES.get(rep, "Unknown SOCKS4 error")`.
pub fn socks4_reason(rep: u8) -> &'static str {
    match rep {
        0x5A => "Request granted",
        0x5B => "Request rejected or failed",
        0x5C => "Cannot connect to identd on the client",
        0x5D => "Client and identd report different user-ids",
        _ => "Unknown SOCKS4 error",
    }
}

/// `SOCKS5_REPLY_CODES.get(rep, "Unknown SOCKS5 error")`.
pub fn socks5_reason(rep: u8) -> &'static str {
    match rep {
        0x00 => "Succeeded",
        0x01 => "General SOCKS server failure",
        0x02 => "Connection not allowed by ruleset",
        0x03 => "Network unreachable",
        0x04 => "Host unreachable",
        0x05 => "Connection refused",
        0x06 => "TTL expired",
        0x07 => "Command not supported",
        0x08 => "Address type not supported",
        _ => "Unknown SOCKS5 error",
    }
}

/// A `port` argument: `int(port)` (or the error it raises) and `repr(port)`.
pub struct PortArg {
    pub value: Result<PyInt, ProxyError>,
    pub repr: String,
}

impl PortArg {
    pub fn of(port: i64) -> PortArg {
        PortArg {
            value: Ok(PyInt::Small(port)),
            repr: port.to_string(),
        }
    }

    /// The port when `int(port)` is in 1..=65535; else the error the packet builder raises.
    fn check(&self, bad: impl FnOnce(String) -> ProxyError) -> Result<u16, ProxyError> {
        let value = self.value.clone()?;
        u16::try_from(value.saturating_i64())
            .ok()
            .filter(|p| *p >= 1)
            .ok_or_else(|| bad(self.repr.clone()))
    }
}

/// `(text or "").strip().strip("[]").rstrip(".")`.
pub fn clean_host(text: &str) -> &str {
    py_text::strip(text)
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
}

/// `_is_domain_host(host)`: a non-empty host that is not an IP address.
pub fn is_domain_host(host: &str) -> bool {
    let clean = clean_host(host);
    py_net::ipaddress::ip_address(clean).is_err() && !clean.is_empty()
}

/// `build_socks4_connect_request(host, port, resolved_ipv4=..., username=...)`.
pub fn build_socks4_connect_request(
    host: &str,
    port: i64,
    resolved_ipv4: Option<&str>,
    username: &str,
) -> Result<Vec<u8>, ProxyError> {
    let source = resolved_ipv4.filter(|r| !r.is_empty()).unwrap_or(host);
    socks4_request(
        source,
        &py_text::repr(host),
        &PortArg::of(port),
        username.as_bytes(),
    )
}

/// The SOCKS4/SOCKS4a packet of `clean_host(source)`; `host_repr` is `repr(host)`.
pub fn socks4_request(
    source: &str,
    host_repr: &str,
    port: &PortArg,
    user: &[u8],
) -> Result<Vec<u8>, ProxyError> {
    let clean = clean_host(source);
    if clean.is_empty() {
        return Err(ProxyError::socks4("Порожнє ім'я хоста для SOCKS4", None));
    }
    let port =
        port.check(|r| ProxyError::socks4(format!("Некоректний порт для SOCKS4: {r}"), None))?;
    if user.contains(&0) || user.len() > 255 {
        return Err(ProxyError::socks4("Некоректний USERID SOCKS4", None));
    }
    let mut packet = vec![SOCKS4_VERSION, SOCKS4_CMD_CONNECT];
    packet.extend(port.to_be_bytes());
    if let Ok(ip) = Ipv4::parse(clean) {
        packet.extend(ip.0.to_be_bytes());
        packet.extend(user);
        packet.push(0);
        return Ok(packet);
    }
    if Ipv6::parse(clean).is_ok() {
        return Err(ProxyError::socks4(
            format!("Протокол SOCKS4 не підтримує IPv6-адреси: {host_repr}"),
            None,
        ));
    }
    let host = py_net::idna::encode(clean).map_err(|_| {
        ProxyError::socks4(
            format!("Некоректне доменне ім'я для SOCKS4a: {host_repr}"),
            None,
        )
    })?;
    if !(1..=255).contains(&host.len()) || host.contains('\0') {
        return Err(ProxyError::socks4(
            format!("Некоректна довжина доменного імені для SOCKS4a: {host_repr}"),
            None,
        ));
    }
    packet.extend([0, 0, 0, 1]);
    packet.extend(user);
    packet.push(0);
    packet.extend(host.as_bytes());
    packet.push(0);
    Ok(packet)
}

/// `build_socks5h_connect_request(host, port)`: ATYP 0x03, the name resolved by the proxy.
pub fn build_socks5h_connect_request(host: &str, port: i64) -> Result<Vec<u8>, ProxyError> {
    socks5h_request(host, &py_text::repr(host), &PortArg::of(port))
}

/// [`build_socks5h_connect_request`] with `int(port)` and `repr(host)` as the caller gives them.
pub fn socks5h_request(host: &str, host_repr: &str, port: &PortArg) -> Result<Vec<u8>, ProxyError> {
    let clean = clean_host(host);
    if clean.is_empty() {
        return Err(ProxyError::socks5("Порожнє ім'я хоста для SOCKS5h", None));
    }
    let name = py_net::idna::encode(clean).map_err(|_| {
        ProxyError::socks5(
            format!("Некоректне доменне ім'я для SOCKS5h: {host_repr}"),
            None,
        )
    })?;
    if !(1..=255).contains(&name.len()) {
        return Err(ProxyError::socks5(
            format!("Довжина доменного імені поза межами 1..255 байтів: {host_repr}"),
            None,
        ));
    }
    let port =
        port.check(|r| ProxyError::socks5(format!("Некоректний порт для SOCKS5h: {r}"), None))?;
    let mut packet = vec![SOCKS5_VERSION, SOCKS5_CMD_CONNECT, 0, SOCKS5_ATYP_DOMAIN];
    packet.push(name.len() as u8);
    packet.extend(name.as_bytes());
    packet.extend(port.to_be_bytes());
    Ok(packet)
}

/// The proxy endpoint and timeouts a backend was made with.
#[derive(Clone)]
pub struct BackendConfig {
    pub proxy_host: String,
    pub proxy_port: u16,
    pub username: String,
    pub password: String,
    pub connect_timeout: f64,
    pub read_timeout: f64,
    pub write_timeout: f64,
    pub backend: Arc<dyn NetworkBackend>,
    pub log: LogFn,
}

impl BackendConfig {
    /// The timeouts of one connection: connect (the request's, else the backend's), and write
    /// and read never below it.
    fn effective(&self, timeout: Option<f64>) -> (f64, f64, f64) {
        let connect = timeout.unwrap_or(self.connect_timeout);
        (
            connect,
            connect.max(self.write_timeout),
            connect.max(self.read_timeout),
        )
    }

    fn at(&self) -> String {
        format!("{}:{}", self.proxy_host, self.proxy_port)
    }
}

fn is_io_error(e: &ProxyError) -> bool {
    matches!(e.class.as_str(), "ReadError" | "ReadTimeout" | "WriteError")
}

/// `Socks5hNetworkBackend`: SOCKS5 with remote DNS, optional RFC 1929 authentication.
#[derive(Clone)]
pub struct Socks5hBackend {
    pub config: BackendConfig,
}

impl Socks5hBackend {
    /// Checks the credentials as `ProxyConfig(proxy_type="socks5h", ...)` does.
    pub fn new(config: BackendConfig) -> Result<Self, ProxyError> {
        ProxyConfig::new(ProxyFields {
            proxy_type: Ok("socks5h".into()),
            username: Some(config.username.clone()),
            password: Some(config.password.clone()),
            ..ProxyFields::default()
        })?;
        Ok(Socks5hBackend { config })
    }

    /// `connect_tcp(host, port, timeout)`: a stream tunnelled to `host:port`.
    pub async fn connect_tcp(
        &self,
        host: &str,
        port: u16,
        timeout: Option<f64>,
    ) -> Result<Conn, ProxyError> {
        let c = &self.config;
        let (connect, write, read) = c.effective(timeout);
        let mut stream = c
            .backend
            .connect_tcp(&c.proxy_host, c.proxy_port, Some(connect))
            .await?;
        match self
            .handshake(&mut stream, host, port, connect, write, read)
            .await
        {
            Ok(()) => Ok(stream),
            Err(e) => {
                stream.close().await;
                Err(e)
            }
        }
    }

    async fn handshake(
        &self,
        stream: &mut Conn,
        host: &str,
        port: u16,
        connect: f64,
        write: f64,
        read: f64,
    ) -> Result<(), ProxyError> {
        let c = &self.config;
        let method_requested = if c.username.is_empty() {
            SOCKS5_AUTH_NONE
        } else {
            SOCKS5_AUTH_PASSWORD
        };
        let greeting = async {
            stream
                .write(&[SOCKS5_VERSION, 1, method_requested], Some(connect))
                .await?;
            stream.read_exact(2, Some(connect)).await
        };
        let greeting = greeting.await.map_err(|e| {
            if is_io_error(&e) {
                ProxyError::mismatch(format!(
                    "Порт {} не відповів на вітання SOCKS5 ({})",
                    c.at(),
                    e.class
                ))
            } else {
                e
            }
        })?;
        if greeting.len() < 2 {
            return Err(ProxyError::mismatch(format!(
                "Проксі {} закрив з'єднання під час рукостискання SOCKS5",
                c.at()
            )));
        }
        let (ver, method) = (greeting[0], greeting[1]);
        if ver != SOCKS5_VERSION {
            return Err(ProxyError::mismatch(format!(
                "Порт {} відповів не за протоколом SOCKS5 (0x{})",
                c.at(),
                hex2_lower(i64::from(ver))
            )));
        }
        if method != method_requested {
            return Err(ProxyError::auth(
                "SOCKS5 проксі відхилив налаштований метод авторизації",
            ));
        }
        if method == SOCKS5_AUTH_PASSWORD {
            let (user, password) = (c.username.as_bytes(), c.password.as_bytes());
            if !(1..=255).contains(&user.len()) || !(1..=255).contains(&password.len()) {
                return Err(ProxyError::auth(
                    "SOCKS5 потребує імені користувача та пароля довжиною 1..255 байтів",
                ));
            }
            let mut packet = vec![1, user.len() as u8];
            packet.extend(user);
            packet.push(password.len() as u8);
            packet.extend(password);
            stream.write(&packet, Some(write)).await?;
            if stream.read_exact(2, Some(read)).await? != [1, 0] {
                return Err(ProxyError::auth("SOCKS5 проксі відхилив авторизацію"));
            }
        }
        let packet = build_socks5h_connect_request(host, i64::from(port))?;
        stream.write(&packet, Some(write)).await?;
        let head = stream.read_exact(4, Some(read)).await?;
        if head.len() < 4 {
            return Err(ProxyError::socks5(
                format!(
                    "Неповна відповідь SOCKS5 CONNECT від {} для {host}:{port}",
                    c.at()
                ),
                None,
            ));
        }
        let (rep_ver, rep, atyp) = (head[0], head[1], head[3]);
        if rep_ver != SOCKS5_VERSION {
            return Err(ProxyError::mismatch(format!(
                "Некоректна версія у відповіді SOCKS5 від {} (0x{})",
                c.at(),
                hex2_lower(i64::from(rep_ver))
            )));
        }
        let bound = async {
            match atyp {
                SOCKS5_ATYP_IPV4 => stream.read_exact(6, Some(connect)).await.map(drop),
                SOCKS5_ATYP_DOMAIN => {
                    let length = stream.read_exact(1, Some(connect)).await?;
                    if let Some(n) = length.first() {
                        stream
                            .read_exact(usize::from(*n) + 2, Some(connect))
                            .await?;
                    }
                    Ok(())
                }
                SOCKS5_ATYP_IPV6 => stream.read_exact(18, Some(connect)).await.map(drop),
                _ => Ok(()),
            }
        };
        if let Err(e) = bound.await
            && rep == 0
        {
            return Err(e);
        }
        if rep != 0 {
            let reason = socks5_reason(rep);
            let code = hex2_lower(i64::from(rep));
            if rep == 0x04 || rep == 0x03 {
                (c.log)(
                    "WARNING",
                    format!(
                        "Проксі {} повернув SOCKS5 0x{code} ({reason}) для {host}:{port} — \
                         стільникова мережа на телефоні тимчасово недоступна",
                        c.at()
                    ),
                );
                return Err(ProxyError::host_unreachable(
                    format!(
                        "SOCKS5 помилка 0x{code} ({reason}) для {host}:{port}: \
                         стільникова мережа на телефоні тимчасово недоступна"
                    ),
                    i64::from(rep),
                ));
            }
            (c.log)(
                "WARNING",
                format!(
                    "Проксі {} повернув помилку SOCKS5 0x{code} ({reason}) для {host}:{port}",
                    c.at()
                ),
            );
            return Err(ProxyError::socks5(
                format!("SOCKS5 помилка 0x{code} ({reason}) для {host}:{port}"),
                Some(i64::from(rep)),
            ));
        }
        Ok(())
    }
}

/// `resolve_ipv4(host, port)`: the first IPv4 address of `host`, `None` on failure.
pub type ResolveFn = Arc<dyn Fn(String, u16) -> BoxFuture<'static, Option<String>> + Send + Sync>;

/// `_resolve_ipv4`: the system resolver, IPv4 only, through net-guard's `getaddrinfo` (asyncio's
/// `loop.getaddrinfo`, which the guard checks for address literals too; ADR-033 D18).
pub fn system_resolver() -> ResolveFn {
    Arc::new(|host: String, port: u16| {
        Box::pin(async move {
            let addrs = net_guard::getaddrinfo(&host, port).await.ok()?;
            addrs
                .into_iter()
                .find(|a| a.is_ipv4())
                .map(|a| a.ip().to_string())
        })
    })
}

/// Resolves `host` via `net_guard::getaddrinfo` (or parses a literal IP) and verifies that every
/// resolved address is globally routable, returning the first global IP literal for pinning.
pub async fn resolve_public_proxy_host(host: &str, port: u16) -> Result<String, ProxyError> {
    let cleaned = clean_host(host);
    if cleaned.is_empty() {
        return Err(ProxyError::value("empty proxy host"));
    }
    if let Ok(ip) = py_net::ipaddress::ip_address(cleaned) {
        return if ip.is_global() {
            Ok(cleaned.to_string())
        } else {
            Err(ProxyError::value("non-global proxy IP"))
        };
    }
    let ascii =
        py_net::idna::encode(cleaned).map_err(|_| ProxyError::value("invalid proxy domain"))?;
    let addrs = net_guard::getaddrinfo(&ascii, port)
        .await
        .map_err(|e| ProxyError::new("ConnectError", e.to_string()))?;
    let mut first_ip = None;
    for addr in addrs {
        let text = addr.ip().to_string();
        let is_global = py_net::ipaddress::ip_address(&text).is_ok_and(|ip| ip.is_global());
        if !is_global {
            return Err(ProxyError::value(
                "proxy hostname resolves to non-global IP",
            ));
        }
        if first_ip.is_none() {
            first_ip = Some(text);
        }
    }
    first_ip.ok_or_else(|| ProxyError::new("ConnectError", "no addresses resolved"))
}

/// `Socks4NetworkBackend`: SOCKS4a, falling back to plain SOCKS4 with a locally resolved IPv4
/// address when the proxy rejects the domain form (0x5B).
#[derive(Clone)]
pub struct Socks4Backend {
    pub config: BackendConfig,
    pub resolve_ipv4: ResolveFn,
}

impl Socks4Backend {
    pub fn new(config: BackendConfig, resolve_ipv4: Option<ResolveFn>) -> Result<Self, ProxyError> {
        if !config.password.is_empty() {
            return Err(ProxyError::value(
                "SOCKS4 does not support password authentication",
            ));
        }
        Ok(Socks4Backend {
            config,
            resolve_ipv4: resolve_ipv4.unwrap_or_else(system_resolver),
        })
    }

    async fn handshake(
        &self,
        host: &str,
        port: u16,
        resolved_ipv4: Option<&str>,
        timeout: Option<f64>,
    ) -> Result<(Conn, [u8; 8]), ProxyError> {
        let c = &self.config;
        let (connect, write, read) = c.effective(timeout);
        let mut stream = c
            .backend
            .connect_tcp(&c.proxy_host, c.proxy_port, Some(connect))
            .await?;
        let result = async {
            let source = resolved_ipv4.filter(|r| !r.is_empty()).unwrap_or(host);
            let packet = socks4_request(
                source,
                &py_text::repr(host),
                &PortArg::of(i64::from(port)),
                c.username.as_bytes(),
            )?;
            let reply = async {
                stream.write(&packet, Some(write)).await?;
                stream.read_exact(8, Some(read)).await
            };
            let reply = reply.await.map_err(|e| {
                if is_io_error(&e) {
                    ProxyError::mismatch(format!(
                        "Порт {} не відповів за протоколом SOCKS4 ({})",
                        c.at(),
                        e.class
                    ))
                } else {
                    e
                }
            })?;
            let reply: [u8; 8] = reply.try_into().map_err(|_| {
                ProxyError::mismatch(format!(
                    "Проксі {} закрив з'єднання під час рукостискання SOCKS4",
                    c.at()
                ))
            })?;
            if reply[0] != 0 && reply[0] != SOCKS4_VERSION {
                return Err(ProxyError::mismatch(format!(
                    "Порт {} відповів не за протоколом SOCKS4 (VN=0x{})",
                    c.at(),
                    hex2_lower(i64::from(reply[0]))
                )));
            }
            Ok(reply)
        }
        .await;
        match result {
            Ok(reply) => Ok((stream, reply)),
            Err(e) => {
                stream.close().await;
                Err(e)
            }
        }
    }

    /// `connect_tcp(host, port, timeout)`.
    pub async fn connect_tcp(
        &self,
        host: &str,
        port: u16,
        timeout: Option<f64>,
    ) -> Result<Conn, ProxyError> {
        let (mut stream, reply) = self.handshake(host, port, None, timeout).await?;
        let mut rep = reply[1];
        if rep == SOCKS4_REPLY_GRANTED {
            return Ok(stream);
        }
        stream.close().await;
        if rep == 0x5B
            && is_domain_host(host)
            && let Some(ipv4) = (self.resolve_ipv4)(host.to_string(), port).await
        {
            let (mut stream2, reply2) = self.handshake(host, port, Some(&ipv4), timeout).await?;
            if reply2[1] == SOCKS4_REPLY_GRANTED {
                return Ok(stream2);
            }
            rep = reply2[1];
            stream2.close().await;
        }
        let message = format!(
            "SOCKS4 помилка 0x{} ({}) для {host}:{port}",
            hex2_lower(i64::from(rep)),
            socks4_reason(rep)
        );
        if rep == 0x5B {
            let mut e = ProxyError::host_unreachable(message, i64::from(rep));
            e.code = Some("SOCKS4_0x5B_REJECTED".into());
            return Err(e);
        }
        Err(ProxyError::socks4(message, Some(i64::from(rep))))
    }
}
