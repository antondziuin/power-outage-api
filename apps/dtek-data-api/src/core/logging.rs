//! The application log of core mode: `configure_logging(settings.log_level, settings.log_file,
//! settings.shared_problems_file)` of app/main.py:20, run before any service is built, as the
//! original runs it at import (routes plan slice C1).
//!
//! logs-rs ports the configuration (`Logging::configure`: the root level, a stderr handler, the
//! `RotatingFileHandler` of `POWER_LOG_FILE` with 5 MiB and 10 backups, the shared problems log at
//! WARNING and above, `httpx` and `httpcore` at WARNING). This module is the part Python's
//! `logging` module does at run time: the unit crates log through the `log` facade, and
//! [`CoreLog`] routes each record to the configured handlers, formatted with logs-rs's `FORMAT`
//! in the local time of `time.localtime` (on Windows the C runtime's zone) at the core's clock
//! (`POWER_TEST_NOW`, ADR-020).
//!
//! The rotating file is `RotatingFileHandler(path, maxBytes, backupCount, encoding="utf-8",
//! delay=True)` of CPython 3.13: opened on the first record, rolled over before a record when the
//! file is not empty and its size plus the record's length in characters (with its `\n`) reaches
//! `maxBytes`, by renaming `<file>.<i>` to `<file>.<i+1>` from the oldest down and the file to
//! `<file>.1`; written in text mode, so a `\n` is `\r\n` on Windows.

use std::fs::File;
use std::io::{Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use jiff::tz::TimeZone;
use logs_rs::port::api::{Handler, LogRecord, Logging, format_record};

use crate::edge::Clock;

/// `configure_logging`'s `max_bytes` and `backups` defaults (`app/logs.py:281-282`).
pub const MAX_BYTES: i64 = 5 * 1024 * 1024;
pub const BACKUPS: i64 = 10;
/// Bounded queue capacity for the background file/shared-problems logger thread so log calls on
/// Tokio workers never block or sleep on disk I/O or lock contention.
const FILE_QUEUE_CAPACITY: usize = 2048;
/// Maximum wait for [`CoreLog::flush`] to observe the background thread draining queued writes.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

/// The logger a unit crate's record belongs to. Most crates name the original's logger as
/// their target; a crate that logs with its module path is mapped to the logger of the module
/// it ports.
pub fn logger_name(target: &str) -> &str {
    let krate = target.split("::").next().unwrap_or(target);
    match krate {
        "backup_rs" => "power.backup",
        "db_rs" => "dtek.db",
        "fetchers_rs" => "dtek.fetcher",
        "iis_incidents_rs" => "dtek.iis",
        _ => target,
    }
}

/// `logging.<LEVEL>` of a `log` level.
pub fn python_level(level: log_facade::Level) -> i64 {
    match level {
        log_facade::Level::Error => 40,
        log_facade::Level::Warn => 30,
        log_facade::Level::Info => 20,
        log_facade::Level::Debug => 10,
        log_facade::Level::Trace => 5,
    }
}

/// One `RotatingFileHandler`: its path, limits and stream (`None` until the first record).
#[derive(Debug)]
struct Rotating {
    path: PathBuf,
    max_bytes: i64,
    backups: i64,
    stream: Mutex<Option<File>>,
}

impl Rotating {
    /// `RotatingFileHandler.emit(record)`: the rollover check, then the line.
    fn emit(&self, line: &str) -> std::io::Result<()> {
        let mut stream = self.stream.lock().unwrap_or_else(PoisonError::into_inner);
        // bpo-45401: never roll over anything but a regular file.
        let regular = std::fs::metadata(&self.path).map_or(true, |m| m.is_file());
        if stream.is_none() {
            *stream = Some(open(&self.path)?);
        }
        if regular && self.max_bytes > 0 {
            let position = match stream.as_mut() {
                Some(file) => file.seek(SeekFrom::End(0))?,
                None => 0,
            };
            // gh-116263: an empty file is never rolled over; `len(msg)` counts characters.
            let length = line.chars().count() as u64 + 1;
            if position > 0 && position + length >= self.max_bytes.unsigned_abs() {
                *stream = None;
                self.roll_over()?;
                *stream = Some(open(&self.path)?);
            }
        }
        if let Some(file) = stream.as_mut() {
            file.write_all(text_mode(line).as_bytes())?;
            file.flush()?;
        }
        Ok(())
    }

    /// `doRollover()` with `delay=True`: the stream is closed by the caller.
    fn roll_over(&self) -> std::io::Result<()> {
        if self.backups <= 0 {
            return Ok(());
        }
        let numbered = |i: i64| {
            let mut name = self.path.clone().into_os_string();
            name.push(format!(".{i}"));
            PathBuf::from(name)
        };
        for i in (1..self.backups).rev() {
            let (source, target) = (numbered(i), numbered(i + 1));
            if source.exists() {
                if target.exists() {
                    std::fs::remove_file(&target)?;
                }
                std::fs::rename(&source, &target)?;
            }
        }
        let first = numbered(1);
        if first.exists() {
            std::fs::remove_file(&first)?;
        }
        if self.path.exists() {
            std::fs::rename(&self.path, &first)?;
        }
        Ok(())
    }
}

/// `open(path, "a", encoding="utf-8")`.
fn open(path: &Path) -> std::io::Result<File> {
    File::options().create(true).append(true).open(path)
}

/// The record's text as a text-mode stream writes it: `\n` is the platform's line end.
fn text_mode(line: &str) -> String {
    let line = format!("{line}\n");
    if cfg!(windows) {
        line.replace('\n', "\r\n")
    } else {
        line
    }
}

/// A file or shared-problems write dispatched to the dedicated background logger thread.
enum SinkJob {
    File {
        index: usize,
        line: String,
    },
    Shared {
        index: usize,
        created_ns: i64,
        level: i64,
        name: String,
        message: String,
    },
    Flush(mpsc::SyncSender<()>),
}

/// Dedicated OS background thread owning the rotating log files and shared-problems handlers so
/// callers on Tokio worker threads never block or sleep on disk I/O or lock contention.
struct FileSink {
    sender: Option<mpsc::SyncSender<SinkJob>>,
    worker: Option<JoinHandle<()>>,
    dropped: AtomicU64,
}

impl std::fmt::Debug for FileSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileSink")
            .field("dropped", &self.dropped.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl FileSink {
    fn spawn(
        files: Vec<Rotating>,
        shared: Vec<Arc<Handler>>,
        capacity: usize,
    ) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<SinkJob>(capacity.max(1));
        let worker = std::thread::Builder::new()
            .name("dtek-core-log".to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    match job {
                        SinkJob::File { index, line } => {
                            if let Some(file) = files.get(index) {
                                // `handleError`: a failed write does not stop the others.
                                let _ = file.emit(&line);
                            }
                        }
                        SinkJob::Shared {
                            index,
                            created_ns,
                            level,
                            name,
                            message,
                        } => {
                            if let Some(Handler::Shared(handler)) =
                                shared.get(index).map(Arc::as_ref)
                            {
                                let record = LogRecord {
                                    created_ns,
                                    level,
                                    name: &name,
                                    message: &message,
                                    exc_text: None,
                                    stack_info: None,
                                };
                                handler.handle(&record.problem(&message));
                            }
                        }
                        SinkJob::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            })?;
        Ok(Self {
            sender: Some(tx),
            worker: Some(worker),
            dropped: AtomicU64::new(0),
        })
    }

    fn enqueue(&self, job: SinkJob) {
        if let Some(sender) = &self.sender
            && sender.try_send(job).is_err()
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn flush(&self) {
        if let Some(sender) = &self.sender {
            let (ack_tx, ack_rx) = mpsc::sync_channel(1);
            if sender.send(SinkJob::Flush(ack_tx)).is_ok() {
                let _ = ack_rx.recv_timeout(FLUSH_TIMEOUT);
            }
        }
    }

    #[cfg(test)]
    fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl Drop for FileSink {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Dispatch slot corresponding to an entry in `Logging::root`.
#[derive(Debug)]
enum HandlerSlot {
    Console { level: i64 },
    RotatingFile { level: i64, index: usize },
    Shared { level: i64, index: usize },
}

/// The configured logging tree and what its handlers hold.
#[derive(Debug)]
struct Configured {
    logging: Logging,
    zone: TimeZone,
    clock: Clock,
    slots: Vec<HandlerSlot>,
    sink: Option<FileSink>,
}

impl Configured {
    fn new(
        logging: Logging,
        zone: TimeZone,
        clock: Clock,
        files: Vec<Rotating>,
        capacity: usize,
    ) -> Result<Self, String> {
        let mut slots = Vec::with_capacity(logging.root.len());
        let mut shared = Vec::new();
        let mut file_index = 0usize;
        for handler in &logging.root {
            let level = handler.level();
            match handler.as_ref() {
                Handler::Console => slots.push(HandlerSlot::Console { level }),
                Handler::RotatingFile { .. } => {
                    slots.push(HandlerSlot::RotatingFile {
                        level,
                        index: file_index,
                    });
                    file_index += 1;
                }
                Handler::Shared(_) => {
                    let index = shared.len();
                    shared.push(Arc::clone(handler));
                    slots.push(HandlerSlot::Shared { level, index });
                }
            }
        }
        let sink = if files.is_empty() && shared.is_empty() {
            None
        } else {
            Some(
                FileSink::spawn(files, shared, capacity)
                    .map_err(|error| format!("OSError: {error}"))?,
            )
        };
        Ok(Self {
            logging,
            zone,
            clock,
            slots,
            sink,
        })
    }

    /// `logger.getEffectiveLevel()`: the level of the logger or of its nearest dotted parent
    /// that has one, else the root's.
    fn effective_level(&self, name: &str) -> i64 {
        let mut name = name;
        loop {
            match self.logging.level_of(name) {
                0 => match name.rsplit_once('.') {
                    Some((parent, _)) => name = parent,
                    None => return self.logging.root_level,
                },
                own => return own,
            }
        }
    }

    /// `logger.handle(record)` for a record of `level` with `message` and, from
    /// `log.exception`, the formatted exception `exc_text`.
    fn handle(&self, level: i64, name: &str, message: &str, exc_text: Option<&str>) {
        if level < self.effective_level(name) {
            return;
        }
        let record = LogRecord {
            created_ns: self.clock.now_ns(),
            level,
            name,
            message,
            exc_text,
            stack_info: None,
        };
        let line = format_record(&record, &self.zone);
        for slot in &self.slots {
            match *slot {
                HandlerSlot::Console { level: min } if level >= min => {
                    if let Ok(line) = &line {
                        crate::log::line(&format!("{line}\n"));
                    }
                }
                HandlerSlot::RotatingFile { level: min, index } if level >= min => {
                    if let (Some(sink), Ok(line)) = (&self.sink, &line) {
                        sink.enqueue(SinkJob::File {
                            index,
                            line: line.clone(),
                        });
                    }
                }
                HandlerSlot::Shared { level: min, index } if level >= min => {
                    if let Some(sink) = &self.sink {
                        sink.enqueue(SinkJob::Shared {
                            index,
                            created_ns: record.created_ns,
                            level,
                            name: name.to_string(),
                            message: record.problem_message(),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    fn flush(&self) {
        if let Some(sink) = &self.sink {
            sink.flush();
        }
    }
}

/// The `log` facade's logger of core mode; empty until [`configure`].
#[derive(Debug, Default)]
pub struct CoreLog {
    configured: RwLock<Option<Configured>>,
}

impl log_facade::Log for CoreLog {
    fn enabled(&self, _: &log_facade::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log_facade::Record<'_>) {
        let configured = self
            .configured
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(configured) = configured.as_ref() {
            let message = record.args().to_string();
            configured.handle(
                python_level(record.level()),
                logger_name(record.target()),
                &message,
                None,
            );
        }
    }

    fn flush(&self) {
        let configured = self
            .configured
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(configured) = configured.as_ref() {
            configured.flush();
        }
    }
}

static CORE_LOG: OnceLock<CoreLog> = OnceLock::new();

/// The logger every `log` record of the process reaches once [`configure`] has run.
fn core_log() -> &'static CoreLog {
    CORE_LOG.get_or_init(CoreLog::default)
}

/// `configure_logging(level, file, shared_file)` with the settings' values, installed as the
/// `log` facade's logger. An error is what the original raises at import (an unknown level, a
/// log folder it cannot make): core mode does not start.
pub fn configure(settings: &config_rs::port::api::Settings, clock: Clock) -> Result<(), String> {
    let mut logging = Logging::new(false);
    logging
        .configure(
            &settings.log_level,
            &settings.log_file,
            &settings.shared_problems_file,
            MAX_BYTES,
            BACKUPS,
        )
        .map_err(|error| format!("{}: {}", error.class, error.message))?;
    let files = logging
        .root
        .iter()
        .filter_map(|handler| match handler.as_ref() {
            Handler::RotatingFile {
                path,
                max_bytes,
                backups,
            } => Some(Rotating {
                path: path.clone(),
                max_bytes: *max_bytes,
                backups: *backups,
                stream: Mutex::new(None),
            }),
            _ => None,
        })
        .collect();
    let configured = Configured::new(
        logging,
        local_zone(clock),
        clock,
        files,
        FILE_QUEUE_CAPACITY,
    )?;
    let log = core_log();
    // Drop any replaced `Configured` (and join its old background thread) outside the write lock.
    let previous = {
        let mut guard = log
            .configured
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        guard.replace(configured)
    };
    drop(previous);
    // Only the first call installs it; a later configure replaces the handlers, as Python's does.
    if log_facade::set_logger(log).is_ok() {
        log_facade::set_max_level(log_facade::LevelFilter::Trace);
    }
    Ok(())
}

/// Flushes and closes the configured file handlers and joins the background writer thread.
pub fn shutdown() {
    let Some(log) = CORE_LOG.get() else {
        return;
    };
    let configured = log
        .configured
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    drop(configured);
}

/// `logging.getLogger(name).exception(message)`: an ERROR record whose `exc_text` is
/// `exception`, the last line of the original's traceback (`<class>: <message>`; the frames
/// have no counterpart in Rust). Formatted as logs-rs formats it: the message, a line end, then
/// the exception, in every handler (the shared problems log included).
pub fn exception(name: &str, message: &str, exception: &str) {
    let configured = core_log()
        .configured
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(configured) = configured.as_ref() {
        configured.handle(40, name, message, Some(exception));
    }
}

/// The zone of `time.localtime` at the clock's now.
pub fn local_zone(clock: Clock) -> TimeZone {
    let system = TimeZone::system();
    if cfg!(windows) {
        let now = jiff::Timestamp::from_nanosecond(i128::from(clock.now_ns()))
            .unwrap_or(jiff::Timestamp::UNIX_EPOCH);
        logs_rs::port::api::crt_zone(&system, now)
    } else {
        system
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rotating(dir: &Path, max_bytes: i64, backups: i64) -> Rotating {
        Rotating {
            path: dir.join("service.log"),
            max_bytes,
            backups,
            stream: Mutex::new(None),
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dtek-core-log-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch folder");
        dir
    }

    fn eol() -> &'static str {
        if cfg!(windows) { "\r\n" } else { "\n" }
    }

    #[test]
    fn crates_log_as_the_original_modules() {
        assert_eq!(logger_name("backup_rs::port::api"), "power.backup");
        assert_eq!(logger_name("db_rs::port::api::migrate"), "dtek.db");
        assert_eq!(logger_name("fetchers_rs::port::api::http"), "dtek.fetcher");
        assert_eq!(logger_name("iis_incidents_rs::port::api"), "dtek.iis");
        assert_eq!(logger_name("dtek.poller"), "dtek.poller");
        assert_eq!(python_level(log_facade::Level::Warn), 30);
    }

    #[test]
    fn the_file_rolls_over_as_rotating_file_handler() {
        let dir = scratch("roll");
        let handler = rotating(&dir, 20, 2);
        // 9 characters and the line end: 0 + 10 < 20, then 10/11 + 10 >= 20 rolls over.
        handler.emit("aaaaaaaaa").expect("first");
        handler.emit("bbbbbbbbb").expect("second");
        handler.emit("ccccccccc").expect("third");
        handler.emit("ddddddddd").expect("fourth");
        drop(handler);
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
        let eol = eol();
        assert_eq!(read("service.log"), format!("ddddddddd{eol}"));
        assert_eq!(read("service.log.1"), format!("ccccccccc{eol}"));
        assert_eq!(read("service.log.2"), format!("bbbbbbbbb{eol}"));
        assert!(!dir.join("service.log.3").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_file_is_never_rolled_over_and_no_backups_means_no_rollover() {
        let dir = scratch("empty");
        let handler = rotating(&dir, 5, 0);
        handler.emit("a long line").expect("first");
        handler.emit("another").expect("second");
        drop(handler);
        let text = std::fs::read_to_string(dir.join("service.log")).unwrap_or_default();
        let eol = eol();
        assert_eq!(text, format!("a long line{eol}another{eol}"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_effective_level_walks_up_the_dotted_names() {
        let mut logging = Logging::new(false);
        logging
            .configure("INFO", "", "", MAX_BYTES, BACKUPS)
            .expect("configure");
        logging.levels.insert("dtek".into(), 40);
        let clock = Clock::from_test_now(Some("2026-11-20T10:00:00+02:00")).expect("clock");
        let configured = Configured::new(
            logging,
            TimeZone::UTC,
            clock,
            Vec::new(),
            FILE_QUEUE_CAPACITY,
        )
        .expect("configured");
        assert_eq!(configured.effective_level("dtek.poller"), 40);
        assert_eq!(configured.effective_level("httpx"), 30);
        assert_eq!(configured.effective_level("power.mqtt"), 20);
    }

    #[test]
    fn an_exception_follows_its_message_as_log_exception_writes_it() {
        let dir = scratch("exception");
        let path = dir.join("app.log");
        let mut logging = Logging::new(false);
        logging
            .configure("INFO", &path.to_string_lossy(), "", MAX_BYTES, BACKUPS)
            .expect("configure");
        let clock = Clock::from_test_now(Some("2026-11-20T10:00:00+02:00")).expect("clock");
        let configured = Configured::new(
            logging,
            TimeZone::UTC,
            clock,
            vec![rotating(&dir, MAX_BYTES, BACKUPS)],
            FILE_QUEUE_CAPACITY,
        )
        .expect("configured");
        configured.handle(
            40,
            "dtek.api",
            "start failed",
            Some("DatabaseError: file is not a database"),
        );
        configured.flush();
        drop(configured);
        let eol = eol();
        assert_eq!(
            std::fs::read_to_string(dir.join("service.log")).unwrap_or_default(),
            format!(
                "2026-11-20 08:00:00,000 ERROR dtek.api: start failed{eol}DatabaseError: file is not a database{eol}"
            )
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn background_sink_writes_shared_problems_and_flushes_without_blocking() {
        let dir = scratch("shared");
        let log_path = dir.join("service.log");
        let shared_path = dir.join("problems.log");
        let mut logging = Logging::new(false);
        logging
            .configure(
                "INFO",
                &log_path.to_string_lossy(),
                &shared_path.to_string_lossy(),
                MAX_BYTES,
                BACKUPS,
            )
            .expect("configure");
        let clock = Clock::from_test_now(Some("2026-11-20T10:00:00+02:00")).expect("clock");
        let configured = Configured::new(
            logging,
            TimeZone::UTC,
            clock,
            vec![rotating(&dir, MAX_BYTES, BACKUPS)],
            16,
        )
        .expect("configured");
        configured.handle(30, "dtek.api", "upstream timeout", None);
        configured.flush();
        assert_eq!(configured.sink.as_ref().map(FileSink::dropped), Some(0));
        drop(configured);
        let service_text = std::fs::read_to_string(&log_path).unwrap_or_default();
        let problems_text = std::fs::read_to_string(&shared_path).unwrap_or_default();
        assert!(service_text.contains("WARNING dtek.api: upstream timeout"));
        assert!(problems_text.contains("upstream timeout"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enqueue_drops_without_blocking_when_channel_is_saturated() {
        let (tx, rx) = mpsc::sync_channel::<SinkJob>(1);
        let sink = FileSink {
            sender: Some(tx),
            worker: None,
            dropped: AtomicU64::new(0),
        };
        sink.enqueue(SinkJob::File {
            index: 0,
            line: "first".into(),
        });
        sink.enqueue(SinkJob::File {
            index: 0,
            line: "second".into(),
        });
        assert_eq!(sink.dropped(), 1);
        drop(rx);
    }
}
