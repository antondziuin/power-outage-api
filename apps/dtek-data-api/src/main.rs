//! `dtek-data-api`: standalone Rust HTTP/MCP/WebSocket API server for Ukrainian power outage
//! schedules.
//!
//! Runs natively in pure-Rust core mode by default (`POWER_RUST_CORE` unset or `1`): the safety
//! envelope is verified before any file is touched, the exclusive writer lock is held for the
//! life of the process, and every HTTP, WebSocket, and MCP route is served in-process.

mod config;
mod core;
mod edge;
mod log;
mod original;
mod server;
mod units;

use std::io::Write as _;
use std::process::ExitCode;
use std::sync::Arc;

use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::log::log;

const USAGE: &str = "\
dtek-data-api: standalone Rust power outage API server. Configured via environment variables:

  POWER_API_HOST                 IP address to listen on (default 127.0.0.1)
  HTTP_PLATFORM_PORT, PORT       port to listen on, the first one set (default 8080)
  POWER_WEB_ROOT                 folder containing web/ static UI assets
                                 (POWER_ORIGINAL_ROOT is accepted as a fallback alias)
  POWER_OUTBOUND                 outbound network guard: `any` or `loopback` (required)
  POWER_TEST_NOW                 freezes the wall clock at this ISO-8601 instant (tests)
  POWER_RUST_CORE                1 or unset: pure-Rust core mode (default)

  Required absolute data paths:
    DTEK_DB_PATH, KD_DB_PATH, YASNO_DB_PATH, POWER_ADMIN_PASSWORD_FILE,
    POWER_BACKUP_DIR, POWER_BROWSER_STATE_DIR
  Optional absolute paths (or empty):
    POWER_LOG_FILE, POWER_SHARED_PROBLEMS_FILE, POWER_SOURCES_FILE
  Required worker switches (explicitly set):
    DTEK_POLL_ON_STARTUP, DTEK_POLL_INTERVAL, POWER_ADDRESS_POLL_INTERVAL,
    POWER_STREET_SWEEP_ENABLED, POWER_ADDRESS_SUBSCRIPTIONS_ONLY,
    POWER_REGIONAL_CATALOG_INTERVAL, POWER_GROUP_LOOKUP_ENABLED,
    POWER_BACKUP_INTERVAL_HOURS, KD_ENABLED, YASNO_ENABLED, PROXY_ENABLED,
    POWER_MQTT_HOST, TELEGRAM_BOT_TOKEN, DTEK_FETCHER
";

/// The configuration is wrong; nothing was started.
const EXIT_USAGE: u8 = 2;
/// Core mode: the writer lock is held by another process, or cannot be taken.
const EXIT_LOCKED: u8 = 1;

fn main() -> ExitCode {
    match std::env::args().nth(1).as_deref() {
        None => {}
        Some("--version" | "-V") => {
            let _ = writeln!(
                std::io::stdout(),
                "dtek-data-api {}",
                env!("CARGO_PKG_VERSION")
            );
            return ExitCode::SUCCESS;
        }
        Some("--help" | "-h") => {
            let _ = write!(std::io::stdout(), "{USAGE}");
            return ExitCode::SUCCESS;
        }
        Some(other) => {
            log!("unexpected argument `{other}`\n\n{USAGE}");
            return ExitCode::from(EXIT_USAGE);
        }
    }
    match core::mode(std::env::var_os(core::CORE_MODE)) {
        Ok(true) => core_main(),
        Ok(false) => {
            log!("legacy Python door mode is not available in this pure-Rust build");
            ExitCode::from(EXIT_USAGE)
        }
        Err(error) => {
            log!("{error}");
            ExitCode::from(EXIT_USAGE)
        }
    }
}

/// Core mode (ADR-033 D1): every refusal of the safety envelope comes first, each with one line
/// on stderr and before any file of the data folder is touched; then the writer lock (D20), the
/// only file core mode creates in slice C0; then the outbound guard (D18) and the server.
fn core_main() -> ExitCode {
    let refused = |problem: &dyn std::fmt::Display, code: u8| {
        log!("core mode refuses to start: {problem}");
        ExitCode::from(code)
    };
    let built_in = core::built_in_repository();
    let envelope = match core::envelope::check(&|name| std::env::var_os(name), Some(&built_in)) {
        Ok(envelope) => envelope,
        Err(refusal) => return refused(&refusal, EXIT_USAGE),
    };
    let env = |name: &str| std::env::var(name).ok();
    let address = match config::listen_address(&env) {
        Ok(address) => address,
        Err(error) => return refused(&error, EXIT_USAGE),
    };
    let clock = match edge::Clock::from_test_now(config::setting(&env, edge::TEST_NOW).as_deref()) {
        Ok(clock) => clock,
        Err(problem) => {
            return refused(
                &config::ConfigError::new(edge::TEST_NOW, problem),
                EXIT_USAGE,
            );
        }
    };
    // A missing data folder is made as the original's `Database` makes it (app/db.py:284).
    if let Err(refusal) = core::lock::make_folder(&envelope.db_path) {
        return refused(&refusal, EXIT_LOCKED);
    }
    let lock = match core::WriterLock::take(&envelope.db_path) {
        Ok(lock) => lock,
        Err(refusal) => return refused(&refusal, EXIT_LOCKED),
    };
    if let Err(problem) = core::install_outbound(envelope.outbound) {
        return refused(&problem, EXIT_USAGE);
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            log!("cannot start the runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    // The stop signals are the process's own from here on, before anything is written (uvicorn
    // installs its handlers before it imports the app): a stop during the start lets the start
    // finish and then runs the stop chain, and a second signal never cuts the drain or the stop
    // chain (routes plan section 3.8).
    let stop = match runtime.block_on(async { server::Signals::register() }) {
        Ok(signals) => {
            let _entered = runtime.enter();
            stop_requests(signals)
        }
        Err(error) => {
            log!("cannot listen for shutdown signals: {error}");
            return ExitCode::FAILURE;
        }
    };
    // The application state (slice C1), made where app/main.py makes it: after the lock, before
    // the port opens; inside the runtime, as the original's objects are made on its loop.
    let core = match runtime.block_on(async { core::Core::start(clock) }) {
        Ok(core) => Arc::new(core),
        Err(problem) => {
            log!("core mode cannot start: {problem}");
            core::logging::shutdown();
            return ExitCode::FAILURE;
        }
    };
    let code = runtime.block_on(run_core(address, Arc::clone(&core), &lock, stop));
    let drained = core.blocking_drained();
    drop(core);
    // Only now, after the drain, the stop chain and every tracked blocking job (routes plan
    // section 3.8): what is left (a signal listener, a cut connection) has nothing to write.
    runtime.shutdown_background();
    core::logging::shutdown();
    // The lock goes last, once nothing of this process can write any more. If a blocking task
    // timed out during stop, keep the OS file lock until the kernel reaps the process.
    if drained {
        drop(lock);
    } else {
        std::mem::forget(lock);
    }
    code
}

/// Core mode's stop requests: the name of the first stop signal, once one has come. The task
/// keeps `signals` for the rest of the process (until `shutdown_background`), so a later signal
/// is only logged; uvicorn's handler, too, only sets `should_exit` again for a second
/// Ctrl-Break or SIGTERM. Call it inside the runtime.
fn stop_requests(mut signals: server::Signals) -> watch::Receiver<Option<&'static str>> {
    let (requests, requested) = watch::channel(None);
    tokio::spawn(async move {
        loop {
            let signal = signals.recv().await;
            if requests.borrow().is_some() {
                log!("{signal}: already stopping");
            } else {
                requests.send_replace(Some(signal));
            }
        }
    });
    requested
}

/// The first stop signal's name (never, if the requests' task is gone).
async fn stop_requested(mut requested: watch::Receiver<Option<&'static str>>) -> &'static str {
    let signal = requested
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|signal| *signal);
    match signal {
        Some(signal) => signal,
        None => std::future::pending().await,
    }
}

/// The server of core mode. The lifespan starts first (app/main.py:149-166); the port opens
/// where main.py yields (ADR-033 D23), and the `startup work settled` line follows once the
/// start-up work is done. After a stop signal: the drain (30 s at most), then the lifespan's stop
/// chain, every tracked blocking job and the last `.feed-hw` write (`Core::end`). A stop signal
/// that came while the state was made or the lifespan started lets the start finish and then
/// runs the stop chain at once, without opening the port (uvicorn's `startup`, then `shutdown`
/// without `main_loop`).
async fn run_core(
    address: std::net::SocketAddr,
    core: Arc<core::Core>,
    lock: &core::WriterLock,
    stop: watch::Receiver<Option<&'static str>>,
) -> ExitCode {
    if let Err(problem) = core.begin().await {
        log!("core mode cannot start: {problem}");
        return ExitCode::FAILURE;
    }
    let early = *stop.borrow();
    if let Some(signal) = early {
        log!("{signal} during the start: the port is not opened; stopping");
        let stopped = stop_core(&core).await;
        log!("{}", core.summary());
        log!("stopped");
        return if stopped {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    let listener = match TcpListener::bind(address).await {
        Ok(listener) => listener,
        Err(error) => {
            log!("cannot listen on {address}: {error}");
            stop_core(&core).await;
            return ExitCode::FAILURE;
        }
    };
    log!(
        "listening on {address} in core mode ({}=1, {}={}); writer lock {}",
        core::CORE_MODE,
        core::envelope::OUTBOUND,
        core::outbound(),
        lock.path().display(),
    );
    core::test_outbound().await;
    let settling = {
        let core = Arc::clone(&core);
        tokio::spawn(async move { core.settle().await })
    };
    let shutdown = async move {
        let signal = stop_requested(stop).await;
        log!(
            "{signal}: no new connections, open ones get {} s",
            server::DRAIN.as_secs()
        );
    };
    server::serve_core(
        listener,
        core::app(Arc::clone(&core)),
        shutdown,
        server::DRAIN,
        core.screen(),
    )
    .await;
    settling.abort();
    let _ = settling.await;
    let stopped = stop_core(&core).await;
    log!("{}", core.summary());
    log!("stopped");
    if stopped {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// The lifespan's stop chain and the clean stop's waits; `false` when `service.stop()` failed
/// (the rest has run all the same, as the original's `finally` runs).
async fn stop_core(core: &core::Core) -> bool {
    match core.end().await {
        Ok(()) => true,
        Err(problem) => {
            log!("core mode: the stop failed: {problem}");
            false
        }
    }
}
