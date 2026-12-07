use std::path::PathBuf;
use std::sync::Arc;

use dtek_remote_worker::config::WorkerConfig;
use dtek_remote_worker::executor::{RealExecutor, WorkerExecutor};
use dtek_remote_worker::memory_guard::{MemoryGuard, MemoryLimits};
use dtek_remote_worker::ws_client::run_worker_loop;
use log::{Level, LevelFilter, Metadata, Record};
use tokio::sync::watch;

struct StderrLogger {
    max: LevelFilter,
}

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= self.max
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            let lvl = match record.level() {
                Level::Error => "ERROR",
                Level::Warn => "WARN",
                Level::Info => "INFO",
                Level::Debug => "DEBUG",
                Level::Trace => "TRACE",
            };
            eprintln!("[{lvl}] {}: {}", record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

fn init_logger() {
    let level = match std::env::var("DTEK_WORKER_LOG_LEVEL")
        .unwrap_or_else(|_| "INFO".into())
        .trim()
        .to_ascii_uppercase()
        .as_str()
    {
        "ERROR" => LevelFilter::Error,
        "WARN" | "WARNING" => LevelFilter::Warn,
        "DEBUG" => LevelFilter::Debug,
        "TRACE" => LevelFilter::Trace,
        _ => LevelFilter::Info,
    };
    let logger = Box::leak(Box::new(StderrLogger { max: level }));
    let _ = log::set_logger(logger);
    log::set_max_level(level);
}

const USAGE: &str = "\
dtek-remote-worker: memory-aware remote headless-Chromium worker for power-outage-api.

Usage:
  dtek-remote-worker [--config <path>]
  dtek-remote-worker --help | -h
  dtek-remote-worker --version | -V

Configuration:
  Pass --config <path> (or DTEK_WORKER_CONFIG) for a JSON config file, and/or set:
    DTEK_WORKER_ID                 unique worker identifier
    DTEK_WORKER_SERVER_WS_URL      coordinator WebSocket URL (wss://.../api/workers/v1/ws)
    DTEK_WORKER_TOKEN              shared worker authentication token (required)
    DTEK_WORKER_HOME_PROXY_URL     optional primary HTTP/HTTPS proxy URL
    DTEK_WORKER_PROXYHUB_ENABLED   enable ProxyHub fallback (default true)
    DTEK_WORKER_PROXYHUB_URL       ProxyHub API base URL
    DTEK_WORKER_PROXYHUB_KEY       ProxyHub API key
    DTEK_WORKER_MAX_BROWSER_SLOTS  max concurrent browser slots (default 1)
    DTEK_WORKER_LOG_LEVEL          ERROR | WARN | INFO | DEBUG | TRACE (default INFO)
";

fn parse_config_arg() -> Option<PathBuf> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--config" || arg == "-c" {
            return args.next().map(PathBuf::from);
        }
        if let Some(rest) = arg.strip_prefix("--config=") {
            return Some(PathBuf::from(rest));
        }
    }
    std::env::var("DTEK_WORKER_CONFIG")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

#[tokio::main]
async fn main() {
    for arg in std::env::args().skip(1) {
        if arg == "--help" || arg == "-h" {
            print!("{USAGE}");
            return;
        }
        if arg == "--version" || arg == "-V" {
            println!("dtek-remote-worker {}", env!("CARGO_PKG_VERSION"));
            return;
        }
    }
    init_logger();

    let config_path = parse_config_arg();
    let cfg = match WorkerConfig::load(config_path.as_deref()) {
        Ok(c) => Arc::new(c),
        Err(err) => {
            eprintln!("dtek-remote-worker config error: {err}");
            std::process::exit(2);
        }
    };

    log::info!(
        target: "dtek.worker",
        "starting dtek-remote-worker v{} id='{}' arch={} slots={} min_mem={}MiB max_swap={}MiB fail_closed={}",
        env!("CARGO_PKG_VERSION"),
        cfg.worker_id,
        std::env::consts::ARCH,
        cfg.max_browser_slots,
        cfg.min_mem_available_mb,
        cfg.max_swap_used_mb,
        cfg.fail_closed,
    );

    let executor: Arc<dyn WorkerExecutor> = match RealExecutor::new(&cfg).await {
        Ok(ex) => Arc::new(ex),
        Err(err) => {
            eprintln!("dtek-remote-worker failed to initialize executor: {err}");
            std::process::exit(1);
        }
    };

    let guard = Arc::new(MemoryGuard::new(MemoryLimits {
        max_browser_slots: cfg.max_browser_slots,
        min_mem_available_mb: cfg.min_mem_available_mb,
        soft_mem_available_mb: cfg.soft_mem_available_mb,
        max_swap_used_mb: cfg.max_swap_used_mb,
        max_swap_growth_30s_mb: cfg.max_swap_growth_30s_mb,
        chromium_recycle_rss_mb: cfg.chromium_recycle_rss_mb,
    }));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    });

    run_worker_loop(
        Arc::clone(&cfg),
        Arc::clone(&guard),
        Arc::clone(&executor),
        shutdown_rx,
    )
    .await;

    log::info!(target: "dtek.worker", "closing browser pool and proxy bridge...");
    executor.shutdown().await;
    log::info!(target: "dtek.worker", "shutdown complete");
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = term {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
