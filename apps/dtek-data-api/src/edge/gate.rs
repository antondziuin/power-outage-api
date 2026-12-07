//! The admin gate in the edge (P3 slice 3: rust/notes/p3-plan.md 4.2 and 2.3, ADR-031 D4-D6,
//! D10). In front of every request, as the original's middleware runs in front of its routes
//! (`app/main.py:198-212`):
//!
//! 1. What never reaches the original's gate goes to the original untouched, before any Rust
//!    state is read or written: a request line uvicorn's httptools protocol answers with its own
//!    400 (a method llhttp does not know, an authority-form target, a URL `parse_url` refuses,
//!    a byte above 0x7F; [`super::target`]), a Host `McpGateway` refuses (its 400;
//!    [`super::host`]), the MCP host and `/mcp`, `/mcp/`. Every other request is screened, with
//!    the path and query httptools gives the application, whatever its target form, head size
//!    or body framing: the original's middleware sees them too (an absolute-form target routes
//!    its path, `*` is the path `*`, a head of any size), so leaving any of them to it would
//!    split the bearer lockout between two counters.
//! 2. `RequestSecurity`'s public limiter (`app/request_security.py:189-211`) for GET and HEAD
//!    of the five `PUBLIC_DATA_PATHS`, `/api/v1/sources` included (D10): Rust owns that bucket;
//!    the original still counts what it receives, a subset of the same stream, so it is never
//!    stricter. The login bucket stays in the original with the login route.
//! 3. `AdminGate` (`app/admin.py:478-572`): `identify` (session cookie, then Bearer; the
//!    bearer lockout, D4), `_deny` (303, 401, 403, 429). Rust answers every refusal, so the
//!    original never sees a bad Bearer again and its own lockout stays empty; the lockout's
//!    log lines go to the application log (D5, [`super::applog`]).
//!
//! In core mode ([`Gate::with_auth`], routes plan slice R1) the gate takes the core's own
//! `admin` and `request_security`: one `AdminAuth` holds the lockouts and the revocations of the
//! gate, the login and the logout, `RequestSecurity`'s login bucket is counted here too (the
//! login route is the core's), and the lockout's lines go through the core's logger.
//!
//! The client and the scheme are what uvicorn's `ProxyHeadersMiddleware` makes of the door's
//! request ([`forwarded`]). A logout the original answers revokes its session in Rust too
//! ([`Gate::logged_out`]), and `admin_sessions.json` is read again whenever its mtime or size
//! changes (a read that fails is tried again on the next request), so a logout in the original
//! reaches the Rust gate before its next request, also when the original could not save it. The
//! switch `RUST_ANYTHING_UNIT_ADMIN_GATE=original` turns all of it off, read per request as the
//! units' switches are: the edge then works as in slices 1 and 2, and every route that needs
//! the gate goes to the original. Switching drops the lockout and limiter state, as a restart
//! of the original does.

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use admin_auth_rs::port::api::{
    AdminAuth, COOKIE_NAME, Decision, Failure, GateConfig, LOGGER, RequestHead,
    SessionStore, client_key,
};
use axum::body::Body;
use axum::extract::Request;
use axum::http::HeaderMap;
use py_net::ipaddress::{IpAddress, Ipv4, Ipv6, ip_address};
use request_security_rs::port::api::{
    Limited, Limiters, body_limit, limited, too_many_requests,
};
use starlette_compat::headers::from_latin1;

use super::applog::{AppLog, DEBUG, INFO, WARNING};
use super::clock::Clock;
use super::host::request_host;
use super::target;

/// The kill switch of the gate, named as `app wire` names the units' switches.
pub const SWITCH: &str = "RUST_ANYTHING_UNIT_ADMIN_GATE";

/// The original's logout route (`create_admin_router`: `POST /api/admin/logout`).
pub const LOGOUT: &str = "/api/admin/logout";

/// How long the door reads the body of a request it refuses (D6), at most the body limit.
pub const DRAIN_TIME: Duration = Duration::from_secs(10);

/// Bounded drain wait when a refused request carries `Expect: 100-continue` in door mode:
/// short enough that a client withholding its body cannot stall a connection slot for 10 s,
/// while still draining an already-sent body (`head_parity.py` `ADMIN_GATE` `expect 100-continue`).
pub const CONTINUE_DRAIN_TIME: Duration = Duration::from_millis(50);

/// The address the original sees every request come from: the door's own connection.
const DOOR: &str = "127.0.0.1";
/// `--forwarded-allow-ips 127.0.0.1` (deploy/RustSite.Common.ps1, rust/harness/run_original.py).
const TRUSTED: Ipv4 = Ipv4(0x7f00_0001);
/// IPv6 loopback (`::1`), treated equivalently to `127.0.0.1` when stripping local proxy hops.
const TRUSTED_V6: Ipv6 = Ipv6 {
    ip: 1,
    scope_id: None,
};

/// `RUST_ANYTHING_UNIT_ADMIN_GATE=original`: the gate is off.
pub fn switched_off() -> bool {
    std::env::var(SWITCH).is_ok_and(|value| value == "original")
}

/// What the gate does with a request.
#[derive(Debug)]
pub enum Screen {
    /// The original answers it, and no Rust state was read or written for it.
    Original,
    /// The edge answers it: a limiter 429 or a refusal of the gate.
    Answer(Answer),
    /// It passed; a Rust route may answer it, or the original.
    Pass(Gated),
}

/// An answer of the gate, as Starlette built it, before the edge's finishing.
#[derive(Debug)]
pub struct Answer {
    pub response: starlette_compat::Response,
    /// The route path the security headers are chosen by.
    pub route_path: String,
    /// `BodyLimitMiddleware`'s limit for the path: what the door reads of the body at most.
    pub body_limit: usize,
}

/// What the gate decided for a request it let through, in the request's extensions for the
/// routes (`_is_admin_page_request`, `require_admin`) and for `private_send` (the edge's
/// [`super::answer`]).
#[derive(Debug, Clone)]
pub struct Gated {
    pub decision: Decision,
    /// The request as the original's middleware reads it.
    pub head: Arc<RequestHead>,
}

/// `admin_sessions.json` and the mtime and size it had when it was last read.
#[derive(Debug)]
struct SessionsFile {
    path: PathBuf,
    seen: Mutex<Option<(SystemTime, u64)>>,
}

/// The gate's state: the original's `admin` (`AdminAuth`), `request_security` (its two
/// limiters: in door mode Rust uses the public one, in core mode both) and the application log
/// (`None`: the core's logger, `log` facade).
pub struct Gate {
    auth: Arc<AdminAuth>,
    config: GateConfig,
    limiters: Arc<Limiters>,
    sessions: Option<SessionsFile>,
    log: Option<AppLog>,
    clock: Clock,
    /// Core mode: the login route is Rust's, so `RequestSecurity`'s login bucket is too.
    owns_login: bool,
}

impl std::fmt::Debug for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gate")
            .field("configured", &self.auth.configured())
            .field("sessions", &self.sessions)
            .field("log", &self.log)
            .finish_non_exhaustive()
    }
}

/// The mtime and size of a file; `None` when it cannot be stat'ed.
fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.modified().ok()?, metadata.len()))
}

impl Gate {
    /// Core mode (routes plan slice R1): the gate over the core's own `admin` and
    /// `request_security`, so the gate, the login and the logout share one `AdminAuth` (its
    /// lockouts and revocations) and both limiters, as in the original's process. The core
    /// writes `admin_sessions.json` itself, so it is never read again; the lockout's lines go
    /// through the core's logger.
    pub fn with_auth(auth: Arc<AdminAuth>, limiters: Arc<Limiters>, clock: Clock) -> Gate {
        Gate {
            auth,
            config: GateConfig::app(),
            limiters,
            sessions: None,
            log: None,
            clock,
            owns_login: true,
        }
    }

    /// The original's `admin`, for the routes that read it (`GET /api/admin/session`; in core
    /// mode also login and logout).
    pub fn auth(&self) -> &AdminAuth {
        &self.auth
    }

    /// The gate for one request; `mcp_host` is `Settings.mcp_host`.
    pub fn screen(&self, request: &Request, mcp_host: &str) -> Screen {
        // The request line as the proxy writes it (hyper writes the `Uri` as it displays) and
        // the scope uvicorn's httptools protocol makes of it: `http://host/x` routes `/x`, `*`
        // is the path `*`, and a method llhttp does not know, a target `parse_url` refuses
        // (`host:port`, a port over 65535) or a byte above 0x7F get uvicorn's own 400.
        let target = request.uri().to_string();
        let Some(scope) = target::scope(request.method().as_str(), target.as_bytes()) else {
            return Screen::Original;
        };
        let path = scope.path.clone();
        let Some(host) = request_host(request.headers()) else {
            return Screen::Original;
        };
        let dedicated = !mcp_host.is_empty() && host == mcp_host;
        if dedicated || path == "/mcp" || path == "/mcp/" {
            return Screen::Original;
        }
        let head = request_head(request, scope);
        let refuse = |response| {
            Screen::Answer(Answer {
                response,
                route_path: head.path.clone(),
                body_limit: body_limit(&head.path),
            })
        };
        let limiter = match limited(&head.method, &head.path) {
            Some(Limited::Public) => Some(&self.limiters.public),
            Some(Limited::Login) if self.owns_login => Some(&self.limiters.login),
            _ => None,
        };
        if let Some(limiter) = limiter
            && let Some(wait) = limiter.retry_after(&client_key(head.client.as_deref()))
        {
            return refuse(too_many_requests(wait));
        }
        self.refresh_sessions();
        let gated = self.config.decide(&self.auth, &head);
        if let Some(failure) = &gated.failure {
            self.log_failure(failure);
        }
        match gated.decision {
            Decision::Deny(denial) => refuse(denial.response()),
            decision => Screen::Pass(Gated {
                decision,
                head: Arc::new(head),
            }),
        }
    }

    /// Takes the revocations of `admin_sessions.json` again when its mtime or size changed
    /// since the last read (the original's logout rewrites it before it answers). A read that
    /// fails (a sharing violation while the original replaces the file, a damaged file) is
    /// tried again on the next request: the stamp it saw is not taken as read. Until then the
    /// gate keeps the last state and the logouts it saw itself ([`Gate::logged_out`]).
    fn refresh_sessions(&self) {
        let Some(sessions) = &self.sessions else {
            return;
        };
        let mut seen = sessions.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let before = stamp(&sessions.path);
        if *seen == before || before.is_none() {
            return;
        }
        let Ok(store) = SessionStore::read(&sessions.path, self.clock.now()) else {
            return;
        };
        self.auth.reload(store);
        // A file replaced while it was read is read again on the next request.
        let after = stamp(&sessions.path);
        *seen = if after == before { before } else { None };
    }

    /// The original answered `POST /api/admin/logout` with a success: its handler ran
    /// `admin.revoke(request.cookies.get(COOKIE_NAME))`. The same session is revoked in Rust,
    /// in memory, so the gate refuses the cookie at once, also when the original could not save
    /// the revocation to `admin_sessions.json` (it only logs that and answers 200).
    pub fn logged_out(&self, head: &RequestHead) {
        self.auth.revoke(head.cookie(COOKIE_NAME).as_deref());
    }

    /// `log.debug(...)` and, once the client is locked out, `log.warning(...)` of
    /// `record_failure` (`app/admin.py:461-464`).
    pub fn log_failure(&self, failure: &Failure) {
        self.log(DEBUG, &failure.debug_message());
        if let Some(warning) = failure.warning_message() {
            self.log(WARNING, &warning);
        }
    }

    /// `logging.getLogger("power.admin").log(level, message)`: the application log in door
    /// mode, the core's logger in core mode.
    pub fn log(&self, level: i64, message: &str) {
        match &self.log {
            Some(log) => log.log(level, LOGGER, message, self.clock.now_ns()),
            None if level >= WARNING => log_facade::warn!(target: LOGGER, "{message}"),
            None if level >= INFO => log_facade::info!(target: LOGGER, "{message}"),
            None => log_facade::debug!(target: LOGGER, "{message}"),
        }
    }
}

/// Unwraps IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to plain IPv4 so loopback checks and
/// `client_key` treat dual-stack sockets uniformly.
fn canonical_ip(ip: std::net::IpAddr) -> std::net::IpAddr {
    match ip {
        std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => std::net::IpAddr::V4(v4),
            None => std::net::IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

/// The TCP peer IP attached by [`crate::server`], if this request arrived over a real socket.
pub fn peer_ip(extensions: &axum::http::Extensions) -> Option<std::net::IpAddr> {
    extensions
        .get::<crate::server::PeerAddr>()
        .map(|peer| peer.0.ip())
}

/// The ASGI scope the original's middleware reads, behind the door: the method, the path and
/// the raw query as uvicorn gives them ([`target::scope`]), the fields in the order the proxy
/// passes them on, and the client and scheme of [`forwarded_for_peer`].
pub fn request_head(request: &Request, scope: target::Scope) -> RequestHead {
    let (client, scheme) = forwarded_for_peer(request.headers(), peer_ip(request.extensions()));
    RequestHead {
        method: request.method().as_str().to_string(),
        path: scope.path,
        root_path: String::new(),
        query: scope.query,
        scheme,
        client: Some(client),
        headers: request
            .headers()
            .iter()
            .map(|(name, value)| (name.as_str().as_bytes().to_vec(), value.as_bytes().to_vec()))
            .collect(),
    }
}

/// uvicorn's `ProxyHeadersMiddleware` (`uvicorn/middleware/proxy_headers.py`) for a request
/// from the door at 127.0.0.1, which is trusted: the scheme from the last `X-Forwarded-Proto`
/// (latin-1, `str.strip`, one of http/https/ws/wss), the client from the last
/// `X-Forwarded-For`: its rightmost entry that is not 127.0.0.1 or ::1, else its first; an empty
/// result keeps 127.0.0.1. Returns `(client host, scheme)`.
#[cfg(test)]
pub fn forwarded(headers: &HeaderMap) -> (String, String) {
    forwarded_for_peer(headers, None)
}

/// uvicorn's `ProxyHeadersMiddleware` (`uvicorn/middleware/proxy_headers.py`), gated on the TCP
/// peer address: `X-Forwarded-Proto` and `X-Forwarded-For` are honored **only** when the peer is
/// a trusted loopback proxy (`127.0.0.1`, `::1`, or `None` for in-process unit calls). Any
/// non-loopback peer keeps its own IP address and `"http"`, ignoring caller-supplied forwarding
/// headers completely.
pub fn forwarded_for_peer(headers: &HeaderMap, peer: Option<std::net::IpAddr>) -> (String, String) {
    let peer = peer.map(canonical_ip);
    if let Some(ip) = peer
        && !ip.is_loopback()
    {
        return (ip.to_string(), "http".to_string());
    }
    let last = |name: &str| {
        headers
            .get_all(name)
            .iter()
            .next_back()
            .map(|value| from_latin1(value.as_bytes()))
    };
    let mut scheme = "http".to_string();
    if let Some(proto) = last("x-forwarded-proto") {
        let proto = py_text::strip(&proto);
        if matches!(proto, "http" | "https" | "ws" | "wss") {
            scheme = proto.to_string();
        }
    }
    let mut client = peer.map_or_else(|| DOOR.to_string(), |ip| ip.to_string());
    if let Some(value) = last("x-forwarded-for") {
        let hosts: Vec<&str> = value.split(',').map(py_text::strip).collect();
        let trusted = |host: &&str| {
            !host.is_empty()
                && ip_address(host)
                    .is_ok_and(|ip| ip == IpAddress::V4(TRUSTED) || ip == IpAddress::V6(TRUSTED_V6))
        };
        let host = hosts
            .iter()
            .rev()
            .find(|host| !trusted(host))
            .or_else(|| hosts.first())
            .copied()
            .unwrap_or_default();
        if !host.is_empty() {
            client = host.to_string();
        }
    }
    (client, scheme)
}

/// D6: reads the body of a refused request, at most `limit` bytes and for at most
/// [`DRAIN_TIME`], so that the client gets the answer instead of a reset. A body read to its
/// end leaves the connection open; otherwise hyper closes it after the answer.
pub async fn drain(body: Body, limit: usize) {
    drain_within(body, limit, DRAIN_TIME).await;
}

/// [`drain`] with an explicit deadline duration (`within`).
pub async fn drain_within(mut body: Body, limit: usize, within: Duration) {
    use hyper::body::Body as _;
    let deadline = tokio::time::Instant::now() + within;
    let mut received = 0usize;
    loop {
        let frame = std::future::poll_fn(|context| Pin::new(&mut body).poll_frame(context));
        match tokio::time::timeout_at(deadline, frame).await {
            Ok(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    received = received.saturating_add(data.len());
                    if received > limit {
                        return;
                    }
                }
            }
            _ => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    /// `make_fixtures.py` ran uvicorn's ProxyHeadersMiddleware and `client_key` on each list.
    #[test]
    fn client_and_scheme_are_uvicorn_s() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/client.json")).expect("JSON");
        let cases = fixture.as_array().expect("a list");
        assert!(cases.len() > 50);
        for case in cases {
            let mut headers = HeaderMap::new();
            for pair in case["headers"].as_array().expect("headers") {
                let name = pair[0].as_str().expect("a name");
                let value: Vec<u8> = pair[1]
                    .as_str()
                    .expect("a value")
                    .chars()
                    .map(|c| u8::try_from(u32::from(c)).expect("latin-1"))
                    .collect();
                headers.append(
                    axum::http::HeaderName::from_bytes(name.as_bytes()).expect("a name"),
                    HeaderValue::from_bytes(&value).expect("a value"),
                );
            }
            let (client, scheme) = forwarded(&headers);
            assert_eq!(scheme, case["scheme"].as_str().expect("scheme"), "{case}");
            assert_eq!(
                client_key(Some(&client)),
                case["client_key"].as_str().expect("client_key"),
                "{case}"
            );
        }
    }

    #[tokio::test]
    async fn a_refused_body_is_read_up_to_the_limit() {
        let started = tokio::time::Instant::now();
        drain(Body::from(vec![b'x'; 5000]), 1024).await;
        drain(Body::from(vec![b'x'; 10]), 1024).await;
        drain(Body::empty(), 0).await;
        assert!(started.elapsed() < DRAIN_TIME);
    }

    #[test]
    fn non_loopback_peer_ignores_spoofed_forwarding_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));

        let remote_v4: std::net::IpAddr = "198.51.100.42".parse().expect("ipv4");
        assert_eq!(
            forwarded_for_peer(&headers, Some(remote_v4)),
            ("198.51.100.42".to_string(), "http".to_string())
        );

        let remote_v6: std::net::IpAddr = "2001:db8::5".parse().expect("ipv6");
        assert_eq!(
            forwarded_for_peer(&headers, Some(remote_v6)),
            ("2001:db8::5".to_string(), "http".to_string())
        );

        let mapped_remote: std::net::IpAddr = "::ffff:198.51.100.42".parse().expect("mapped");
        assert_eq!(
            forwarded_for_peer(&headers, Some(mapped_remote)),
            ("198.51.100.42".to_string(), "http".to_string())
        );

        // Direct non-loopback peer without XFF keeps its own IP, never falling back to 127.0.0.1.
        assert_eq!(
            forwarded_for_peer(&HeaderMap::new(), Some(remote_v4)),
            ("198.51.100.42".to_string(), "http".to_string())
        );
    }

    #[test]
    fn loopback_peer_strips_ipv4_and_ipv6_local_hops() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.9, ::1, 127.0.0.1"),
        );
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));

        let v4_loopback: std::net::IpAddr = "127.0.0.1".parse().expect("v4 loopback");
        assert_eq!(
            forwarded_for_peer(&headers, Some(v4_loopback)),
            ("203.0.113.9".to_string(), "https".to_string())
        );

        let v6_loopback: std::net::IpAddr = "::1".parse().expect("v6 loopback");
        let mut v6_headers = HeaderMap::new();
        v6_headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.9, ::1"),
        );
        v6_headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        assert_eq!(
            forwarded_for_peer(&v6_headers, Some(v6_loopback)),
            ("203.0.113.9".to_string(), "https".to_string())
        );
        assert_eq!(
            forwarded_for_peer(&HeaderMap::new(), Some(v6_loopback)),
            ("::1".to_string(), "http".to_string())
        );

        let mapped_loopback: std::net::IpAddr = "::ffff:127.0.0.1".parse().expect("mapped");
        assert_eq!(
            forwarded_for_peer(&headers, Some(mapped_loopback)),
            ("203.0.113.9".to_string(), "https".to_string())
        );
    }

    #[test]
    fn request_head_respects_peer_addr_extension() {
        let mut request = Request::builder()
            .method("GET")
            .uri("/api/v1/sources")
            .header("x-forwarded-for", "1.2.3.4")
            .header("x-forwarded-proto", "https")
            .body(Body::empty())
            .expect("request");
        let peer: std::net::SocketAddr = "198.51.100.99:54321".parse().expect("addr");
        request
            .extensions_mut()
            .insert(crate::server::PeerAddr(peer));
        let scope = target::scope("GET", b"/api/v1/sources").expect("scope");
        let head = request_head(&request, scope);
        assert_eq!(head.client.as_deref(), Some("198.51.100.99"));
        assert_eq!(head.scheme, "http");
    }
}
