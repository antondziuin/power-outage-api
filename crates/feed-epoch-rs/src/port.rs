//! The Rust port of `feed_epoch.py`.
//!
//! The Rust API is [`api`] (GLOSSARY: `FeedEpoch`). The top-level functions are the plain
//! wrappers that the Python bindings in `lib.rs` are generated from: every top-level `pub fn`
//! here becomes a Python function, so typed functions stay inside [`api`].

#![forbid(unsafe_code)]

mod pinned;

/// The feed epoch: a client's watermarks are valid only within one epoch.
pub mod api {
    use rusqlite::{Connection, OptionalExtension, types::Value};

    /// An epoch is a random odd positive integer below 2^52 (exact in JSON numbers).
    pub type FeedEpoch = i64;

    /// Why an epoch could not be made or stored.
    #[derive(Debug)]
    pub enum FeedEpochError {
        /// The operating system had no random bytes (Python: `OSError` from `os.urandom`).
        Random(getrandom::Error),
        /// SQLite failed in a way the original does not treat as "no feed yet".
        Sqlite(rusqlite::Error),
    }

    impl std::fmt::Display for FeedEpochError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Random(e) => write!(f, "OSError: {e}"),
                Self::Sqlite(e) => write!(f, "sqlite3.{}: {e}", sqlite_error_class(e)),
            }
        }
    }

    impl std::error::Error for FeedEpochError {}

    impl From<rusqlite::Error> for FeedEpochError {
        fn from(e: rusqlite::Error) -> Self {
            Self::Sqlite(e)
        }
    }

    /// 52 random bits. While `rust-anything` pins random numbers (`RUST_ANYTHING_SEED`), the
    /// pinned generator the recording used; otherwise the operating system's CSPRNG, like
    /// `secrets.randbits`.
    fn random_bits_52() -> Result<u64, FeedEpochError> {
        if std::env::var_os("RUST_ANYTHING_SEED").is_some() {
            return Ok(super::pinned::getrandbits(52));
        }
        getrandom::u64()
            .map(|bits| bits >> 12)
            .map_err(FeedEpochError::Random)
    }

    /// `new_epoch` (`feed_epoch.py:12`): random, odd, below 2^52, never equal to `previous`.
    pub fn new_epoch(previous: Option<i64>) -> Result<FeedEpoch, FeedEpochError> {
        loop {
            // A 52-bit value always fits in i64.
            let value = i64::try_from(random_bits_52()? | 1).unwrap_or(1);
            if Some(value) != previous {
                return Ok(value);
            }
        }
    }

    /// The class of `sqlite3` exception CPython raises for this error
    /// (`Modules/_sqlite/util.c`, `_pysqlite_seterror`).
    pub fn sqlite_error_class(error: &rusqlite::Error) -> &'static str {
        let code = match error {
            rusqlite::Error::SqliteFailure(e, _)
            | rusqlite::Error::SqlInputError { error: e, .. } => e.extended_code & 0xff,
            _ => return "Error",
        };
        match code {
            2 | 12 => "InternalError",
            7 => "MemoryError",
            1 | 3 | 4 | 5 | 6 | 8 | 9 | 10 | 13 | 14 | 15 | 16 | 17 => "OperationalError",
            18 => "DataError",
            19 | 20 => "IntegrityError",
            21 | 25 => "InterfaceError",
            _ => "DatabaseError",
        }
    }

    /// `rotate_feed_epoch` (`feed_epoch.py:20`): give the database a new feed epoch with one
    /// UPDATE on the caller's connection; `None` if it predates the feed.
    ///
    /// The caller owns the transaction. Python's `sqlite3` opens one implicitly before the
    /// UPDATE; a `rusqlite` connection in autocommit mode commits the UPDATE at once, so callers
    /// that publish a copy only after a check must wrap this call in their own transaction.
    pub fn rotate_feed_epoch(conn: &Connection) -> Result<Option<FeedEpoch>, FeedEpochError> {
        let cols = "SELECT count(DISTINCT lower(name)) FROM pragma_table_info('integration_meta')
                    WHERE lower(name) IN ('name','value')";
        if conn.query_row(cols, [], |r| r.get::<_, i64>(0))? < 2 {
            return Ok(None);
        }
        let sql = "SELECT value FROM integration_meta WHERE name='feed_epoch'";
        let Some(previous) = conn.query_row(sql, [], |r| r.get::<_, Value>(0)).optional()? else {
            return Ok(None);
        };
        // Python compares the stored value with `!=`: only an INTEGER can equal the new epoch.
        let previous = match previous {
            Value::Integer(value) => Some(value),
            _ => None,
        };
        let epoch = new_epoch(previous)?;
        conn.execute(
            "UPDATE integration_meta SET value=?1 WHERE name='feed_epoch'",
            [epoch],
        )?;
        Ok(Some(epoch))
    }
}

/// Port of `new_epoch` (`feed_epoch.py:12`), the plain wrapper the bindings call.
///
/// `previous` defaults to `None` in the source.
pub fn new_epoch(previous: Option<i64>) -> Result<i64, String> {
    api::new_epoch(previous).map_err(|e| e.to_string())
}
