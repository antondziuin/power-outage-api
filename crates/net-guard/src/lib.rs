//! The one connect-and-resolve hook of every outbound client (ADR-033 D18,
//! rust/notes/p5-routes-plan.md section 2.2 item 5).
//!
//! Every crate that opens an outbound TCP connection or resolves a name calls this crate instead
//! of `tokio::net`/`std::net` (tests/test_rust_net_guard.py keeps it so). The mode is global and
//! set once by [`install`]:
//!
//! * [`Mode::Any`], the mode before [`install`] runs: every call is the plain tokio or std call it
//!   replaces, with the same results and errors. Door mode and every existing test run so.
//! * [`Mode::Loopback`] (`POWER_OUTBOUND=loopback`): a connection to an address that is not
//!   loopback, and a name lookup of anything but `localhost` or a loopback address text, is
//!   refused before any socket is created or any resolver is asked. The error is the one
//!   rust/harness/hermetic.py's `install_network_guard` raises (`ConnectionRefusedError` with
//!   `ECONNREFUSED`, `socket.gaierror` with `EAI_NONAME`, the same texts; [`Refused`]), and the
//!   installed logger gets one line per refused attempt, starting with [`PREFIX`]
//!   (`run_build.NET_GUARD_PREFIX`).
//!
//! Name lookups run on tokio's blocking pool, as `tokio::net::lookup_host` runs them, until
//! [`install_blocking`] gives a pool of the caller's: core mode gives its tracked pool, so that
//! its clean stop waits for a lookup in flight as for every other blocking job (routes plan
//! section 3.8). The results and errors are the same either way.
//!
//! The rule is stricter than hermetic.py's `_loopback_host`: `localhost` is checked before any
//! stripping, a single balanced `[...]` pair or `%scope` suffix is accepted only on IPv6 address
//! literals (`[::1]`, `::1%lo`), and `ipaddress.ip_address(...).is_loopback or .is_unspecified`
//! of CPython 3.13 decides loopback addresses (`0.0.0.0`, `::` and `::ffff:127.0.0.1` pass;
//! `::ffff:1.1.1.1`, `127.1`, `[localhost]`, `[127.0.0.1]`, the empty name and `*.localhost` do
//! not). In [`Mode::Loopback`], `resolve` and `getaddrinfo` synthesize loopback `SocketAddr`s
//! directly without calling the system resolver.
#![forbid(unsafe_code)]

use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use py_net::ipaddress::{self, IpAddress};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;

/// The start of every line the guard logs (`run_build.NET_GUARD_PREFIX`, GLOSSARY "net-guard
/// line").
pub const PREFIX: &str = "net-guard: ";
/// The environment variable that holds the mode.
pub const VARIABLE: &str = "POWER_OUTBOUND";

/// What the guard lets through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Everything: the plain calls.
    Any,
    /// Loopback addresses and `localhost` only.
    Loopback,
}

impl Mode {
    /// The mode a value of `POWER_OUTBOUND` names: `loopback` or `any`; unset or empty is
    /// `any`. Any other value is an error the caller reports.
    pub fn parse(value: Option<&str>) -> Result<Self, String> {
        match value {
            None | Some("" | "any") => Ok(Self::Any),
            Some("loopback") => Ok(Self::Loopback),
            Some(other) => Err(format!(
                "{VARIABLE} must be loopback or any, not {}",
                py_text::repr(other)
            )),
        }
    }

    /// [`Mode::parse`] of the process's `POWER_OUTBOUND`.
    pub fn from_env() -> Result<Self, String> {
        match std::env::var(VARIABLE) {
            Ok(value) => Self::parse(Some(&value)),
            Err(std::env::VarError::NotPresent) => Self::parse(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(format!("{VARIABLE} is not text")),
        }
    }

    /// The value of `POWER_OUTBOUND` for this mode.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Loopback => "loopback",
        }
    }
}

/// Where the guard writes its lines (one call per line, without the line end).
pub type Logger = Arc<dyn Fn(&str) + Send + Sync>;

/// Writes `line` and a line feed to stderr in one write, so lines of several threads do not
/// mix. The logger rust/app installs: `run_build.py --core` reads stderr with stdout.
pub fn stderr_logger(line: &str) {
    use std::io::Write;
    let text = format!("{line}\n");
    let _ = io::stderr().lock().write_all(text.as_bytes());
}

/// A mode and a logger. The process's guard is the installed one ([`guard`]); tests may build
/// their own.
#[derive(Clone)]
pub struct Guard {
    mode: Mode,
    logger: Option<Logger>,
}

static ANY: Guard = Guard {
    mode: Mode::Any,
    logger: None,
};
static INSTALLED: OnceLock<Guard> = OnceLock::new();

/// [`install`] ran before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlreadyInstalled(pub Mode);

impl fmt::Display for AlreadyInstalled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "net-guard is already installed ({VARIABLE}={})",
            self.0.as_str()
        )
    }
}

impl std::error::Error for AlreadyInstalled {}

/// Sets the process's mode and logger, once. Call it before any outbound client is built; until
/// then the mode is [`Mode::Any`].
pub fn install(
    mode: Mode,
    logger: impl Fn(&str) + Send + Sync + 'static,
) -> Result<(), AlreadyInstalled> {
    INSTALLED
        .set(Guard::new(mode, logger))
        .map_err(|_| AlreadyInstalled(self::mode()))
}

/// The installed guard, or one in [`Mode::Any`] that logs nothing.
pub fn guard() -> &'static Guard {
    INSTALLED.get().unwrap_or(&ANY)
}

/// Blocking work: a name lookup.
pub type Job = Box<dyn FnOnce() + Send>;
type Spawn = Arc<dyn Fn(Job) -> JoinHandle<()> + Send + Sync>;

static BLOCKING: OnceLock<Spawn> = OnceLock::new();

/// Runs every later name lookup of a guarded call (`resolve`, `getaddrinfo`, `connect_host`) on
/// `spawn` (core mode: its tracked blocking pool, `blocking_pool::BlockingPool::spawn`), instead
/// of on tokio's own blocking pool. Once per process: `false` when a pool was given before (it
/// stays).
pub fn install_blocking(spawn: impl Fn(Job) -> JoinHandle<()> + Send + Sync + 'static) -> bool {
    BLOCKING.set(Arc::new(spawn)).is_ok()
}

/// `tokio::net::lookup_host((host, port))`, on the pool of [`install_blocking`] once there is
/// one: an IPv4 or IPv6 literal is the address itself, a name is resolved by the system
/// (`std::net::ToSocketAddrs`, the call tokio makes), and a lookup whose task panicked or was
/// cancelled is the error of its `JoinError`.
async fn lookup_host(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    let Some(spawn) = BLOCKING.get() else {
        return Ok(tokio::net::lookup_host((host, port)).await?.collect());
    };
    if let Some(addr) = literal(host, port) {
        return Ok(vec![addr]);
    }
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let target = (host.to_string(), port);
    let task = spawn(Box::new(move || {
        let resolved = target.to_socket_addrs().map(Iterator::collect);
        let _ = sender.send(resolved);
    }));
    match receiver.await {
        Ok(resolved) => resolved,
        Err(_) => Err(match task.await {
            Err(error) => io::Error::other(error),
            Ok(()) => io::Error::other("the lookup ended without a result"),
        }),
    }
}

/// The installed mode ([`Mode::Any`] before [`install`]).
pub fn mode() -> Mode {
    guard().mode
}

/// A refused attempt: what was refused, as hermetic.py's guard reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refused {
    /// A connection to this address (`NetworkDisabled`, a `ConnectionRefusedError`).
    Connect(SocketAddr),
    /// A name lookup (`socket.gaierror`).
    Lookup { host: String, port: u16 },
    /// Starting a browser, whose own network stack the guard cannot see (cdp).
    Launch(String),
}

impl Refused {
    /// The Python class hermetic.py raises: `ConnectionRefusedError` (its `NetworkDisabled`
    /// subclass) or `gaierror`.
    pub fn class(&self) -> &'static str {
        match self {
            Self::Lookup { .. } => "gaierror",
            Self::Connect(_) | Self::Launch(_) => "ConnectionRefusedError",
        }
    }

    /// `errno.ECONNREFUSED` or `socket.EAI_NONAME` of CPython on this platform.
    pub fn errno(&self) -> i32 {
        match (self, cfg!(windows)) {
            (Self::Lookup { .. }, true) => 11001,
            (Self::Lookup { .. }, false) => -2,
            (_, true) => 10061,
            (_, false) => 111,
        }
    }

    /// The `repr` hermetic.py puts in the text: the address tuple `('1.1.1.1', 443)` or
    /// `('::1', 443, 0, 0)`, or the name `'example.com'`.
    pub fn target_repr(&self) -> String {
        match self {
            Self::Connect(SocketAddr::V4(a)) => format!("('{}', {})", a.ip(), a.port()),
            Self::Connect(SocketAddr::V6(a)) => {
                let ip = ipaddress::Ipv6 {
                    ip: u128::from(*a.ip()),
                    scope_id: None,
                };
                let (port, flow, scope) = (a.port(), a.flowinfo(), a.scope_id());
                format!("('{ip}', {port}, {flow}, {scope})")
            }
            Self::Lookup { host, .. } => py_text::repr(host),
            Self::Launch(program) => py_text::repr(program),
        }
    }

    /// The exception's `strerror` with `target` as the repr (a caller that saw bytes where
    /// hermetic.py would, such as anyio's encoded host, passes their repr).
    pub fn strerror_with(&self, target: &str) -> String {
        match self {
            Self::Connect(_) => format!("Connection refused (hermetic harness: {target})"),
            Self::Lookup { .. } => {
                format!("Name lookup disabled by the hermetic harness: {target}")
            }
            Self::Launch(_) => {
                format!("Connection refused (hermetic harness: browser launch of {target})")
            }
        }
    }

    /// `str(exception)`: `[Errno N] strerror`, with `target` as the repr.
    pub fn text_with(&self, target: &str) -> String {
        format!("[Errno {}] {}", self.errno(), self.strerror_with(target))
    }

    /// The line logged for this attempt, [`PREFIX`] first; one line whatever the name holds.
    pub fn log_line(&self) -> String {
        let what = match self {
            Self::Connect(addr) => format!("connect to {addr}"),
            Self::Lookup { host, port } => {
                format!("lookup of {} port {port}", py_text::repr(host))
            }
            Self::Launch(program) => format!("browser launch of {}", py_text::repr(program)),
        };
        format!("{PREFIX}refused {what} ({VARIABLE}=loopback)")
    }

    /// The `io::Error` the guarded calls return: kind `ConnectionRefused` for a connection or a
    /// launch, `Other` for a lookup, with this value inside ([`refusal`]).
    pub fn into_io(self) -> io::Error {
        let kind = match self {
            Self::Lookup { .. } => io::ErrorKind::Other,
            Self::Connect(_) | Self::Launch(_) => io::ErrorKind::ConnectionRefused,
        };
        io::Error::new(kind, self)
    }
}

impl fmt::Display for Refused {
    /// `str(exception)` of hermetic.py's error.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text_with(&self.target_repr()))
    }
}

impl std::error::Error for Refused {}

/// The refusal inside an error of a guarded call, `None` for any other error.
pub fn refusal(error: &io::Error) -> Option<&Refused> {
    error.get_ref()?.downcast_ref::<Refused>()
}

/// hermetic.py's address rule: IPv4 127.0.0.0/8 or 0.0.0.0, IPv6 `::1` or `::`, and an
/// IPv4-mapped address by its IPv4 address (CPython 3.13's `is_loopback`/`is_unspecified`).
pub fn loopback_ip(ip: IpAddr) -> bool {
    let v4 = |a: Ipv4Addr| a.octets()[0] == 127 || a.is_unspecified();
    match ip {
        IpAddr::V4(a) => v4(a),
        IpAddr::V6(a) => match a.to_ipv4_mapped() {
            Some(mapped) => v4(mapped),
            None => a.is_loopback() || a.is_unspecified(),
        },
    }
}

fn v6_socket_addr(v6: ipaddress::Ipv6, port: u16) -> SocketAddr {
    let scope = v6
        .scope_id
        .as_deref()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::from(v6.ip), port, 0, scope))
}

/// Parses an IPv4 or IPv6 host literal (allowing a single balanced `[...]` pair and `%scope`
/// suffix on IPv6 only) without invoking the system resolver.
fn parse_host_addr(host: &str, port: u16) -> Option<SocketAddr> {
    if let Some(inner) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let v6 = ipaddress::Ipv6::parse(inner).ok()?;
        return Some(v6_socket_addr(v6, port));
    }
    match ipaddress::ip_address(host).ok()? {
        IpAddress::V4(v4) => Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(v4.0)), port)),
        IpAddress::V6(v6) => Some(v6_socket_addr(v6, port)),
    }
}

/// Loopback host rule (module docs): exact `localhost`, or an IPv4/IPv6 literal (single `[...]`
/// and `%scope` on IPv6 only) whose address satisfies [`loopback_ip`].
pub fn loopback_host(host: &str) -> bool {
    host == "localhost" || parse_host_addr(host, 0).is_some_and(|addr| loopback_ip(addr.ip()))
}

/// What tokio does with `(host, port)` before it asks the resolver: an IPv4 or IPv6 literal is
/// the address itself.
fn literal(host: &str, port: u16) -> Option<SocketAddr> {
    host.parse::<IpAddr>()
        .ok()
        .map(|ip| SocketAddr::new(ip, port))
}

impl Guard {
    /// A guard with its own logger (the process's is [`install`]ed).
    pub fn new(mode: Mode, logger: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self {
            mode,
            logger: Some(Arc::new(logger)),
        }
    }

    /// This guard's mode.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    fn refuse(&self, refused: Refused) -> Result<(), Refused> {
        if let Some(logger) = &self.logger {
            logger(&refused.log_line());
        }
        Err(refused)
    }

    /// `socket.connect(address)` under the guard: refuses (and logs) a non-loopback address.
    pub fn check_connect(&self, addr: SocketAddr) -> Result<(), Refused> {
        if self.mode == Mode::Any || loopback_ip(addr.ip()) {
            return Ok(());
        }
        self.refuse(Refused::Connect(addr))
    }

    /// `socket.getaddrinfo(host, port)` under the guard: refuses (and logs) every host but
    /// `localhost` and loopback address texts, address texts included.
    pub fn check_lookup(&self, host: &str, port: u16) -> Result<(), Refused> {
        if self.mode == Mode::Any || loopback_host(host) {
            return Ok(());
        }
        self.refuse(Refused::Lookup {
            host: host.to_string(),
            port,
        })
    }

    /// For a client library that resolves and connects by itself (rumqttc): the address rule
    /// for an address literal, the lookup rule for a name.
    pub fn check_host(&self, host: &str, port: u16) -> Result<(), Refused> {
        match literal(host, port) {
            Some(addr) => self.check_connect(addr),
            None => self.check_lookup(host, port),
        }
    }

    /// Starting a browser: refused (and logged) in loopback mode, since its connections are its
    /// own.
    pub fn check_launch(&self, program: &str) -> Result<(), Refused> {
        if self.mode == Mode::Any {
            return Ok(());
        }
        self.refuse(Refused::Launch(program.to_string()))
    }

    /// `tokio::net::lookup_host((host, port))`: an address literal is returned without a
    /// lookup (it is checked when connected to); a name goes through [`Guard::check_lookup`], and
    /// in [`Mode::Loopback`] `localhost` synthesizes loopback addresses without asking the OS.
    pub async fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        if self.mode == Mode::Loopback {
            if let Some(addr) = parse_host_addr(host, port) {
                return Ok(vec![addr]);
            }
            self.check_lookup(host, port).map_err(Refused::into_io)?;
            return Ok(vec![
                SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
            ]);
        }
        lookup_host(host, port).await
    }

    /// `socket.getaddrinfo(host, port)` (asyncio's `loop.getaddrinfo`): address literals are
    /// checked too, as hermetic.py's guard checks them, and in [`Mode::Loopback`] allowed hosts
    /// synthesize loopback addresses without asking the OS resolver.
    pub async fn getaddrinfo(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        self.check_lookup(host, port).map_err(Refused::into_io)?;
        if self.mode == Mode::Loopback {
            if let Some(addr) = parse_host_addr(host, port) {
                return Ok(vec![addr]);
            }
            return Ok(vec![
                SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
                SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
            ]);
        }
        lookup_host(host, port).await
    }

    /// `tokio::net::TcpStream::connect(addr)`.
    pub async fn connect(&self, addr: SocketAddr) -> io::Result<TcpStream> {
        self.check_connect(addr).map_err(Refused::into_io)?;
        TcpStream::connect(addr).await
    }

    /// `tokio::net::TcpStream::connect((host, port))`: each resolved address in turn, the last
    /// error when none connects.
    pub async fn connect_host(&self, host: &str, port: u16) -> io::Result<TcpStream> {
        if self.mode == Mode::Any && BLOCKING.get().is_none() {
            return TcpStream::connect((host, port)).await;
        }
        let mut last = None;
        for addr in self.resolve(host, port).await? {
            match self.connect(addr).await {
                Ok(stream) => return Ok(stream),
                Err(error) => last = Some(error),
            }
        }
        Err(last.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "could not resolve to any address",
            )
        }))
    }

    /// `std::net::TcpStream::connect_timeout(addr, timeout)`.
    pub fn connect_std_timeout(
        &self,
        addr: &SocketAddr,
        timeout: Duration,
    ) -> io::Result<std::net::TcpStream> {
        self.check_connect(*addr).map_err(Refused::into_io)?;
        std::net::TcpStream::connect_timeout(addr, timeout)
    }
}

/// [`Guard::check_host`] of the installed guard.
pub fn check_host(host: &str, port: u16) -> io::Result<()> {
    guard().check_host(host, port).map_err(Refused::into_io)
}

/// [`Guard::check_launch`] of the installed guard.
pub fn check_launch(program: &str) -> io::Result<()> {
    guard().check_launch(program).map_err(Refused::into_io)
}

/// [`Guard::resolve`] of the installed guard.
pub async fn resolve(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    guard().resolve(host, port).await
}

/// [`Guard::getaddrinfo`] of the installed guard.
pub async fn getaddrinfo(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    guard().getaddrinfo(host, port).await
}

/// [`Guard::connect`] of the installed guard.
pub async fn connect(addr: SocketAddr) -> io::Result<TcpStream> {
    guard().connect(addr).await
}

/// [`Guard::connect_host`] of the installed guard.
pub async fn connect_host(host: &str, port: u16) -> io::Result<TcpStream> {
    guard().connect_host(host, port).await
}

/// [`Guard::connect_std_timeout`] of the installed guard.
pub fn connect_std_timeout(
    addr: &SocketAddr,
    timeout: Duration,
) -> io::Result<std::net::TcpStream> {
    guard().connect_std_timeout(addr, timeout)
}
