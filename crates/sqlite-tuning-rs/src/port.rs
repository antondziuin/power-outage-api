//! The Rust port of `sqlite_tuning.py`.
//!
//! The Rust API is [`api`]. The top-level functions are the plain wrappers that the Python
//! bindings in `lib.rs` are generated from: every top-level `pub fn` here becomes a Python
//! function, so typed functions stay inside [`api`].
//!
//! Both exports of the original stay in Python (`rust-anything.json`): `settings()` reads the
//! environment, which a recorded case cannot carry in its arguments, and `tune` takes a
//! `sqlite3.Connection`. `settings_in` and `tune_in` are harness exports instead. Their Python twins
//! (`record-env/sqlite_tuning_twin.py`) set exactly the given variables around a call of the
//! original, and the wrappers here hand the same variables to [`api::settings_from`].

#![forbid(unsafe_code)]

/// Per-connection SQLite performance settings for the service's long-lived connections.
pub mod api {
    use py_text::{parse_int, repr, strip};
    use rusqlite::Connection;

    /// The accepted values of `POWER_SQLITE_SYNCHRONOUS`.
    pub const SYNCHRONOUS_MODES: [&str; 2] = ["NORMAL", "FULL"];
    /// Page cache per connection, in MiB.
    pub const DEFAULT_CACHE_MIB: i64 = 64;
    /// Memory-mapped reads in MiB: 0 on Windows, where a mapped file cannot be replaced by the
    /// operator's compaction.
    pub const DEFAULT_MMAP_MIB: i64 = if cfg!(windows) { 0 } else { 256 };
    /// The largest cache or mmap size accepted, in MiB.
    pub const MAX_MIB: i64 = 4096;

    /// `(synchronous, cache MiB, mmap MiB)`, validated.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct SqliteSettings {
        /// One of [`SYNCHRONOUS_MODES`].
        pub synchronous: &'static str,
        /// `PRAGMA cache_size` in MiB.
        pub cache_mib: i64,
        /// `PRAGMA mmap_size` in MiB.
        pub mmap_mib: i64,
    }

    /// An invalid setting (Python: `ValueError` with this message).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct SettingsError(pub String);

    impl std::fmt::Display for SettingsError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "ValueError: {}", self.0)
        }
    }

    impl std::error::Error for SettingsError {}

    /// Why [`tune`] failed.
    #[derive(Debug)]
    pub enum TuneError {
        /// The environment holds an invalid setting.
        Settings(SettingsError),
        /// SQLite refused a PRAGMA.
        Sqlite(rusqlite::Error),
    }

    impl std::fmt::Display for TuneError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Settings(e) => e.fmt(f),
                Self::Sqlite(e) => write!(f, "OperationalError: {e}"),
            }
        }
    }

    impl std::error::Error for TuneError {}

    /// `os.getenv(name)`: a value that is not valid Unicode is read lossily.
    fn getenv(name: &str) -> Option<String> {
        std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
    }

    /// `_mib` (`sqlite_tuning.py:28`).
    fn mib(
        getenv: &impl Fn(&str) -> Option<String>,
        name: &str,
        default: i64,
    ) -> Result<i64, SettingsError> {
        let raw = getenv(name).unwrap_or_default();
        let raw = strip(&raw);
        if raw.is_empty() {
            return Ok(default);
        }
        let Ok(value) = parse_int(raw) else {
            return Err(SettingsError(format!(
                "{name} очікує ціле число МіБ, отримано: {}",
                repr(raw)
            )));
        };
        let value = value.saturating_i64();
        if !(0..=MAX_MIB).contains(&value) {
            return Err(SettingsError(format!(
                "{name} має бути від 0 до {MAX_MIB} МіБ"
            )));
        }
        Ok(value)
    }

    /// `settings` (`sqlite_tuning.py:41`): the settings from the process environment.
    pub fn settings() -> Result<SqliteSettings, SettingsError> {
        settings_from(getenv)
    }

    /// [`settings`] with the variables read through `getenv` (`None`: not set).
    pub fn settings_from(
        getenv: impl Fn(&str) -> Option<String>,
    ) -> Result<SqliteSettings, SettingsError> {
        let raw = getenv("POWER_SQLITE_SYNCHRONOUS").unwrap_or_default();
        let upper = strip(&raw).to_uppercase();
        let wanted = if upper.is_empty() { "FULL" } else { &upper };
        let Some(&synchronous) = SYNCHRONOUS_MODES.iter().find(|mode| **mode == wanted) else {
            return Err(SettingsError(
                "POWER_SQLITE_SYNCHRONOUS має бути NORMAL або FULL".to_string(),
            ));
        };
        Ok(SqliteSettings {
            synchronous,
            cache_mib: mib(&getenv, "POWER_SQLITE_CACHE_MIB", DEFAULT_CACHE_MIB)?,
            mmap_mib: mib(&getenv, "POWER_SQLITE_MMAP_MIB", DEFAULT_MMAP_MIB)?,
        })
    }

    /// Runs one statement like `sqlite3.Connection.execute`, which accepts PRAGMAs that return
    /// a row (`rusqlite::Connection::execute` refuses those).
    fn execute(conn: &Connection, sql: &str) -> rusqlite::Result<()> {
        let mut statement = conn.prepare(sql)?;
        let mut rows = statement.query([])?;
        while rows.next()?.is_some() {}
        Ok(())
    }

    /// `tune` (`sqlite_tuning.py:49`): apply [`settings`] to a freshly opened connection
    /// (outside any transaction).
    pub fn tune(conn: &Connection) -> Result<(), TuneError> {
        tune_with(conn, settings().map_err(TuneError::Settings)?)
    }

    /// [`tune`] with settings the caller already read.
    pub fn tune_with(conn: &Connection, settings: SqliteSettings) -> Result<(), TuneError> {
        let SqliteSettings {
            synchronous,
            cache_mib,
            mmap_mib,
        } = settings;
        let statements = [
            format!("PRAGMA synchronous = {synchronous}"),
            // A negative cache_size is in KiB rather than pages.
            format!("PRAGMA cache_size = {}", -cache_mib * 1024),
            format!("PRAGMA mmap_size = {}", mmap_mib * 1024 * 1024),
            "PRAGMA temp_store = MEMORY".to_string(),
        ];
        for sql in &statements {
            execute(conn, sql).map_err(TuneError::Sqlite)?;
        }
        Ok(())
    }
}

/// The variables a harness case sets: a dict of names to strings. Like the Python twin, only the
/// three `POWER_SQLITE_*` names are used, and `os.environ` refuses a value that is not a string.
fn env_lookup(env: &serde_json::Value) -> Result<impl Fn(&str) -> Option<String> + '_, String> {
    const NAMES: [&str; 3] = [
        "POWER_SQLITE_SYNCHRONOUS",
        "POWER_SQLITE_CACHE_MIB",
        "POWER_SQLITE_MMAP_MIB",
    ];
    let Some(vars) = env.as_object() else {
        return Err("AttributeError: env has no attribute 'items'".to_string());
    };
    if NAMES
        .iter()
        .any(|name| vars.get(*name).is_some_and(|v| !v.is_string()))
    {
        return Err("TypeError: str expected".to_string());
    }
    Ok(move |name: &str| vars.get(name).and_then(|v| v.as_str()).map(str::to_string))
}

/// Harness export: `settings()` with exactly the variables in `env` set.
pub fn settings_in(env: serde_json::Value) -> Result<(String, i64, i64), String> {
    let s = api::settings_from(env_lookup(&env)?).map_err(|e| e.to_string())?;
    Ok((s.synchronous.to_string(), s.cache_mib, s.mmap_mib))
}

/// Harness export: `tune()` with exactly the variables in `env` set, on a new database file;
/// returns the four PRAGMA values read back.
pub fn tune_in(env: serde_json::Value) -> Result<serde_json::Value, String> {
    let settings = api::settings_from(env_lookup(&env)?).map_err(|e| e.to_string())?;
    let dir = std::env::temp_dir().join(format!(
        "sqlite-tuning-rs-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).map_err(|e| format!("OSError: {e}"))?;
    let result = (|| {
        let conn = rusqlite::Connection::open(dir.join("tune.db")).map_err(|e| e.to_string())?;
        api::tune_with(&conn, settings).map_err(|e| e.to_string())?;
        let mut out = serde_json::Map::new();
        for name in ["synchronous", "cache_size", "mmap_size", "temp_store"] {
            let value: i64 = conn
                .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
                .map_err(|e| e.to_string())?;
            out.insert(name.to_string(), value.into());
        }
        Ok(serde_json::Value::Object(out))
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}
