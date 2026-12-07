//! Port of `app/backup.py`: online SQLite copies (`VACUUM INTO`, `PRAGMA quick_check`, a new
//! feed epoch, optional gzip), the automatic copies of a folder, and [`BackupService`].
//!
//! The seams the original's tests monkeypatch (`disk_usage`, `time`, `_quick_check`,
//! `rotate_feed_epoch`, `_sync`, `GzipFile.write`, `datetime.now`) are the fields of [`Probes`];
//! [`Probes::default`] is what the original uses.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use feed_epoch_rs::port::api::{FeedEpochError, rotate_feed_epoch, sqlite_error_class};
use flate2::{Compression, CrcWriter, write::DeflateEncoder};
use indexmap::IndexMap;
use py_os::{ENOSPC, OsError};
use rusqlite::{Connection, OpenFlags};

/// How often the service looks for databases that are due (seconds).
pub const CHECK_INTERVAL: f64 = 3600.0;
/// Automatic copies: plain (`POWER_BACKUP_COMPRESS=0` and older releases) and gzip.
pub const AUTO_SUFFIXES: [&str; 2] = [".db", ".db.gz"];
/// The default gzip level (`POWER_BACKUP_GZIP_LEVEL`).
pub const GZIP_LEVEL: i64 = 1;
/// Bytes read per step while compressing.
pub const CHUNK: usize = 1024 * 1024;
/// SQLite runs the progress handler every this many virtual machine steps.
const PROGRESS_STEPS: i32 = 100_000;

/// What the original raises.
#[derive(Debug)]
pub enum BackupError {
    /// `OSError` and its subclasses (low space: `[Errno 28] Backup needs ...`).
    Os(OsError),
    /// A `sqlite3` exception.
    Sqlite(rusqlite::Error),
    /// `RuntimeError`: the copy failed `PRAGMA quick_check`.
    QuickCheck,
    /// `ValueError` (`zlib`: a gzip level outside -1..9; settings allow 1..9).
    Level(i64),
    /// `Path.glob` refused the pattern (`NotImplementedError` for a prefix like `x:`).
    Pattern(py_glob::GlobError),
}

impl BackupError {
    /// The Python exception class.
    pub fn class(&self) -> &'static str {
        match self {
            Self::Os(e) => e.class,
            Self::Sqlite(e) => sqlite_error_class(e),
            Self::QuickCheck => "RuntimeError",
            Self::Level(_) => "ValueError",
            Self::Pattern(e) => e.class(),
        }
    }
}

impl fmt::Display for BackupError {
    /// `str(error)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Os(e) => e.fmt(f),
            Self::Sqlite(rusqlite::Error::SqliteFailure(_, Some(text)))
            | Self::Sqlite(rusqlite::Error::SqlInputError { msg: text, .. }) => f.write_str(text),
            Self::Sqlite(e) => e.fmt(f),
            Self::QuickCheck => f.write_str("Резервна копія не пройшла PRAGMA quick_check"),
            Self::Level(_) => f.write_str("Invalid initialization option"),
            Self::Pattern(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for BackupError {}

impl From<rusqlite::Error> for BackupError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

impl From<OsError> for BackupError {
    fn from(e: OsError) -> Self {
        Self::Os(e)
    }
}

impl From<FeedEpochError> for BackupError {
    fn from(e: FeedEpochError) -> Self {
        match e {
            FeedEpochError::Sqlite(e) => Self::Sqlite(e),
            FeedEpochError::Random(e) => Self::Os(OsError::plain(e.to_string())),
        }
    }
}

type Seam<T> = Arc<dyn Fn(&T) -> Result<(), BackupError> + Send + Sync>;
type FreeBytes = Arc<dyn Fn(&Path) -> io::Result<u64> + Send + Sync>;
type QuickCheck = Arc<dyn Fn(&Connection) -> rusqlite::Result<Vec<String>> + Send + Sync>;
type WriteBlock = Arc<dyn Fn(&mut dyn Write, &[u8]) -> Result<(), BackupError> + Send + Sync>;

/// The seams of the original (what its tests monkeypatch).
#[derive(Clone)]
pub struct Probes {
    /// `shutil.disk_usage(path).free`.
    pub free_bytes: FreeBytes,
    /// `time.monotonic()`.
    pub monotonic: Arc<dyn Fn() -> f64 + Send + Sync>,
    /// `time.time()` (also the clock of `datetime.now(timezone.utc)`).
    pub now: Arc<dyn Fn() -> f64 + Send + Sync>,
    /// `_quick_check`: the first column of `PRAGMA quick_check`.
    pub quick_check: QuickCheck,
    /// `rotate_feed_epoch` on the copy.
    pub rotate: Seam<Connection>,
    /// `_sync`: the copy is on disk before it gets its final name.
    pub sync: Seam<File>,
    /// `GzipFile.write` of one block.
    pub write: WriteBlock,
    /// `asyncio.to_thread` of a round (rust/app: its tracked pool, routes plan 3.8).
    pub blocking: blocking_pool::BlockingPool,
}

impl Default for Probes {
    fn default() -> Self {
        let start = Instant::now();
        Self {
            // shutil.disk_usage: all free bytes on Windows, f_bavail on POSIX.
            free_bytes: Arc::new(|p| {
                if cfg!(windows) {
                    fs2::free_space(p)
                } else {
                    fs2::available_space(p)
                }
            }),
            monotonic: Arc::new(move || start.elapsed().as_secs_f64()),
            now: Arc::new(|| seconds(SystemTime::now())),
            quick_check: Arc::new(|conn| {
                let mut statement = conn.prepare("PRAGMA quick_check")?;
                statement.query_map([], |row| row.get(0))?.collect()
            }),
            rotate: Arc::new(|conn| Ok(rotate_feed_epoch(conn).map(drop)?)),
            sync: Arc::new(|file| file.sync_all().map_err(|e| OsError::bare(&e).into())),
            write: Arc::new(|out, block| {
                out.write_all(block).map_err(|e| OsError::bare(&e).into())
            }),
            blocking: Default::default(),
        }
    }
}

/// Seconds since the Unix epoch, negative before it.
pub fn seconds(time: SystemTime) -> f64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs_f64(),
        Err(e) => -e.duration().as_secs_f64(),
    }
}

/// `stat().st_dev`: the volume of a path.
fn device(path: &Path) -> Result<u64, OsError> {
    #[cfg(windows)]
    let dev = winapi_util::Handle::from_path_any(path)
        .and_then(|h| winapi_util::file::information(&h))
        .map(|info| info.volume_serial_number());
    #[cfg(not(windows))]
    let dev = std::fs::metadata(path).map(|m| std::os::unix::fs::MetadataExt::dev(&m));
    dev.map_err(|e| OsError::io(&e, path))
}

/// `_BackupSpace`: free space for the copy in its folder and for the live WAL on its volume.
struct BackupSpace {
    directory: PathBuf,
    wal_directory: Option<PathBuf>,
    reserve: i64,
    next_check: f64,
    error: Option<OsError>,
    probes: Probes,
}

impl BackupSpace {
    fn new(
        source: &Path,
        directory: &Path,
        snapshot: i64,
        probes: Probes,
    ) -> Result<Self, OsError> {
        let wal_directory = (device(source)? != device(directory)?).then(|| parent(source));
        let reserve = (8_i64 << 30).min((64_i64 << 20).max(snapshot.div_euclid(4)));
        let directory = directory.into();
        let mut space = Self {
            directory,
            wal_directory,
            reserve,
            next_check: 0.0,
            error: None,
            probes,
        };
        space.check(snapshot)?;
        Ok(space)
    }

    fn check(&mut self, incoming: i64) -> Result<(), OsError> {
        let wanted = [
            (Some(&self.directory), incoming + self.reserve),
            (self.wal_directory.as_ref(), self.reserve),
        ];
        for (directory, required) in wanted {
            let Some(directory) = directory else { continue };
            let free =
                (self.probes.free_bytes)(directory).map_err(|e| OsError::io(&e, directory))?;
            if i128::from(free) < i128::from(required) {
                let text = format!("Backup needs {required} free bytes, found {free}");
                return Err(OsError::errno(ENOSPC, text, Some(directory)));
            }
        }
        self.next_check = (self.probes.monotonic)() + 1.0;
        Ok(())
    }

    fn poll(&mut self) -> Result<(), OsError> {
        if (self.probes.monotonic)() >= self.next_check {
            self.check(0)
        } else {
            Ok(())
        }
    }

    /// `sqlite_progress`: true interrupts SQLite once the space check failed.
    fn sqlite_progress(&mut self) -> bool {
        self.poll().map_err(|e| self.error = Some(e)).is_err()
    }
}

type Guard = Arc<Mutex<BackupSpace>>;

fn lock(guard: &Guard) -> MutexGuard<'_, BackupSpace> {
    guard.lock().unwrap_or_else(PoisonError::into_inner)
}

fn watch(conn: &Connection, guard: &Guard) -> Result<(), BackupError> {
    let guard = guard.clone();
    conn.progress_handler(PROGRESS_STEPS, Some(move || lock(&guard).sqlite_progress()));
    Ok(())
}

/// An `OperationalError` that the space check caused becomes the space check's `OSError`.
fn space_error(result: Result<(), BackupError>, guard: Option<&Guard>) -> Result<(), BackupError> {
    match result {
        Err(BackupError::Sqlite(e)) if sqlite_error_class(&e) == "OperationalError" => Err(guard
            .and_then(|g| lock(g).error.clone())
            .map_or(BackupError::Sqlite(e), BackupError::Os)),
        other => other,
    }
}

fn parent(path: &Path) -> PathBuf {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .into()
}

fn name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn open(path: &Path, flags: OpenFlags) -> Result<Connection, BackupError> {
    let flags = flags | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).map_err(|e| match e {
        // rusqlite appends the path; sqlite3_errmsg (what Python shows) does not.
        rusqlite::Error::SqliteFailure(code, Some(text)) => {
            let text = text
                .strip_suffix(&format!(": {}", path.display()))
                .unwrap_or(&text)
                .into();
            BackupError::Sqlite(rusqlite::Error::SqliteFailure(code, Some(text)))
        }
        other => BackupError::Sqlite(other),
    })?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(BackupError::Sqlite)?;
    Ok(conn)
}

/// `backup_sqlite` (`backup.py:72`; `Probes::default()` for the original's seams): a copy without free pages, checked, with a new feed epoch, then gzip of
/// `level` when `compress`, published atomically as `target`; temporaries next to `target` are
/// removed whatever happens.
pub fn backup_sqlite(
    source: &Path,
    target: &Path,
    compress: bool,
    level: i64,
    probes: &Probes,
) -> Result<(), BackupError> {
    let raw = target.with_file_name(format!(".{}.vacuum.tmp", name(target)));
    let packed = target.with_file_name(format!(".{}.tmp", name(target)));
    let mut temporaries = ["", "-journal", "-wal", "-shm"]
        .map(|end| format!("{}{end}", name(&raw)))
        .map(|n| raw.with_file_name(n))
        .to_vec();
    temporaries.push(packed.clone());
    let clean = || {
        temporaries
            .iter()
            .try_for_each(|path| py_os::unlink(path, true))
    };
    let result = clean().map_err(BackupError::Os).and_then(|()| {
        let guard = vacuum(source, target, &raw, probes)?;
        check_copy(&raw, &guard, probes)?;
        publish(target, &raw, &packed, compress, level, &guard, probes)
    });
    clean().map_err(BackupError::Os).and(result)
}

/// `VACUUM INTO raw` of a read-only connection, watched by the space check.
fn vacuum(source: &Path, target: &Path, raw: &Path, probes: &Probes) -> Result<Guard, BackupError> {
    let src = open(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut guard = None;
    let result = (|| {
        let pragma = |sql| src.query_row::<i64, _, _>(sql, [], |r| r.get(0));
        let pages = pragma("PRAGMA page_count")? - pragma("PRAGMA freelist_count")?;
        let page_size = pragma("PRAGMA page_size")?;
        let space = BackupSpace::new(
            source,
            &parent(target),
            pages.max(0) * page_size,
            probes.clone(),
        )?;
        watch(&src, guard.insert(Arc::new(Mutex::new(space))))?;
        src.execute("VACUUM INTO ?1", [raw.to_string_lossy()])?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(raw, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    })();
    drop(src);
    space_error(result, guard.as_ref())?;
    // INFALLIBLE: the closure returned Ok only after inserting the guard.
    guard.ok_or(BackupError::QuickCheck)
}

/// `PRAGMA quick_check` and a new feed epoch on the copy.
fn check_copy(raw: &Path, guard: &Guard, probes: &Probes) -> Result<(), BackupError> {
    let copy = open(raw, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let result = (|| {
        lock(guard).check(0)?;
        watch(&copy, guard)?;
        if (probes.quick_check)(&copy)? != ["ok"] {
            return Err(BackupError::QuickCheck);
        }
        // Python's sqlite3 opens the transaction before the UPDATE; commit() ends it.
        let transaction = copy.unchecked_transaction()?;
        (probes.rotate)(&copy)?;
        Ok(transaction.commit()?)
    })();
    drop(copy);
    space_error(result, Some(guard))
}

/// The error of the built-in `open()` on `path`.
fn open_error(path: &Path) -> impl Fn(io::Error) -> BackupError + '_ {
    move |e| BackupError::Os(OsError::open(&e, path))
}

/// Compresses or syncs the copy and gives it its final name.
fn publish(
    target: &Path,
    raw: &Path,
    packed: &Path,
    compress: bool,
    level: i64,
    guard: &Guard,
    probes: &Probes,
) -> Result<(), BackupError> {
    if compress {
        let mut data = File::open(raw).map_err(open_error(raw))?;
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let handle = opts.open(packed).map_err(open_error(packed))?;
        gzip(&mut data, &handle, level, guard, probes)?;
        (probes.sync)(&handle)?;
        drop(handle);
        lock(guard).check(0)?;
        py_os::replace(packed, target)?;
    } else {
        // VACUUM INTO does not fsync the file it creates.
        let handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open(raw)
            .map_err(open_error(raw))?;
        (probes.sync)(&handle)?;
        drop(handle);
        py_os::replace(raw, target)?;
    }
    #[cfg(unix)]
    if let Ok(dir) = File::open(parent(target)) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// `gzip.GzipFile(filename="", mode="wb", compresslevel=level, mtime=0)` over `handle`: a
/// header without a name, raw deflate (compressed bytes may differ from CPython's, ADR-012),
/// then CRC-32 and size.
fn gzip(
    data: &mut File,
    mut out: &File,
    level: i64,
    guard: &Guard,
    probes: &Probes,
) -> Result<(), BackupError> {
    let deflate = match level {
        -1 => 6,
        0..=9 => u32::try_from(level).unwrap_or(6),
        _ => return Err(BackupError::Level(level)),
    };
    let xfl = u8::from(level == 9) * 2 + u8::from(level == 1) * 4;
    let io = |e: io::Error| BackupError::Os(OsError::bare(&e));
    out.write_all(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, xfl, 0xff])
        .map_err(io)?;
    let mut stream = CrcWriter::new(DeflateEncoder::new(out, Compression::new(deflate)));
    let mut block = Vec::with_capacity(CHUNK);
    loop {
        // file.read(CHUNK) of a buffered file: a full block, short only at the end.
        block.clear();
        (&mut *data)
            .take(CHUNK as u64)
            .read_to_end(&mut block)
            .map_err(io)?;
        if block.is_empty() {
            break;
        }
        lock(guard).poll()?;
        (probes.write)(&mut stream, &block)?;
    }
    let (sum, amount) = (stream.crc().sum(), stream.crc().amount());
    let mut out = stream.into_inner().finish().map_err(io)?;
    out.write_all(&sum.to_le_bytes()).map_err(io)?;
    out.write_all(&amount.to_le_bytes()).map_err(io)
}

/// `Path(directory).glob(pattern)` (one segment).
fn glob(directory: &Path, pattern: &str) -> Result<Vec<PathBuf>, BackupError> {
    py_glob::glob(directory, pattern).map_err(BackupError::Pattern)
}

/// `auto_copies` (`backup.py:137`): the automatic copies (`.db` and `.db.gz`) of `prefix`,
/// oldest first (the UTC stamp in the name). `prefix` is one path segment (the database names
/// of the settings); a prefix with a separator is outside the port (`py_glob::GlobError`).
pub fn auto_copies(directory: &Path, prefix: &str) -> Result<Vec<PathBuf>, BackupError> {
    let mut copies = Vec::new();
    for suffix in AUTO_SUFFIXES {
        copies.extend(glob(directory, &format!("{prefix}-auto-*{suffix}"))?);
    }
    copies.sort_by_key(|path| name(path));
    Ok(copies)
}

/// The settings `BackupService` reads (`POWER_BACKUP_*`).
#[derive(Clone, Debug)]
pub struct BackupSettings {
    pub backup_dir: PathBuf,
    pub backup_interval_hours: f64,
    pub backup_keep: i64,
    pub backup_compress: bool,
    /// `getattr(settings, "backup_gzip_level", GZIP_LEVEL)`.
    pub backup_gzip_level: Option<i64>,
}

/// `BackupService` (`backup.py:143`): every `POWER_BACKUP_INTERVAL_HOURS` copies the databases
/// and keeps the last `POWER_BACKUP_KEEP` copies.
pub struct BackupService {
    pub settings: BackupSettings,
    /// Prefix -> database path, in the settings' order.
    pub databases: IndexMap<String, String>,
    pub directory: PathBuf,
    pub probes: Probes,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// `last_error`: the text of the last failed round, `None` after a good one.
    pub last_error: Mutex<Option<String>>,
}

impl BackupService {
    /// `BackupService(settings, databases)`; `Probes::default()` for the original's seams.
    pub fn new(
        settings: BackupSettings,
        databases: IndexMap<String, String>,
        probes: Probes,
    ) -> Self {
        let directory = settings.backup_dir.clone();
        Self {
            settings,
            databases,
            directory,
            probes,
            task: Mutex::default(),
            last_error: Mutex::default(),
        }
    }

    /// `due`: no copy yet, or the newest is at least the interval old.
    pub fn due(&self, prefix: &str, now: Option<f64>) -> Result<bool, BackupError> {
        let copies = auto_copies(&self.directory, prefix)?;
        let Some(newest) = copies.last() else {
            return Ok(true);
        };
        let modified = newest
            .metadata()
            .and_then(|m| m.modified())
            .map_err(|e| OsError::io(&e, newest))?;
        let age = now.unwrap_or_else(|| (self.probes.now)()) - seconds(modified);
        Ok(age >= self.settings.backup_interval_hours * 3600.0)
    }

    /// `backup_due`: copies the databases that are due; returns the files it made.
    pub fn backup_due(&self) -> Result<Vec<PathBuf>, BackupError> {
        let mut created = Vec::new();
        for (prefix, path) in &self.databases {
            let source = Path::new(path);
            if path == ":memory:" || !source.is_file() || !self.due(prefix, None)? {
                continue;
            }
            py_os::make_dirs(&self.directory)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(
                    &self.directory,
                    std::fs::Permissions::from_mode(0o700),
                );
            }
            // Temporaries of a copy interrupted when the process died.
            for stale in glob(&self.directory, &format!(".{prefix}-auto-*.tmp*"))? {
                py_os::unlink(&stale, true)?;
            }
            let stamp = utc_stamp((self.probes.now)())
                .ok_or_else(|| OsError::errno(22, "Invalid argument", None))?;
            let compress = self.settings.backup_compress;
            let suffix = if compress { ".db.gz" } else { ".db" };
            let target = self
                .directory
                .join(format!("{prefix}-auto-{stamp}{suffix}"));
            let level = self.settings.backup_gzip_level.unwrap_or(GZIP_LEVEL);
            backup_sqlite(source, &target, compress, level, &self.probes)?;
            created.push(target.clone());
            let copies = auto_copies(&self.directory, prefix)?;
            for old in &copies[..drop_count(copies.len(), self.settings.backup_keep)] {
                py_os::unlink(old, true)?;
            }
            log::info!("Резервна копія {prefix}: {}", name(&target));
        }
        Ok(created)
    }

    /// `start`: the background loop, when the interval is positive and no loop runs.
    pub fn start(self: &Arc<Self>) {
        let mut task = self.task.lock().unwrap_or_else(PoisonError::into_inner);
        if self.settings.backup_interval_hours > 0.0
            && task.as_ref().is_none_or(|t| t.is_finished())
        {
            let service = Arc::clone(self);
            *task = Some(tokio::spawn(service.run()));
        }
    }

    /// `stop`: cancels the loop and waits for it.
    pub async fn stop(&self) {
        let task = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }

    async fn run(self: Arc<Self>) {
        loop {
            let service = Arc::clone(&self);
            let error = match self.probes.blocking.run(move || service.backup_due()).await {
                Ok(Ok(_)) => None,
                Ok(Err(e)) => Some(e.to_string()),
                Err(e) => Some(e.to_string()),
            };
            if let Some(text) = &error {
                log::error!("Резервна копія не вдалася: {text}");
            }
            *self
                .last_error
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = error;
            tokio::time::sleep(std::time::Duration::from_secs_f64(CHECK_INTERVAL)).await;
        }
    }
}

/// How many of `len` copies `copies[:-keep]` removes (a Python slice of an int `keep`).
pub fn drop_count(len: usize, keep: i64) -> usize {
    let size = usize::try_from(keep.unsigned_abs()).unwrap_or(usize::MAX);
    match keep {
        0 => 0,
        1.. => len.saturating_sub(size),
        _ => len.min(size),
    }
}

/// `datetime.fromtimestamp(t, timezone.utc).strftime("%Y%m%dT%H%M%SZ")` (microseconds rounded
/// half to even); `None` where CPython raises `OSError`/`ValueError`.
pub fn utc_stamp(t: f64) -> Option<String> {
    let mut secs = t.floor();
    if ((t - secs) * 1e6).round_ties_even() >= 1e6 {
        secs += 1.0;
    }
    // Windows' C runtime takes -43200..=32536850399; elsewhere datetime's years 1..=9999.
    let windows = (-43_200.0..=32_536_850_399.0).contains(&secs);
    let stamp = jiff::Timestamp::from_second(secs as i64).ok()?;
    let year = stamp.to_zoned(jiff::tz::TimeZone::UTC).year();
    let ok = if cfg!(windows) {
        windows
    } else {
        (1..=9999).contains(&year)
    };
    ok.then(|| stamp.strftime("%Y%m%dT%H%M%SZ").to_string())
}
