//! Manual group overrides (GLOSSARY: manual group override, `GroupOverride`): a group an
//! administrator pins for one exact Kyiv DTEK address, kept apart from supplier observations,
//! as `app/manual_group_override.py` defines it.
//!
//! * [`validate_request`]: the request check and the group's normal form (`GPV45.1`).
//! * [`cached_manual_group`]: the stored hint and its provenance, read without side effects.
//! * [`apply_override`]: under `BEGIN IMMEDIATE`, skip when a confirmed group is saved, else back
//!   the database up online and write the hint ([`Probes`] are the seams the tests replace).
//!
//! Errors are `py_value::PyError` with the original's exception class and text.

use address_state_codec_rs::port::api as codec;
use indexmap::IndexMap;
use py_datetime::{Aware, Naive};
use py_os::OsError;
use py_value::{PyError, PyValue};
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, OpenFlags, backup};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

pub const KEY_COLUMNS: &str = "source_id=? AND settlement=? AND street=? AND building=?";
pub const MANUAL_SOURCE_URL: &str = "https://power-api.example.invalid/";
pub const MANUAL_OVERRIDE_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS address_group_overrides (
    source_id TEXT NOT NULL, settlement TEXT NOT NULL, street TEXT NOT NULL,
    building TEXT NOT NULL, group_code TEXT NOT NULL,
    created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
    PRIMARY KEY (source_id,settlement,street,building)
)";
/// The provenance name of a manual hint.
pub const SOURCE_NAME: &str = "Група, задана адміністратором";
/// `_backup`'s `timeout_seconds`.
pub const BACKUP_TIMEOUT: f64 = 120.0;
const TABLE: &str = "address_group_overrides";
const INSERT: &str = "INSERT INTO address_group_overrides
            (source_id,settlement,street,building,group_code,created_at,updated_at) VALUES(?,?,?,?,?,?,?)
            ON CONFLICT(source_id,settlement,street,building) DO UPDATE SET
                group_code=excluded.group_code,updated_at=excluded.updated_at";
const SNAPSHOT: &str = "SELECT state_json FROM address_snapshots WHERE source_id=? AND subscription_id=? ORDER BY id DESC LIMIT 1";
const MISSING: &str =
    "The exact address must already exist; no subscription or watch will be created.";
const OUTSIDE: &str =
    "Backups must stay in a dedicated directory under this application's data directory.";
const SHAPE: &str =
    "Request requires exactly source_id, settlement, street, building and group strings.";
const NAMES: [&str; 5] = ["source_id", "settlement", "street", "building", "group"];
/// Characters with `str.isdigit()` that are not `str.isdecimal()` (CPython 3.13, Unicode 15.1).
#[rustfmt::skip]
const DIGITS: [(u32, u32); 20] = [(0xb2, 0xb3), (0xb9, 0xb9), (0x1369, 0x1371), (0x19da, 0x19da), (0x2070, 0x2070), (0x2074, 0x2079), (0x2080, 0x2089), (0x2460, 0x2468), (0x2474, 0x247c), (0x2488, 0x2490), (0x24ea, 0x24ea), (0x24f5, 0x24fd), (0x24ff, 0x24ff), (0x2776, 0x277e), (0x2780, 0x2788), (0x278a, 0x2792), (0x10a40, 0x10a43), (0x10e60, 0x10e68), (0x11052, 0x1105a), (0x1f100, 0x1f10a)];
/// The Windows errors at which `realpath(strict=False)` stops resolving (`ntpath`).
const UNRESOLVED: [i32; 16] = [
    1, 2, 3, 5, 21, 32, 50, 53, 65, 67, 87, 123, 161, 1005, 1920, 1921,
];

/// An exact address: source id, settlement, street, building (GLOSSARY: `Settlement`,
/// `Street`, `Building`).
pub type Key = [String; 4];
type Row = Vec<Value>;

fn value_error(text: &str) -> PyError {
    PyError::new("ValueError", text)
}

fn refuse<T>(text: &str) -> Result<T, PyError> {
    Err(value_error(text))
}

fn os(error: OsError) -> PyError {
    PyError::new(error.class, error.to_string())
}

fn sql(error: rusqlite::Error) -> PyError {
    py_sqlite::error(&error)
}

/// `str.isdigit()` of one character.
pub fn is_digit(c: char) -> bool {
    py_text::is_decimal(c) || DIGITS.iter().any(|&(a, b)| (a..=b).contains(&u32::from(c)))
}

/// `GROUP_PATTERN.fullmatch(text)`: `GPV[1-9][0-9]*\.[1-9][0-9]*`.
pub fn is_group(text: &str) -> bool {
    let number = |part: &str| {
        part.starts_with(|c| matches!(c, '1'..='9')) && part.bytes().all(|b| b.is_ascii_digit())
    };
    let parts = text
        .strip_prefix("GPV")
        .and_then(|rest| rest.split_once('.'));
    parts.is_some_and(|(queue, sub)| number(queue) && number(sub))
}

/// `validate_request` (`manual_group_override.py:58`): the exact address and the group in its
/// normal form, or the original's `ValueError`.
pub fn validate_request(request: &PyValue) -> Result<(Key, String), PyError> {
    let field = |name| match request {
        PyValue::Dict(fields) if fields.len() == NAMES.len() => match fields.get(name) {
            Some(PyValue::Str(text)) => Some(text.as_str()),
            _ => None,
        },
        _ => None,
    };
    let [
        Some(src),
        Some(town),
        Some(street),
        Some(house),
        Some(group),
    ] = NAMES.map(field)
    else {
        return refuse(SHAPE);
    };
    if src != "dtek-kyiv" || !["", "Київ", "м. Київ", "м.Київ"].contains(&town) {
        return refuse("Only exact Kyiv DTEK address hints are currently supported.");
    }
    for (value, maximum) in [(street, 256), (house, 64)] {
        let control = value.chars().any(|c| c < ' ' || c == char::from(0x7f));
        let long = value.chars().count() > maximum;
        if value.is_empty() || value != py_text::strip(value) || long || control {
            return refuse("Address fields must be exact, bounded provider identifiers.");
        }
    }
    if ["-", "—", "–", "?", "0"].contains(&house) || !house.chars().any(is_digit) {
        return refuse("An exact house number is required.");
    }
    // `.upper()`: no character outside ASCII upper-cases into the pattern's letters, digits
    // or dot (checked over every code point in CPython 3.13), so ASCII upper-casing decides.
    let group = py_text::strip(group).to_ascii_uppercase();
    let group = format!(
        "{}{group}",
        if group.starts_with("GPV") { "" } else { "GPV" }
    );
    if group.len() > 32 || !is_group(&group) {
        return refuse("Group must look like 45.1 or GPV45.1.");
    }
    Ok(([src, town, street, house].map(String::from), group))
}

/// `conn.execute(sql, params).fetchone()`: the first row (TEXT that is not UTF-8 is
/// `OperationalError`, as CPython builds the row) after stepping to the next one.
fn fetchone(conn: &Connection, query: &str, params: &[Value]) -> Result<Option<Row>, PyError> {
    let mut stmt = conn.prepare(query).map_err(sql)?;
    let names: Vec<String> = stmt.column_names().into_iter().map(String::from).collect();
    let params = rusqlite::params_from_iter(params);
    let mut rows = stmt.query(params).map_err(sql)?;
    let Some(row) = rows.next().map_err(sql)? else {
        return Ok(None);
    };
    let mut cells = Vec::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() {
        cells.push(match row.get_ref(i).map_err(sql)? {
            ValueRef::Text(raw) => match std::str::from_utf8(raw) {
                Ok(text) => Value::Text(text.to_string()),
                Err(_) => {
                    let text = String::from_utf8_lossy(raw);
                    let message =
                        format!("Could not decode to UTF-8 column '{name}' with text '{text}'");
                    return Err(PyError::new("OperationalError", message));
                }
            },
            other => py_sqlite::owned(other),
        });
    }
    rows.next().map_err(sql)?;
    Ok(Some(cells))
}

fn key_params(key: &Key) -> Vec<Value> {
    key.iter().map(|part| Value::Text(part.clone())).collect()
}

/// `_table`: whether a table of that name exists.
fn table(conn: &Connection, name: &str) -> Result<bool, PyError> {
    let query = "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?";
    Ok(fetchone(conn, query, &[Value::Text(name.into())])?.is_some())
}

/// `isoformat(timespec="seconds")` of a UTC time.
fn iso_seconds(utc: Naive) -> String {
    let (h, mi, s, _) = utc.time();
    format!("{}T{h:02}:{mi:02}:{s:02}+00:00", utc.date_iso())
}

fn naive(at: jiff::Timestamp) -> Naive {
    // INFALLIBLE: a jiff timestamp lies within years 1..=9999; the epoch stands in otherwise.
    Naive::from_unix_us(at.as_microsecond()).unwrap_or(Naive(0))
}

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    let items = items.into_iter().map(|(k, v)| (k.to_string(), v));
    PyValue::Dict(items.collect::<IndexMap<_, _>>())
}

fn text(value: &str) -> PyValue {
    PyValue::Str(value.to_string())
}

/// A manual hint as `cached_manual_group` returns it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupOverride {
    pub group: String,
    /// `updated_at` in UTC, `isoformat(timespec="seconds")`.
    pub checked_at: String,
}

impl GroupOverride {
    /// The original's dict: `{"group", "provenance": {kind, name, url, confirmed, checked_at,
    /// method}}`.
    pub fn to_py(&self) -> PyValue {
        let provenance = dict([
            ("kind", text("fallback")),
            ("name", text(SOURCE_NAME)),
            ("url", text(MANUAL_SOURCE_URL)),
            ("confirmed", PyValue::Bool(false)),
            ("checked_at", text(&self.checked_at)),
            ("method", text("manual")),
        ]);
        dict([("group", text(&self.group)), ("provenance", provenance)])
    }
}

/// `cached_manual_group` (`manual_group_override.py:35`): the hint stored for `key`, unless it
/// is missing, malformed or dated after `now` (the clock when `None`). Creates nothing.
pub fn cached_manual_group(
    conn: &Connection,
    key: &Key,
    now: Option<Aware>,
) -> Result<Option<GroupOverride>, PyError> {
    if !table(conn, TABLE)? {
        return Ok(None);
    }
    let query = format!("SELECT group_code,updated_at FROM {TABLE} WHERE {KEY_COLUMNS}");
    let Some(row) = fetchone(conn, &query, &key_params(key))? else {
        return Ok(None);
    };
    let (Value::Text(group), Value::Text(updated)) = (&row[0], &row[1]) else {
        return Ok(None);
    };
    let parsed = py_datetime::fromisoformat(&updated.replace('Z', "+00:00"));
    let Some((local, offset)) = parsed.filter(|_| is_group(group)) else {
        return Ok(None);
    };
    let offset = offset.unwrap_or(0);
    let current = now.map_or_else(|| naive(jiff::Timestamp::now()).0, |n| n.local.0 - n.offset);
    if local.0 - offset > current {
        return Ok(None);
    }
    // astimezone runs inside the original's try block (since 4c7447e): a time that cannot be
    // shown in UTC (year 1 with a positive offset) is ignored like any other malformed hint.
    let Some(utc) = local.checked_add(-offset) else {
        return Ok(None);
    };
    let checked_at = iso_seconds(utc);
    let group = group.clone();
    Ok(Some(GroupOverride { group, checked_at }))
}

/// `_primary_groups`: whether a saved canonical or personal state holds a group; the address
/// must exist in one of them.
fn primary_groups(conn: &Connection, key: &Key) -> Result<bool, PyError> {
    let params = key_params(key);
    let (mut states, mut exists) = (Vec::new(), false);
    if table(conn, "integration_addresses")? {
        let query = format!("SELECT state_json FROM integration_addresses WHERE {KEY_COLUMNS}");
        if let Some(row) = fetchone(conn, &query, &params)? {
            exists = true;
            states.extend(row.into_iter().filter(|cell| *cell != Value::Null));
        }
    }
    if table(conn, "address_subscriptions")? {
        let query = format!("SELECT id FROM address_subscriptions WHERE {KEY_COLUMNS}");
        if let Some(row) = fetchone(conn, &query, &params)? {
            exists = true;
            if table(conn, "address_snapshots")? {
                let id = row.into_iter().next().unwrap_or(Value::Null);
                if let Some(saved) = fetchone(conn, SNAPSHOT, &[params[0].clone(), id])? {
                    states.extend(saved);
                }
            }
        }
    }
    if !exists {
        return refuse(MISSING);
    }
    for raw in &states {
        let unsafe_facts = || value_error("Saved house facts cannot be safely interpreted.");
        let state = codec::state(ValueRef::from(raw).into())?;
        let Some(PyValue::Dict(state)) = &state else {
            return Err(unsafe_facts());
        };
        let lines = match state.get("lines") {
            None => &[][..],
            Some(PyValue::List(lines)) => lines,
            Some(_) => return Err(unsafe_facts()),
        };
        let confirmed = |line: &PyValue| match line {
            PyValue::Dict(line) => {
                matches!(line.get("group"), Some(PyValue::Str(g)) if !py_text::strip(g).is_empty())
            }
            _ => false,
        };
        if lines.iter().any(confirmed) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `os.path.realpath` as `Path.resolve(strict)` calls it: the absolute, normalized path with
/// links resolved; without `strict`, a part that cannot be resolved is kept as written.
pub fn resolve(path: &Path, strict: bool) -> Result<PathBuf, PyError> {
    let cwd = std::env::current_dir().map_err(|e| os(OsError::bare(&e)))?;
    let mut absolute = PathBuf::new();
    for part in cwd.join(path).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                absolute.pop();
            }
            other => absolute.push(other),
        }
    }
    let (mut at, mut tail) = (absolute.clone(), Vec::new());
    loop {
        match std::fs::canonicalize(&at) {
            Ok(found) => {
                let found = found.display().to_string();
                let found = match found.strip_prefix(r"\\?\UNC\") {
                    Some(share) => format!(r"\\{share}"),
                    None => found.trim_start_matches(r"\\?\").to_string(),
                };
                let tail = tail.iter().rev();
                return Ok(tail.fold(PathBuf::from(found), |p, name| p.join(name)));
            }
            Err(e) if strict => return Err(os(OsError::io(&e, &absolute))),
            Err(e) if cfg!(windows) && !UNRESOLVED.contains(&e.raw_os_error().unwrap_or(0)) => {
                return Err(os(OsError::io(&e, &at)));
            }
            Err(_) => match (at.parent(), at.file_name()) {
                (Some(parent), Some(name)) => {
                    tail.push(name.to_owned());
                    at = parent.to_path_buf();
                }
                _ => return Ok(absolute),
            },
        }
    }
}

/// `PurePath.__eq__`: case-insensitive (`str.lower()`) on Windows.
fn same(a: &Path, b: &Path) -> bool {
    let key = |p: &Path| p.display().to_string();
    match cfg!(windows) {
        true => py_case::lower(&key(a)) == py_case::lower(&key(b)),
        false => a == b,
    }
}

/// `Path.mkdir(parents=parents, exist_ok=True)`.
fn mkdir(path: &Path, parents: bool) -> Result<(), PyError> {
    let Err(e) = std::fs::create_dir(path) else {
        return Ok(());
    };
    let error = OsError::io(&e, path);
    let parent = path
        .parent()
        .filter(|p| parents && !p.as_os_str().is_empty());
    match parent {
        Some(parent) if error.class == "FileNotFoundError" => {
            mkdir(parent, true).and_then(|()| mkdir(path, false))
        }
        _ if error.class != "FileNotFoundError" && path.is_dir() => Ok(()),
        _ => Err(os(error)),
    }
}

/// The clock, the random name part and the monotonic clock of the original, which its tests
/// replace (`datetime.now`, `uuid4`, `time.monotonic`).
pub struct Probes {
    pub now: Box<dyn Fn() -> jiff::Timestamp>,
    /// `uuid4().hex`; the first 12 characters name the backup.
    pub token: Box<dyn Fn() -> String>,
    pub monotonic: Box<dyn Fn() -> f64>,
}

impl Default for Probes {
    fn default() -> Self {
        let start = std::time::Instant::now();
        let token = || {
            let mut raw = [0u8; 16];
            // A failing OS generator leaves zeros; O_EXCL still refuses a name in use.
            let _ = getrandom::fill(&mut raw);
            raw.iter().map(|b| format!("{b:02x}")).collect()
        };
        Self {
            now: Box::new(jiff::Timestamp::now),
            token: Box::new(token),
            monotonic: Box::new(move || start.elapsed().as_secs_f64()),
        }
    }
}

fn open(path: &Path, flags: OpenFlags) -> Result<Connection, PyError> {
    let conn =
        Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(sql)?;
    conn.busy_timeout(Duration::from_secs(30)).map_err(sql)?;
    // Python's sqlite3 leaves foreign keys off; the bundled SQLite turns them on (ADR-018).
    conn.execute_batch("PRAGMA foreign_keys=OFF").map_err(sql)?;
    Ok(conn)
}

/// The online copy of `_backup`: 256 pages a step, 50 ms sleeps while busy, the timeout checked
/// after every step, then `journal_mode=DELETE` and `quick_check`.
fn copy(database: &Path, destination: &Path, timeout: f64, probes: &Probes) -> Result<(), PyError> {
    let started = (probes.monotonic)();
    let source = open(database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut target = open(destination, OpenFlags::default())?;
    {
        let copying = backup::Backup::new(&source, &mut target).map_err(sql)?;
        loop {
            let step = copying.step(256);
            if (probes.monotonic)() - started > timeout {
                let message = "Online SQLite backup timed out; no override was written.";
                return Err(PyError::new("TimeoutError", message));
            }
            match step.map_err(sql)? {
                backup::StepResult::More => {}
                backup::StepResult::Busy | backup::StepResult::Locked => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => break,
            }
        }
    }
    target
        .execute_batch("PRAGMA journal_mode=DELETE")
        .map_err(sql)?;
    let mut check = target.prepare("PRAGMA quick_check").map_err(sql)?;
    let rows = check.query_map([], |row| row.get(0)).map_err(sql)?;
    match rows.collect::<Result<Row, _>>().map_err(sql)?[..] {
        [Value::Text(ref ok)] if ok == "ok" => Ok(()),
        _ => refuse("Backup integrity check failed; no override was written."),
    }
}

/// `_backup` (`manual_group_override.py:110`): an online copy of `database` in a new file of
/// `directory`, removed again on any failure; its path.
pub fn backup(
    database: &Path,
    dir: &Path,
    timeout: f64,
    probes: &Probes,
) -> Result<PathBuf, PyError> {
    mkdir(dir, true)?;
    let now = naive((probes.now)());
    let ((y, mo, d), (h, mi, s, _)) = (now.ymd(), now.time());
    let token: String = (probes.token)().chars().take(12).collect();
    let name = format!("before-group-override-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}-{token}.db");
    let destination = dir.join(name);
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let created = options.write(true).create_new(true).open(&destination);
    drop(created.map_err(|e| os(OsError::open(&e, &destination)))?);
    if let Err(error) = copy(database, &destination, timeout, probes) {
        py_os::unlink(&destination, true).map_err(os)?;
        return Err(error);
    }
    Ok(destination)
}

/// What `apply_override` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    SkippedConfirmedGroup,
    Unchanged { group: String },
    Applied { group: String, backup: PathBuf },
}

impl Outcome {
    /// The original's result dict.
    pub fn to_py(&self) -> PyValue {
        match self {
            Self::SkippedConfirmedGroup => dict([
                ("status", text("skipped_confirmed_group")),
                ("changed", PyValue::Bool(false)),
            ]),
            Self::Unchanged { group } => dict([
                ("status", text("unchanged")),
                ("changed", PyValue::Bool(false)),
                ("group", text(group)),
            ]),
            Self::Applied { group, backup } => dict([
                ("status", text("applied")),
                ("changed", PyValue::Bool(true)),
                ("group", text(group)),
                ("backup", text(&backup.display().to_string())),
                ("backup_method", text("sqlite_online_backup")),
                ("backup_quick_check", text("ok")),
            ]),
        }
    }
}

/// `apply_override` (`manual_group_override.py:135`) with the original `_backup`.
pub fn apply_override(
    database: &Path,
    backup_directory: &Path,
    request: &PyValue,
    probes: &Probes,
) -> Result<Outcome, PyError> {
    let copy = |db: &Path, dir: &Path| backup(db, dir, BACKUP_TIMEOUT, probes);
    apply_override_with(database, backup_directory, request, probes, &copy)
}

/// The step `apply_override` takes in place of `_backup` (the tests replace it).
pub type BackupStep<'a> = dyn Fn(&Path, &Path) -> Result<PathBuf, PyError> + 'a;

/// `apply_override` with `backup` in place of `_backup`: back up and set the hint only if no
/// confirmed group is saved, all under one `BEGIN IMMEDIATE`.
pub fn apply_override_with(
    database: &Path,
    backup_directory: &Path,
    request: &PyValue,
    probes: &Probes,
    backup: &BackupStep<'_>,
) -> Result<Outcome, PyError> {
    let (key, group) = validate_request(request)?;
    let database = resolve(database, true)?;
    if !database.is_file() {
        return refuse("Use an existing SQLite database file.");
    }
    let parent = database.parent().unwrap_or(&database);
    let name = parent.file_name().map(|n| n.to_string_lossy());
    let db = py_case::casefold(&name.unwrap_or_default()) == "db";
    let data = if db {
        parent.parent().unwrap_or(parent)
    } else {
        parent
    };
    let dir = resolve(backup_directory, false)?;
    if same(&dir, data) || !dir.ancestors().skip(1).any(|p| same(p, data)) {
        return refuse(OUTSIDE);
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_URI;
    let conn = open(&database, flags)?;
    let end = |verb: &str| match conn.is_autocommit() {
        true => Ok(()),
        false => conn.execute_batch(verb).map_err(sql),
    };
    let run = || -> Result<Outcome, PyError> {
        conn.execute_batch("BEGIN IMMEDIATE").map_err(sql)?;
        if primary_groups(&conn, &key)? {
            end("ROLLBACK")?;
            return Ok(Outcome::SkippedConfirmedGroup);
        }
        if table(&conn, TABLE)? {
            let query = format!("SELECT group_code FROM {TABLE} WHERE {KEY_COLUMNS}");
            let row = fetchone(&conn, &query, &key_params(&key))?;
            if row.is_some_and(|row| matches!(&row[0], Value::Text(g) if *g == group)) {
                end("ROLLBACK")?;
                return Ok(Outcome::Unchanged { group });
            }
        }
        let copied = backup(&database, &dir)?;
        let at = iso_seconds(naive((probes.now)()));
        conn.execute(MANUAL_OVERRIDE_SCHEMA, []).map_err(sql)?;
        let [source, settlement, street, building] = &key;
        let params = [source, settlement, street, building, &group, &at, &at];
        conn.execute(INSERT, params).map_err(sql)?;
        end("COMMIT")?;
        let backup = copied;
        Ok(Outcome::Applied { group, backup })
    };
    let outcome = run();
    if outcome.is_err() {
        end("ROLLBACK")?;
    }
    outcome
}
