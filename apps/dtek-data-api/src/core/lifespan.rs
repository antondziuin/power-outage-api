//! The lifespan of app/main.py in core mode (routes plan slice C1, sections 3.8 and 4.9): what
//! `lifespan()` (main.py:144-181) starts before the port opens and stops after the server has
//! drained, and the `startup work settled` line (ADR-033 D23).
//!
//! Start, in main.py's order (:149-166; the objects of :150-153 are made by [`super::state`]):
//! `mqtt.start()`, `NotificationDelivery(...)` and its `start()` (Telegram off), `service.start()`,
//! `kd_service.start()` and `yasno_service.start()` (a failure of either is only logged, as the
//! original's `log.exception`), `backups.start()`. A failure anywhere else stops the start: the
//! stop chain runs (the `finally`), and core mode exits as the original's start-up fails.
//!
//! Stop (:167-181): `notifications.stop()` and `mqtt.stop()` when they were made,
//! `backups.stop()`, `kd_service.stop()`, `yasno_service.stop()`, then always `service.stop()`
//! (whose address service writes `.feed-hw` a last time) and `service.close()`. The clean stop
//! of section 3.8 puts two steps of the process around the chain's end: every tracked blocking
//! job is awaited after `service.stop()`, then `.feed-hw` is written once more (so a job that
//! still wrote is in it), and only then `service.close()` closes the database, which a running
//! job may still be using. In the original the interpreter joins `asyncio.to_thread`'s workers
//! at exit; here `main.rs` calls `Runtime::shutdown_background` only after all of this.
//!
//! [`Steps`] is the chain as one call per step, so the order is proved with a recording
//! implementation (`tests` below); [`Live`] is the production one over the state.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use notification_delivery_rs::port::api::NotificationDelivery;

use super::state::{self, State};

/// The logger of app/main.py.
const LOGGER: &str = "dtek.api";
/// main.py:160: `log.exception("Kyiv Digital: старт не вдався, HTTP працює далі")`.
pub const KD_FAILED: &str = "Kyiv Digital: старт не вдався, HTTP працює далі";
/// main.py:164: `log.exception("YASNо: старт не вдався, HTTP працює далі")` (the last letter
/// of "YASNо" is Cyrillic U+043E, as in the original).
pub const YASNO_FAILED: &str = "YASN\u{43e}: старт не вдався, HTTP працює далі";

/// One step of the lifespan; an `Err` is the step's exception as `<class>: <message>`.
pub type Step = Result<(), String>;

/// The steps of main.py's lifespan, one call each, in the names of the original.
pub trait Steps {
    /// `await mqtt.start()`.
    fn start_mqtt(&self) -> impl Future<Output = Step>;
    /// `notifications = NotificationDelivery(service.notifications, settings, mqtt,
    /// enable_telegram=False)`; `await notifications.start()`.
    fn start_notifications(&self) -> impl Future<Output = Step>;
    /// `await service.start()`.
    fn start_service(&self) -> impl Future<Output = Step>;
    /// `await kd_service.start()`.
    fn start_kd(&self) -> impl Future<Output = Step>;
    /// `await yasno_service.start()`.
    fn start_yasno(&self) -> impl Future<Output = Step>;
    /// `await backups.start()`.
    fn start_backups(&self) -> impl Future<Output = Step>;
    /// `log.exception(message)` of logger `dtek.api`, while `exception` (`<class>: <message>`,
    /// the last line of the original's traceback) is being handled.
    fn log_exception(&self, message: &str, exception: &str);
    fn stop_notifications(&self) -> impl Future<Output = ()>;
    fn stop_mqtt(&self) -> impl Future<Output = ()>;
    fn stop_backups(&self) -> impl Future<Output = ()>;
    fn stop_kd(&self) -> impl Future<Output = ()>;
    fn stop_yasno(&self) -> impl Future<Output = ()>;
    /// `await service.stop()`.
    fn stop_service(&self) -> impl Future<Output = Step>;
    /// Every tracked blocking job has returned within [`BLOCKING_STOP_TIMEOUT`] (section 3.8);
    /// `false` if the bound elapsed with jobs still running.
    fn wait_blocking(&self) -> impl Future<Output = bool>;
    /// `_write_feed_high_water()` once more, after the blocking jobs.
    fn write_high_water(&self);
    /// `service.close()`.
    fn close_service(&self);
}

/// How far the start got: what the `finally` of main.py's lifespan finds set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Started {
    /// `mqtt` is not `None` (made with the state, so always once the start began).
    pub mqtt: bool,
    /// `notifications` is not `None`.
    pub notifications: bool,
}

/// main.py:149-166 up to the `yield`. On `Err` the stop chain has already run.
pub async fn start(steps: &impl Steps) -> Result<Started, String> {
    let mut started = Started {
        mqtt: true,
        notifications: false,
    };
    let result = async {
        steps.start_mqtt().await?;
        started.notifications = true;
        steps.start_notifications().await?;
        steps.start_service().await?;
        if let Err(exception) = steps.start_kd().await {
            steps.log_exception(KD_FAILED, &exception);
        }
        if let Err(exception) = steps.start_yasno().await {
            steps.log_exception(YASNO_FAILED, &exception);
        }
        steps.start_backups().await
    }
    .await;
    match result {
        Ok(()) => Ok(started),
        Err(problem) => {
            // An error of the stop as well: the start's is the one reported.
            let _ = stop(steps, started).await;
            Err(problem)
        }
    }
}

/// main.py:167-181 (the `finally`), with the clean stop's two steps before `service.close()`.
/// An error of `service.stop()` is returned after the rest has run, as the original's `finally`
/// still closes the service.
pub async fn stop(steps: &impl Steps, started: Started) -> Step {
    if started.notifications {
        steps.stop_notifications().await;
    }
    if started.mqtt {
        steps.stop_mqtt().await;
    }
    steps.stop_backups().await;
    steps.stop_kd().await;
    steps.stop_yasno().await;
    let stopped = steps.stop_service().await;
    let _ = steps.wait_blocking().await;
    steps.write_high_water();
    steps.close_service();
    stopped
}

/// The last line of a traceback, as `traceback.format_exception_only` writes it: `<class>:
/// <str(exc)>`, or the class alone when `str(exc)` is empty. The original's module prefix
/// (`sqlite3.`) and the frames above it have no counterpart in Rust (rust/app/README.md, Core
/// mode).
pub fn exception_line(class: &str, text: &str) -> String {
    if text.is_empty() {
        class.to_string()
    } else {
        format!("{class}: {text}")
    }
}

/// The production steps over the core's state.
pub struct Live<'a> {
    pub state: &'a State,
    /// The object `NotificationDelivery(...)` made at start.
    pub notifications: &'a Mutex<Option<Arc<NotificationDelivery>>>,
}

fn notifications(
    slot: &Mutex<Option<Arc<NotificationDelivery>>>,
) -> Option<Arc<NotificationDelivery>> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

impl Steps for Live<'_> {
    async fn start_mqtt(&self) -> Step {
        self.state.lifespan.mqtt.start();
        Ok(())
    }

    async fn start_notifications(&self) -> Step {
        let m = &self.state.module;
        let made = state::notification_delivery(
            &m.service,
            &m.settings,
            &self.state.lifespan.mqtt,
            &self.state.wiring,
        );
        *self
            .notifications
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&made));
        made.start();
        Ok(())
    }

    async fn start_service(&self) -> Step {
        if self.state.module.proxy_hub.is_active() {
            self.state.module.proxy_hub.start_reporter();
            let settings = self.state.module.service.settings();
            if settings.provider_proxy_required
                && let Ok(cfg) = proxy_rs::port::api::ProxyConfig::from_settings(&settings)
            {
                match proxy_hub_rs::LoopbackProxyBridge::start(
                    proxy_hub_rs::UpstreamRoute::StaticHttp(cfg),
                )
                .await
                {
                    Ok(bridge) => {
                        log_facade::info!(
                            target: LOGGER,
                            "local loopback proxy bridge active on 127.0.0.1:{} (HomeProxy -> ProxyHub)",
                            bridge.port()
                        );
                        self.state.module.service.browsers.set_bridge(Some(bridge));
                    }
                    Err(e) => {
                        log_facade::warn!(
                            target: LOGGER,
                            "failed to start loopback proxy bridge: {e}"
                        );
                    }
                }
            }
        }
        if self.state.module.worker_coordinator.is_enabled() {
            let browsers = Arc::clone(&self.state.module.service.browsers);
            let mut shutdown_rx = self.state.module.worker_coordinator.subscribe_shutdown();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                        }
                        _ = tick.tick() => {
                            browsers.recycle_if_idle().await;
                        }
                    }
                }
            });
        }
        self.state
            .module
            .service
            .start()
            .await
            .map_err(|e| e.to_string())
    }

    async fn start_kd(&self) -> Step {
        let started = self.state.module.kd_service.start().await;
        started.map_err(|e| exception_line(e.class(), &e.text()))
    }

    async fn start_yasno(&self) -> Step {
        let started = self.state.module.yasno_service.start().await;
        started.map_err(|e| exception_line(e.class(), &e.text()))
    }

    async fn start_backups(&self) -> Step {
        self.state.module.backups.start();
        Ok(())
    }

    fn log_exception(&self, message: &str, exception: &str) {
        super::logging::exception(LOGGER, message, exception);
    }

    async fn stop_notifications(&self) {
        if let Some(made) = notifications(self.notifications) {
            made.stop().await;
        }
    }

    async fn stop_mqtt(&self) {
        self.state.lifespan.mqtt.stop().await;
    }

    async fn stop_backups(&self) {
        self.state.module.backups.stop().await;
    }

    async fn stop_kd(&self) {
        self.state.module.kd_service.stop().await;
    }

    async fn stop_yasno(&self) {
        self.state.module.yasno_service.stop().await;
    }

    async fn stop_service(&self) -> Step {
        self.state.module.worker_coordinator.shutdown();
        let res = self
            .state
            .module
            .service
            .stop()
            .await
            .map_err(|e| e.to_string());
        if let Some(bridge) = self.state.module.service.browsers.bridge() {
            bridge.shutdown();
            self.state.module.service.browsers.set_bridge(None);
        }
        self.state.module.proxy_hub.stop_reporter().await;
        res
    }

    async fn wait_blocking(&self) -> bool {
        let drained = self
            .state
            .wiring
            .blocking
            .close_and_wait(Some(BLOCKING_STOP_TIMEOUT))
            .await;
        if !drained {
            crate::log::log!(
                "core mode: {} blocking task(s) still running after {} s",
                self.state.wiring.blocking.len(),
                BLOCKING_STOP_TIMEOUT.as_secs()
            );
        }
        drained
    }

    fn write_high_water(&self) {
        let store = &self.state.module.service.addresses.integration_store;
        if let Err(e) = store.write_feed_high_water() {
            log_facade::warn!(
                target: "power.addresses",
                "Не вдалося записати high water стрічки станів інтеграцій ({}: {})",
                e.class,
                e.message
            );
        }
    }

    fn close_service(&self) {
        self.state.module.service.close();
    }
}

/// Maximum time [`Live::wait_blocking`] waits for in-flight blocking tasks during stop before
/// continuing shutdown.
pub const BLOCKING_STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the start-up work may take before the line is logged anyway, with a warning:
/// `QUIESCENCE_TIMEOUT` of rust/harness/run_original.py, which waits the same way for the
/// original.
pub const SETTLE_LIMIT: Duration = Duration::from_secs(60);
/// How often the start-up work is looked at.
const SETTLE_POLL: Duration = Duration::from_millis(20);
/// Two idle looks this far apart: a task that just ended may start a follow-up.
const SETTLE_CONFIRM: Duration = Duration::from_millis(50);

/// What identifies one version of a file written by write-and-replace: a replace makes a new
/// file (a new file index or inode), and its write time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    id: (u64, u64),
    modified: Option<std::time::SystemTime>,
}

/// The [`Version`] of the file at `path`; `None` when there is none.
pub fn version(path: &Path) -> Option<Version> {
    let meta = std::fs::metadata(path).ok()?;
    Some(Version {
        id: file_id(path, &meta).ok()?,
        modified: meta.modified().ok(),
    })
}

#[cfg(unix)]
fn file_id(_: &Path, meta: &std::fs::Metadata) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn file_id(path: &Path, _: &std::fs::Metadata) -> std::io::Result<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt as _;
    /// FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE: a replace of the file is never
    /// in the way of this look.
    const SHARE_ALL: u32 = 0x7;
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(SHARE_ALL)
        .open(path)?;
    let info = winapi_util::file::information(&file)?;
    Ok((info.volume_serial_number(), info.file_index()))
}

/// What the start-up work is waiting for, looked at from the state: the original's harness
/// (rust/harness/run_original.py `_busy`) looks at the same work inside the original.
pub struct Startup {
    /// The state feed's high-water file and its version before `service.start()`: the feed
    /// worker rewrites it at the end of every pass, so a new version means its first pass is
    /// done.
    high_water: Option<(PathBuf, Option<Version>)>,
}

impl Startup {
    /// Taken right before `service.start()`.
    pub fn before_start(state: &State) -> Startup {
        let store = &state.module.service.addresses.integration_store;
        let high_water = store.high_water_file().map(|path| {
            let before = version(&path);
            (path, before)
        });
        Startup { high_water }
    }

    /// The start-up work still running, by the names of run_original.py's `_busy`: the cache
    /// backfill, the feed's first pass, and the proxy pool's import checks (its `scanning`,
    /// which also covers a scan when `PROXY_ENABLED` is on).
    pub fn busy(&self, state: &State) -> Vec<&'static str> {
        let service = &state.module.service;
        let mut busy = Vec::new();
        if service.addresses.backfill_pending() {
            busy.push("backfill");
        }
        if let Some((path, before)) = &self.high_water
            && version(path).as_ref() == before.as_ref()
        {
            busy.push("feed:first-pass");
        }
        if service
            .proxy_pool
            .status_dict(0)
            .is_ok_and(|status| status.scanning)
        {
            busy.push("proxy-import");
        }
        busy
    }

    /// Waits until nothing is [`Self::busy`] in two looks [`SETTLE_CONFIRM`] apart, at most
    /// [`SETTLE_LIMIT`]; then what is still running (empty when it settled).
    pub async fn settle(&self, state: &State) -> Vec<&'static str> {
        let deadline = tokio::time::Instant::now() + SETTLE_LIMIT;
        loop {
            let busy = self.busy(state);
            if busy.is_empty() {
                tokio::time::sleep(SETTLE_CONFIRM).await;
                if self.busy(state).is_empty() {
                    return busy;
                }
                continue;
            }
            if tokio::time::Instant::now() >= deadline {
                return busy;
            }
            tokio::time::sleep(SETTLE_POLL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Records every step; fails the steps named in `failing`.
    #[derive(Default)]
    struct Recorder {
        calls: RefCell<Vec<String>>,
        failing: Vec<&'static str>,
    }

    impl Recorder {
        fn step(&self, name: &'static str) -> Step {
            self.calls.borrow_mut().push(name.to_string());
            match self.failing.contains(&name) {
                true => Err(format!("RuntimeError: {name}")),
                false => Ok(()),
            }
        }
    }

    impl Steps for Recorder {
        async fn start_mqtt(&self) -> Step {
            self.step("mqtt.start")
        }
        async fn start_notifications(&self) -> Step {
            self.step("notifications.start")
        }
        async fn start_service(&self) -> Step {
            self.step("service.start")
        }
        async fn start_kd(&self) -> Step {
            self.step("kd_service.start")
        }
        async fn start_yasno(&self) -> Step {
            self.step("yasno_service.start")
        }
        async fn start_backups(&self) -> Step {
            self.step("backups.start")
        }
        fn log_exception(&self, message: &str, exception: &str) {
            self.calls
                .borrow_mut()
                .push(format!("log.exception({message}) <- {exception}"));
        }
        async fn stop_notifications(&self) {
            let _ = self.step("notifications.stop");
        }
        async fn stop_mqtt(&self) {
            let _ = self.step("mqtt.stop");
        }
        async fn stop_backups(&self) {
            let _ = self.step("backups.stop");
        }
        async fn stop_kd(&self) {
            let _ = self.step("kd_service.stop");
        }
        async fn stop_yasno(&self) {
            let _ = self.step("yasno_service.stop");
        }
        async fn stop_service(&self) -> Step {
            self.step("service.stop")
        }
        async fn wait_blocking(&self) -> bool {
            let _ = self.step("blocking.wait");
            true
        }
        fn write_high_water(&self) {
            let _ = self.step("write_feed_high_water");
        }
        fn close_service(&self) {
            let _ = self.step("service.close");
        }
    }

    const STOP: [&str; 9] = [
        "notifications.stop",
        "mqtt.stop",
        "backups.stop",
        "kd_service.stop",
        "yasno_service.stop",
        "service.stop",
        "blocking.wait",
        "write_feed_high_water",
        "service.close",
    ];

    fn run<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime")
            .block_on(future)
    }

    #[test]
    fn the_lifespan_starts_and_stops_in_the_order_of_main_py() {
        let recorder = Recorder::default();
        let started = run(start(&recorder)).expect("a start");
        assert_eq!(
            *recorder.calls.borrow(),
            [
                "mqtt.start",
                "notifications.start",
                "service.start",
                "kd_service.start",
                "yasno_service.start",
                "backups.start"
            ]
        );
        recorder.calls.borrow_mut().clear();
        assert_eq!(run(stop(&recorder, started)), Ok(()));
        assert_eq!(*recorder.calls.borrow(), STOP);
    }

    #[test]
    fn a_failed_kd_or_yasno_start_is_only_logged() {
        let recorder = Recorder {
            failing: vec!["kd_service.start", "yasno_service.start"],
            ..Recorder::default()
        };
        assert!(run(start(&recorder)).is_ok());
        let calls = recorder.calls.borrow();
        assert_eq!(
            calls[3..6],
            [
                "kd_service.start".to_string(),
                format!("log.exception({KD_FAILED}) <- RuntimeError: kd_service.start"),
                "yasno_service.start".to_string(),
            ]
        );
        assert_eq!(
            calls[6],
            format!("log.exception({YASNO_FAILED}) <- RuntimeError: yasno_service.start")
        );
        assert_eq!(calls[7], "backups.start");
        assert_eq!(exception_line("KdDisabled", ""), "KdDisabled");
        assert_eq!(
            exception_line("DatabaseError", "file is not a database"),
            "DatabaseError: file is not a database"
        );
        assert!(
            YASNO_FAILED.starts_with("YASNо:"),
            "the Cyrillic о of the original"
        );
    }

    #[test]
    fn a_failed_start_runs_the_stop_chain_of_what_was_made() {
        let recorder = Recorder {
            failing: vec!["mqtt.start"],
            ..Recorder::default()
        };
        assert_eq!(
            run(start(&recorder)),
            Err("RuntimeError: mqtt.start".to_string())
        );
        let calls = recorder.calls.borrow();
        assert_eq!(calls[0], "mqtt.start");
        // `notifications` was never made: its stop is skipped, mqtt's is not.
        assert_eq!(calls[1..], STOP[1..]);
        drop(calls);

        let recorder = Recorder {
            failing: vec!["service.start"],
            ..Recorder::default()
        };
        assert!(run(start(&recorder)).is_err());
        assert_eq!(recorder.calls.borrow()[3..], STOP);
    }

    #[test]
    fn a_failed_service_stop_still_closes_the_service() {
        let recorder = Recorder {
            failing: vec!["service.stop"],
            ..Recorder::default()
        };
        let started = Started {
            mqtt: true,
            notifications: true,
        };
        assert_eq!(
            run(stop(&recorder, started)),
            Err("RuntimeError: service.stop".to_string())
        );
        assert_eq!(*recorder.calls.borrow(), STOP);
    }

    #[test]
    fn a_replaced_file_is_a_new_version() {
        let folder = std::env::temp_dir().join(format!("dtek-core-version-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).expect("a folder");
        let path = folder.join("dtek.db.feed-hw");
        assert_eq!(version(&path), None);
        std::fs::write(&path, "{}").expect("a file");
        let first = version(&path).expect("a version");
        assert_eq!(version(&path), Some(first.clone()));
        // The same content, written as the integration store writes it: a temporary file
        // replaces the old one.
        let temporary = folder.join("dtek.db.feed-hw.tmp");
        std::fs::write(&temporary, "{}").expect("a file");
        std::fs::rename(&temporary, &path).expect("a replace");
        assert_ne!(version(&path), Some(first));
        let _ = std::fs::remove_dir_all(&folder);
    }
}
