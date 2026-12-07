//! The application log of the original, for the log lines the edge now writes in its place
//! (ADR-031 D5): the bearer lockout's DEBUG and WARNING lines of `AdminAuth.record_failure`
//! (`app/admin.py:454-464`).
//!
//! `configure_logging(settings.log_level, settings.log_file, settings.shared_problems_file)`
//! (`app/main.py:20`, `app/logs.py:281-319`) as logs-rs ports it: the root logger at
//! `POWER_LOG_LEVEL`, a stderr handler, the rotating file `POWER_LOG_FILE` and the shared
//! problems log (WARNING and above, shared-problems-rs). A record goes to every handler whose
//! level it reaches, formatted with `FORMAT` in the local time of `time.localtime` (on Windows
//! the C runtime's zone, `logs_rs::port::api::crt_zone`).
//!
//! Two processes write these files. The door appends to `POWER_LOG_FILE` and never rotates it:
//! the original keeps the file open and rotates it by its own size count, which includes the
//! door's lines (append mode). The shared problems log is byte-range locked by both, as by the
//! bot.

use std::io::Write as _;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

use jiff::tz::TimeZone;
use logs_rs::port::api::{Handler, LogRecord, Logging, format_record};

/// `logging.DEBUG`, `logging.INFO` and `logging.WARNING`.
pub const DEBUG: i64 = 10;
pub const INFO: i64 = 20;
pub const WARNING: i64 = 30;

/// `configure_logging`'s `max_bytes` and `backups` defaults (`app/logs.py:281-282`).
#[cfg(test)]
const MAX_BYTES: i64 = 5 * 1024 * 1024;
#[cfg(test)]
const BACKUPS: i64 = 10;

#[derive(Debug)]
pub struct AppLog {
    logging: Logging,
    zone: TimeZone,
}

/// `path` as the original opens it: relative to its working directory.
#[cfg(test)]
pub fn in_original_cwd(cwd: &Path, path: &str) -> String {
    if path.is_empty() || Path::new(path).is_absolute() {
        return path.to_string();
    }
    cwd.join(path).to_string_lossy().into_owned()
}

impl AppLog {
    /// `configure_logging(level, file, shared_file)` with the original's settings. Relative
    /// files are taken in the original's working directory `cwd`. It makes the log file's
    /// folder, as the original already did at import.
    #[cfg(test)]
    pub fn new(level: &str, file: &str, shared_file: &str, cwd: &Path) -> Result<AppLog, String> {
        let mut logging = Logging::new(false);
        let shared = if py_text::strip(shared_file).is_empty() {
            shared_file.to_string()
        } else {
            in_original_cwd(cwd, shared_file)
        };
        logging
            .configure(
                level,
                &in_original_cwd(cwd, file),
                &shared,
                MAX_BYTES,
                BACKUPS,
            )
            .map_err(|error| error.to_string())?;
        let system = TimeZone::system();
        let zone = if cfg!(windows) {
            logs_rs::port::api::crt_zone(&system, jiff::Timestamp::now())
        } else {
            system
        };
        Ok(AppLog { logging, zone })
    }

    /// `logging.getLogger(name).log(level, message)` at `created_ns` (`time.time_ns()`, the
    /// edge's clock). A logger without its own level takes the root's.
    pub fn log(&self, level: i64, name: &str, message: &str, created_ns: i64) {
        let level_of_logger = match self.logging.level_of(name) {
            0 => self.logging.root_level,
            own => own,
        };
        if level < level_of_logger {
            return;
        }
        let record = LogRecord {
            created_ns,
            level,
            name,
            message,
            exc_text: None,
            stack_info: None,
        };
        for handler in &self.logging.root {
            match handler.as_ref() {
                Handler::Console => {
                    if let Ok(line) = format_record(&record, &self.zone) {
                        let _ = std::io::stderr()
                            .lock()
                            .write_all(format!("{line}\n").as_bytes());
                    }
                }
                Handler::RotatingFile { path, .. } => {
                    if let Ok(line) = format_record(&record, &self.zone) {
                        append(path, &line);
                    }
                }
                Handler::Shared(shared) => {
                    let message = record.problem_message();
                    shared.handle(&record.problem(&message));
                }
            }
        }
    }

    /// The handlers, for the tests.
    #[cfg(test)]
    pub fn handlers(&self) -> &[std::sync::Arc<Handler>] {
        &self.logging.root
    }
}

/// `RotatingFileHandler.emit` without the rollover (see the module): the line and `\n`, UTF-8.
/// A failure is dropped, as `Handler.handleError` only reports it.
fn append(path: &PathBuf, line: &str) {
    let _ = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .and_then(|mut file| file.write_all(format!("{line}\n").as_bytes()));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-11-20T08:00:00Z.
    const NOW_NS: i64 = 1_795_161_600_000_000_000;

    #[test]
    fn lines_reach_the_file_at_the_root_level_and_above() {
        let folder = std::env::temp_dir().join(format!("dtek-applog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let log = AppLog::new("INFO", "logs/service.log", "", &folder).expect("a log");
        assert_eq!(log.handlers().len(), 2);
        log.log(DEBUG, "power.admin", "not written", NOW_NS);
        log.log(
            WARNING,
            "power.admin",
            "Спроби входу (bearer) з 1.2.3.4",
            NOW_NS,
        );
        let text =
            std::fs::read_to_string(folder.join("logs").join("service.log")).expect("a file");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "{text}");
        assert!(lines[0].ends_with(",000 WARNING power.admin: Спроби входу (bearer) з 1.2.3.4"));
        let debug = AppLog::new("debug", "logs/service.log", "", &folder).expect("a log");
        debug.log(DEBUG, "power.admin", "written", NOW_NS);
        let text =
            std::fs::read_to_string(folder.join("logs").join("service.log")).expect("a file");
        assert!(
            text.lines()
                .last()
                .is_some_and(|line| line.ends_with(" DEBUG power.admin: written"))
        );
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn an_unknown_level_is_refused_as_the_original_refuses_it() {
        let folder = std::env::temp_dir();
        assert!(AppLog::new("LOUD", "", "", &folder).is_err());
        let console = AppLog::new("WARNING", "", "  ", &folder).expect("a log");
        assert_eq!(console.handlers().len(), 1);
    }

    #[test]
    fn relative_files_are_the_original_s() {
        let cwd = Path::new("/srv/original");
        assert_eq!(in_original_cwd(cwd, ""), "");
        let relative = in_original_cwd(cwd, "data/logs/service.log");
        assert!(Path::new(&relative).ends_with("data/logs/service.log"));
        assert!(relative.starts_with(&*cwd.to_string_lossy()));
    }
}
