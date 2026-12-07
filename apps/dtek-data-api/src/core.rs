//! Core mode (`POWER_RUST_CORE=1`; ADR-033, rust/notes/p5-routes-plan.md sections 2.1-2.2).
//!
//! In core mode the binary never starts or proxies to an original. Slice C0 (this file) gives
//! the mode its safety envelope and its answers:
//!
//! * [`envelope`]: refusals before any file of the data folder is touched (no original command,
//!   explicit absolute data paths and worker switches, `POWER_OUTBOUND`, not the pristine seed
//!   and not a repository's `data/`);
//! * [`lock`]: the exclusive writer lock next to `DTEK_DB_PATH` (D20), the only file C0 creates;
//! * [`install_outbound`]: installs the outbound guard (`net-guard`, D18) before any client
//!   exists; door mode never installs it;
//! * [`app`] and [`dispatch`]: every request reaches the dispatch point of the `core` unit
//!   (`units/core.rs`) or a glue's hand-back, and is answered with the not-ported 503 (D13),
//!   finished by the edge (`date`, the security headers, the reason phrase), with one line in
//!   `RUST_ANYTHING_FALLBACK_LOG`;
//! * [`Core::settled`]: the `startup work settled` line (D23) that `run_build.py --core` waits
//!   for.
//!
//! Slice C1 adds the application state ([`state`]: app/main.py's objects in its order, with
//! the production HTTP clients of [`clients`], the application log of [`logging`], the core's
//! clock in every seam ([`clocks`]) and its tracked blocking pool), the lifespan ([`lifespan`]:
//! main.py's start before the port opens, the `startup work settled` line once the start-up
//! work is done, the stop chain and the clean stop after the drain), and the answers of
//! [`routes`]: the wired units and the admin gate run by the edge from the core's own state,
//! and `GET /health` at [`dispatch`]. This module survives `app lift`.

pub mod address_api;
pub mod bot_api;
pub mod client_api;
pub mod clients;
pub mod clocks;
pub mod envelope;
pub mod front;
pub mod integration_api;
pub mod kd_yasno;
pub mod lifespan;
pub mod lock;
pub mod logging;
pub mod login;
pub mod mcp;
pub mod proxy_admin;
pub mod residue;
pub mod routes;
pub mod state;
pub mod street_sweep;
pub mod surrogate;
pub mod wire;
pub mod workers;

use std::fs::File;
use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

// core-runtime is also linked for its stock zlib (ADR-033 D2, the ADR-018 note: every flate2
// user of the binary runs on C zlib from here on).
use core_runtime::blocking::Blocking;
use notification_delivery_rs::port::api::NotificationDelivery;
use tokio::task::JoinError;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::Response;

pub use envelope::Outbound;
pub use lock::WriterLock;

use crate::edge::{self, Clock};
use crate::log::log;
use crate::original::Original;

/// The switch of core mode (ADR-033 D1).
pub const CORE_MODE: &str = core_rs::port::api::CORE_MODE;
/// The variable `rust-anything app replay` names its fallback log with (as in door mode).
const FALLBACK_LOG: &str = "RUST_ANYTHING_FALLBACK_LOG";
/// The body of the not-ported answer is read at most this far before it is answered (as the
/// admin gate's refusals read theirs, ADR-031 D6), so the client gets the answer, not a reset.
const BODY_LIMIT: usize = 1024 * 1024;
/// The logger of `app/main.py` (`logging.getLogger("dtek.api")`).
const LOGGER: &str = "dtek.api";
/// `logging.INFO`.
const INFO: i64 = 20;

/// Which mode `POWER_RUST_CORE` asks for: unset, empty, or `1` runs pure-Rust core mode.
pub fn mode(value: Option<std::ffi::OsString>) -> Result<bool, String> {
    match value.as_ref().map(|value| value.to_str()) {
        None | Some(Some("" | "1")) => Ok(true),
        Some(Some("0")) => Err(format!(
            "{CORE_MODE}: `0` (legacy Python door mode) is not supported in this pure-Rust build; unset {CORE_MODE} or set {CORE_MODE}=1"
        )),
        Some(other) => Err(format!(
            "{CORE_MODE}: `{}` is not 1 (core mode)",
            envelope::shown(other.unwrap_or("<not Unicode>"))
        )),
    }
}

/// The repository this binary was built from: its `data/` and its pristine seed are refused.
pub fn built_in_repository() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

/// The outbound guard's mode for a value of `POWER_OUTBOUND`.
fn guard_mode(outbound: Outbound) -> net_guard::Mode {
    match outbound {
        Outbound::Loopback => net_guard::Mode::Loopback,
        Outbound::Any => net_guard::Mode::Any,
    }
}

/// Installs the outbound guard (`net-guard`, ADR-033 D18) with `POWER_OUTBOUND` before any
/// runtime task or client exists, so every outbound client of the core goes through it. Each
/// refused attempt is one line on stderr, written by rust/app's logging and starting with
/// `net-guard: ` (`run_build.NET_GUARD_PREFIX`, which fails a `run_build.py --core` run). Only
/// core mode calls this: door mode never installs the guard, so its clients stay the plain
/// calls whatever `POWER_OUTBOUND` holds.
pub fn install_outbound(outbound: Outbound) -> Result<(), String> {
    net_guard::install(guard_mode(outbound), |line: &str| {
        crate::log::line(&format!("{line}\n"));
    })
    .map_err(|error| error.to_string())
}

/// The mode the outbound guard runs in ([`Outbound::Any`] until [`install_outbound`]).
pub fn outbound() -> Outbound {
    match net_guard::mode() {
        net_guard::Mode::Loopback => Outbound::Loopback,
        net_guard::Mode::Any => Outbound::Any,
    }
}

/// Debug builds only: the outbound attempts `DTEK_CORE_TEST_OUTBOUND` names
/// (`host:port,host:port`, e.g. `1.1.1.1:443,example.com:443`), made through the installed
/// guard at start-up, before the settled line. Slice C0's core has no outbound client yet, so
/// this is how tests/core_mode.rs and the harness prove that the real binary refuses and logs
/// such attempts (routes plan stage C0). It only acts when the guard runs in loopback mode, and
/// only on targets the guard must refuse, so it never opens a socket or asks a resolver. A
/// release build has no such variable.
#[cfg(debug_assertions)]
pub const TEST_OUTBOUND: &str = "DTEK_CORE_TEST_OUTBOUND";

/// See [`TEST_OUTBOUND`].
#[cfg(debug_assertions)]
pub async fn test_outbound() {
    let Some(targets) = std::env::var_os(TEST_OUTBOUND) else {
        return;
    };
    if net_guard::mode() != net_guard::Mode::Loopback {
        log!("core: {TEST_OUTBOUND} is ignored: the guard is not in loopback mode");
        return;
    }
    let targets = targets.to_string_lossy().into_owned();
    for target in targets.split(',').filter(|target| !target.is_empty()) {
        let shown = envelope::shown(target);
        let parsed = target.rsplit_once(':').and_then(|(host, port)| {
            Some((host.trim_matches(['[', ']']), port.parse::<u16>().ok()?))
        });
        let Some((host, port)) = parsed.filter(|(host, _)| !net_guard::loopback_host(host)) else {
            log!("core: {TEST_OUTBOUND}: `{shown}` is skipped (not a non-loopback host:port)");
            continue;
        };
        match net_guard::connect_host(host, port).await {
            Err(error) if net_guard::refusal(&error).is_some() => {
                log!("core: {TEST_OUTBOUND}: `{shown}` refused: {error}");
            }
            Err(error) => log!("core: {TEST_OUTBOUND}: `{shown}` failed: {error}"),
            Ok(_) => log!("core: {TEST_OUTBOUND}: `{shown}` connected (a bug of the guard)"),
        }
    }
}

/// Release builds: `DTEK_CORE_TEST_OUTBOUND` does not exist, and no attempt is made.
#[cfg(not(debug_assertions))]
pub async fn test_outbound() {}

/// Debug builds only: milliseconds the lifespan's start waits once it has run, before the port
/// opens. rust/harness/test_core_stop.py sends a stop signal in that window, which is otherwise
/// a few milliseconds wide, to prove that a stop during the start lets the start finish and
/// then runs the stop chain. A release build has no such variable.
#[cfg(debug_assertions)]
pub const TEST_SLOW_START: &str = "DTEK_CORE_TEST_SLOW_START";

/// See [`TEST_SLOW_START`]: the wait, announced on stderr before the start runs.
#[cfg(debug_assertions)]
fn test_slow_start() -> Option<std::time::Duration> {
    let value = std::env::var_os(TEST_SLOW_START)?;
    match value.to_string_lossy().parse::<u64>() {
        Ok(millis) => {
            log!("core: {TEST_SLOW_START}: the start will wait {millis} ms once it has run");
            Some(std::time::Duration::from_millis(millis))
        }
        Err(_) => {
            log!("core: {TEST_SLOW_START} is ignored: not a number of milliseconds");
            None
        }
    }
}

/// Release builds: `DTEK_CORE_TEST_SLOW_START` does not exist.
#[cfg(not(debug_assertions))]
fn test_slow_start() -> Option<std::time::Duration> {
    None
}

/// The state of core mode that every request sees.
pub struct Core {
    clock: Clock,
    fallbacks: Option<Mutex<File>>,
    not_ported: AtomicU64,
    /// The application state ([`Core::start`]); `None` for a core made by [`Core::new`].
    pub state: Option<state::State>,
    /// The edge's context over the core's state: the wired units and the admin gate. `None`
    /// sends every request to [`unproxied`].
    context: Option<Arc<edge::Context>>,
    /// The tracked blocking pool (routes plan section 3.8): every blocking job of the services
    /// and of the wired units' glues, awaited by the clean stop.
    blocking: Blocking,
    /// What the lifespan's start made and got to ([`Core::begin`]), for its stop.
    lifespan: Mutex<Lifespan>,
    /// `Settings.mcp_host`: `McpGateway`'s dedicated host ([`front`]); empty for a core made by
    /// [`Core::new`].
    mcp_host: String,
}

/// The lifespan's own objects and progress.
#[derive(Default)]
struct Lifespan {
    notifications: Arc<Mutex<Option<Arc<NotificationDelivery>>>>,
    started: Option<lifespan::Started>,
    startup: Option<Arc<lifespan::Startup>>,
}

impl std::fmt::Debug for Core {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Core")
            .field("clock", &self.clock)
            .field("state", &self.state.is_some())
            .field("context", &self.context)
            .finish_non_exhaustive()
    }
}

impl Core {
    /// A core without the application state, which answers every request with the not-ported
    /// 503 (slice C0). It opens the replay's fallback log (outside the data folder) when
    /// `RUST_ANYTHING_FALLBACK_LOG` names one; call it only after the writer lock is held.
    pub fn new(clock: Clock) -> Core {
        let fallbacks = std::env::var_os(FALLBACK_LOG)
            .filter(|path| !path.is_empty())
            .and_then(|path| File::options().create(true).append(true).open(path).ok())
            .map(Mutex::new);
        Core {
            clock,
            fallbacks,
            not_ported: AtomicU64::new(0),
            state: None,
            context: None,
            blocking: Blocking::new(),
            lifespan: Mutex::new(Lifespan::default()),
            mcp_host: String::new(),
        }
    }

    /// The core with its application state, made as app/main.py makes it at import and in its
    /// lifespan before the first `start` ([`state::build`]), and the edge's context over it
    /// ([`routes::context`]). `POWER_ORIGINAL_ROOT` is the project root (`PROJECT_ROOT` of the
    /// settings and `web/`); unset, the working folder is the settings' root and no route of the
    /// edge is answered. Call it after the writer lock is held, inside the runtime. An error is
    /// what would stop the original's import or lifespan (settings, a database, a schema).
    pub fn start(clock: Clock) -> Result<Core, String> {
        let root = std::env::var_os(edge::WEB_ROOT)
            .filter(|root| !root.is_empty())
            .or_else(|| std::env::var_os(edge::ORIGINAL_ROOT).filter(|root| !root.is_empty()))
            .map(std::path::PathBuf::from);
        let project_root = match &root {
            Some(root) => root.clone(),
            None => std::env::current_dir().map_err(|e| format!("the working folder: {e}"))?,
        };
        let settings = state::settings(&project_root)?;
        // The process-wide seams (google-fcm's clock, logs-rs's provider log) first.
        clocks::install(clock);
        let core = Core::new(clock);
        // The outbound guard's name lookups on the tracked pool too (routes plan section 3.8).
        let pool = core.blocking.pool();
        net_guard::install_blocking(move |job| pool.spawn(job));
        let wiring = state::Wiring {
            clock,
            blocking: core.blocking.clone(),
        };
        let state = state::build(settings.clone(), project_root, wiring)?;
        // One `AdminAuth` and one `RequestSecurityState` for the gate and the routes (slice R1).
        let gate = edge::Gate::with_auth(
            Arc::clone(&state.module.admin),
            Arc::clone(&state.module.request_security),
            clock,
        );
        let context = routes::context(&settings, root.as_deref(), clock, gate);
        Ok(Core {
            state: Some(state),
            context,
            mcp_host: settings.mcp_host.clone(),
            ..core
        })
    }

    fn lifespan(&self) -> std::sync::MutexGuard<'_, Lifespan> {
        self.lifespan.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The lifespan's start (app/main.py:149-166, [`lifespan::start`]), before the port opens.
    /// An error is what stops the original's start-up; the stop chain has run then.
    pub async fn begin(&self) -> Result<(), String> {
        let Some(state) = &self.state else {
            return Ok(());
        };
        let notifications = {
            let mut lifespan = self.lifespan();
            lifespan.startup = Some(Arc::new(lifespan::Startup::before_start(state)));
            Arc::clone(&lifespan.notifications)
        };
        let live = lifespan::Live {
            state,
            notifications: &notifications,
        };
        let slow = test_slow_start();
        let started = lifespan::start(&live).await?;
        self.lifespan().started = Some(started);
        if let Some(wait) = slow {
            tokio::time::sleep(wait).await;
        }
        Ok(())
    }

    /// Waits for the start-up work the lifespan's start left running (the backfill, the feed's
    /// first pass, the proxy import checks; [`lifespan::Startup`]), then logs the
    /// `startup work settled` line (ADR-033 D23). After [`lifespan::SETTLE_LIMIT`] the line
    /// follows a warning that names what still runs.
    pub async fn settle(&self) {
        let startup = self.lifespan().startup.clone();
        if let (Some(state), Some(startup)) = (&self.state, startup) {
            let busy = startup.settle(state).await;
            if !busy.is_empty() {
                log_facade::warn!(
                    target: LOGGER,
                    "startup work still running after {} s: {}",
                    lifespan::SETTLE_LIMIT.as_secs(),
                    busy.join(", ")
                );
            }
        }
        self.settled();
    }

    /// The lifespan's stop (main.py:167-181) and the clean stop's waits ([`lifespan::stop`]):
    /// call it after the server has drained. Only what [`Core::begin`] started is stopped.
    pub async fn end(&self) -> Result<(), String> {
        let Some(state) = &self.state else {
            return Ok(());
        };
        let (notifications, started) = {
            let mut lifespan = self.lifespan();
            (Arc::clone(&lifespan.notifications), lifespan.started.take())
        };
        let Some(started) = started else {
            return Ok(());
        };
        let live = lifespan::Live {
            state,
            notifications: &notifications,
        };
        lifespan::stop(&live, started).await
    }

    /// Whether every tracked blocking job has returned (`true` once the pool is completely idle).
    pub fn blocking_drained(&self) -> bool {
        self.blocking.is_empty()
    }

    /// Logs `<asctime> INFO dtek.api: startup work settled` (ADR-033 D23) through logs-rs's
    /// format, in the local time of `time.localtime` (on Windows the C runtime's zone), on
    /// stderr. C0 has no start-up work: the line follows the opening of the port at once.
    pub fn settled(&self) {
        let record = logs_rs::port::api::LogRecord {
            created_ns: self.clock.now_ns(),
            level: INFO,
            name: LOGGER,
            message: "startup work settled",
            exc_text: None,
            stack_info: None,
        };
        let system = jiff::tz::TimeZone::system();
        let zone = if cfg!(windows) {
            let now = jiff::Timestamp::from_nanosecond(i128::from(self.clock.now_ns()))
                .unwrap_or(jiff::Timestamp::UNIX_EPOCH);
            logs_rs::port::api::crt_zone(&system, now)
        } else {
            system
        };
        match logs_rs::port::api::format_record(&record, &zone) {
            Ok(line) => crate::log::line(&format!("{line}\n")),
            Err(error) => log!("the start-up line cannot be formatted ({error:?})"),
        }
    }

    /// The screen of each connection's first request head (`server::serve_core`): uvicorn's
    /// own 400 where its parser refuses the head ([`front::screen`]).
    /// The tracked blocking pool as the library crates take it (routes plan section 3.8).
    /// The core's wall clock (`POWER_TEST_NOW`, else the real clock).
    pub fn clock(&self) -> Clock {
        self.clock
    }

    pub fn blocking_pool(&self) -> blocking_pool::BlockingPool {
        self.blocking.pool()
    }

    pub fn screen(&self) -> crate::server::Screen {
        front::screen(self.clock)
    }

    /// The operator's line at the stop (and the edge's counts, when it ran).
    pub fn summary(&self) -> String {
        let not_ported = format!(
            "core: {} request(s) answered 503 not ported",
            self.not_ported.load(Ordering::SeqCst)
        );
        match &self.context {
            Some(context) => format!(
                "{}
{not_ported}",
                context.tally.summary()
            ),
            None => not_ported,
        }
    }

    fn count(&self, request: &Request) {
        self.not_ported.fetch_add(1, Ordering::SeqCst);
        if let Some(log) = &self.fallbacks {
            // The target as it came, before `front` put it into origin form.
            let target = match request.extensions().get::<front::Sent>() {
                Some(front::Sent(target)) => target.as_str(),
                None => request
                    .uri()
                    .path_and_query()
                    .map_or("/", |target| target.as_str()),
            };
            let mut log = log.lock().unwrap_or_else(PoisonError::into_inner);
            let _ = writeln!(log, "{} {target}", request.method());
        }
    }
}

/// What core mode puts into the extensions of every request.
#[derive(Clone)]
struct InCore(Arc<Core>);

/// `asyncio.to_thread(work)` of a glue: on the core's tracked blocking pool for a request of
/// core mode (the clean stop waits for it), `tokio::task::spawn_blocking` in door mode.
pub fn blocking<T, F>(
    request: &Request,
    work: F,
) -> impl Future<Output = Result<T, JoinError>> + Send + 'static
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let core = of(request);
    async move {
        match core {
            Some(core) => core.blocking.run(work).await,
            None => tokio::task::spawn_blocking(work).await,
        }
    }
}

/// The largest file a glue reads into memory for one answer in core mode. The door's
/// [`edge::MAX_FILE`] (1 MiB) hands larger files to the original, which streams them; core mode
/// has no original, so it reads them up to this size (`swagger-ui-bundle.js` is 1.4 MB). A
/// larger file is not ported.
pub const MAX_FILE: u64 = 16 * 1024 * 1024;

/// The size limit of a glue's file read: [`MAX_FILE`] for a request of core mode,
/// [`edge::MAX_FILE`] in door mode.
pub fn max_file(request: &Request) -> u64 {
    if of(request).is_some() {
        MAX_FILE
    } else {
        edge::MAX_FILE
    }
}

/// The core, for a request that came in through core mode's [`app`].
pub fn of(request: &Request) -> Option<Arc<Core>> {
    request
        .extensions()
        .get::<InCore>()
        .map(|core| Arc::clone(&core.0))
}

/// The router of core mode: the edge (`edge::app`: the admin gate, the guard's rules and the
/// wired units' router, whose fallback is the dispatch point of the `core` unit) over the
/// core's context, behind [`guard`]. Its `Original` is detached: `original::proxy` never
/// connects in core mode and answers through [`unproxied`] instead.
pub fn app(core: Arc<Core>) -> Router {
    let context = core.context.clone();
    Router::new()
        .fallback_service(edge::app(Original::detached(), context))
        .layer(middleware::from_fn_with_state(core, guard))
}

/// Marks every request as one of core mode and finishes the Rust answers (the edge's finish:
/// `date` first, the fields in Starlette's order, the security headers, the reason phrase). The
/// finish replaces the header map, so nothing a `MethodRouter` adds (`allow`) goes out.
///
/// Before the edge, what the original's server and `McpGateway` answer themselves ([`front`]:
/// uvicorn's 400, the MCP host's 400 and 404, `/mcp` on it to `McpGateway._handle` ([`mcp`],
/// slice R8)), and the
/// request's target in the origin form of the path uvicorn gives the application.
async fn guard(State(core): State<Arc<Core>>, mut request: Request, next: Next) -> Response {
    let Ok(date) = core.clock.date() else {
        return internal_error("the clock cannot be written as an HTTP date");
    };
    request.extensions_mut().insert(InCore(Arc::clone(&core)));
    let response = match front::server_and_gateway(request, &core.mcp_host, &date).await {
        front::Front::Answer(response) => response,
        front::Front::Gateway(request) => mcp::gateway(Arc::clone(&core), request).await,
        front::Front::WorkerWs(request) => {
            return workers::handle_ws(Arc::clone(&core), request).await;
        }
        front::Front::Edge(request) => next.run(request).await,
    };
    edge::finish_answer(response, &date)
}

/// The dispatch point of core mode, called from the `core` unit's glue (`units/core.rs`) for
/// every request the edge admitted and no wired route takes: the core's routes
/// ([`routes::route`]), else not ported.
pub async fn dispatch(core: Arc<Core>, request: Request) -> Response {
    let service = core
        .state
        .as_ref()
        .map(|state| Arc::clone(&state.module.service));
    match (routes::route(&request), service) {
        (Some(routes::Route::Health), _) => routes::health(core.clock, request).await,
        (Some(routes::Route::Login), _) => login::answer(true, core.clock, request).await,
        (Some(routes::Route::Logout), _) => login::answer(false, core.clock, request).await,
        (Some(routes::Route::Residue(route)), Some(service)) => {
            residue::answer(route, service, core.clock, request).await
        }
        (Some(routes::Route::ProxyAdmin(route)), Some(service)) => {
            proxy_admin::answer(route, service, core.clock, request).await
        }
        (Some(routes::Route::StreetSweep(route)), Some(service)) => {
            street_sweep::answer(route, service, request).await
        }
        (Some(routes::Route::AddressApi(route)), Some(service)) => {
            address_api::answer(route, service, request).await
        }
        (Some(routes::Route::ClientApi(route)), Some(_)) => {
            client_api::answer(route, Arc::clone(&core), request).await
        }
        (Some(routes::Route::IntegrationApi(route)), Some(_)) => {
            integration_api::answer(route, Arc::clone(&core), request).await
        }
        (Some(routes::Route::BotApi(route)), Some(_)) => {
            bot_api::answer(route, Arc::clone(&core), request).await
        }
        (Some(routes::Route::McpAdmin(route)), Some(_)) => {
            mcp::admin(route, Arc::clone(&core), request).await
        }
        (Some(routes::Route::KdYasno(route)), Some(_)) => {
            kd_yasno::answer(route, Arc::clone(&core), request).await
        }
        _ => not_ported(&core, request).await,
    }
}

/// A request that would have gone to an original (a glue's hand-back, a unit's kill switch):
/// in core mode nothing is proxied, so it is not ported (D13).
pub async fn unproxied(request: Request) -> Response {
    match of(&request) {
        Some(core) => not_ported(&core, request).await,
        None => internal_error("a request reached a detached original outside core mode"),
    }
}

/// D13: `503 {"detail":"not ported"}` with `X-Rust-Core: not-ported`, as FastAPI's
/// `HTTPException(503, "not ported", headers={"X-Rust-Core": "not-ported"})` writes it, and
/// one line in the fallback log.
async fn not_ported(core: &Core, request: Request) -> Response {
    core.count(&request);
    let route_path = edge::route_path(&request).unwrap_or_else(|| request.uri().path().to_string());
    let answer = starlette_compat::response::http_exception(
        StatusCode::SERVICE_UNAVAILABLE.as_u16(),
        "not ported",
        &[("X-Rust-Core", "not-ported")],
    );
    // What is left of the body is read after the answer (`front::read_after`).
    let (parts, body) = request.into_parts();
    match answer
        .ok()
        .and_then(|answer| edge::marked(answer, route_path))
    {
        Some(response) => {
            front::read_after(response, &parts.method, &parts.headers, body, BODY_LIMIT)
        }
        None => internal_error("the not-ported answer cannot be made"),
    }
}

fn internal_error(problem: &str) -> Response {
    log!("core: {problem} (a bug of the core)");
    let mut response = Response::new(Body::from("core: internal error\n"));
    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mode_is_read_strictly() {
        assert_eq!(mode(None), Ok(true));
        assert_eq!(mode(Some("".into())), Ok(true));
        assert_eq!(mode(Some("1".into())), Ok(true));
        for other in ["0", "true", " 1", "yes", "2"] {
            let problem = mode(Some(other.into())).expect_err(other);
            assert!(problem.starts_with("POWER_RUST_CORE: "), "{problem}");
        }
    }

    #[test]
    fn the_built_in_repository_holds_the_workspace_manifest() {
        let root = built_in_repository();
        assert!(root.join("Cargo.toml").is_file());
        assert!(root.join("sources.example.json").is_file());
    }
}
