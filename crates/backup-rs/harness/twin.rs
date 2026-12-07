//! Rust twin of record-env/backup_twin.py: the harness exports `auto_copies_in`,
//! `backup_sqlite_in` and `backup_due_in`. Each builds a temporary folder from plain data, runs
//! the port in it with the same seams the Python twin replaces, describes the folder and removes
//! it. Included from src/port.rs with `#[path]`: test scaffolding, outside gate's size count.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use feed_epoch_rs::port::api::sqlite_error_class;
use indexmap::IndexMap;
use py_args::PyArg;
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};

use py_os::{OsCode, OsError};

use super::api::{self, BackupError, BackupService, BackupSettings, Probes};

const LEFTOVERS: [&str; 5] = [
    ".vacuum.tmp",
    ".vacuum.tmp-journal",
    ".vacuum.tmp-wal",
    ".vacuum.tmp-shm",
    ".tmp",
];
const FAILS: [&str; 4] = ["check", "epoch", "sync", "compress"];
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";
const I53: f64 = 9_007_199_254_740_992.0;

type Out = Result<Value, String>;

fn fail(class: &str, text: &str) -> String {
    format!("{class}: harness: {text}")
}

fn list<'a>(value: &'a Value, key: &str) -> Result<&'a Vec<Value>, String> {
    value
        .as_array()
        .ok_or_else(|| fail("TypeError", &format!("{key} must be a list")))
}

fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value
        .as_str()
        .ok_or_else(|| fail("TypeError", &format!("{key} must be a str")))
}

fn int(value: &Value, key: &str) -> Result<i64, String> {
    match value {
        Value::Number(n) if !n.is_f64() => n.as_i64(),
        _ => None,
    }
    .ok_or_else(|| fail("TypeError", &format!("{key} must be an int")))
}

fn number(value: &Value, key: &str) -> Result<f64, String> {
    let error = || fail("TypeError", &format!("{key} must be a number"));
    match value {
        Value::Number(n) if n.is_f64() => n.as_f64().ok_or_else(error),
        Value::Number(n) => n
            .as_i64()
            .filter(|i| (*i as f64).abs() <= I53)
            .map(|i| i as f64)
            .ok_or_else(error),
        Value::Object(o) if o.len() == 1 => match (o.get("$num"), o.get("$float")) {
            (Some(Value::String(s)), _) => Ok(match s.as_str() {
                "NaN" => f64::NAN,
                "Infinity" => f64::INFINITY,
                "-Infinity" => f64::NEG_INFINITY,
                _ => -0.0,
            }),
            (_, Some(Value::String(s))) => s.parse().map_err(|_| error()),
            _ => Err(error()),
        },
        _ => Err(error()),
    }
}

/// `case.get(key, default)` of a dict the harness already checked.
fn get<'a>(case: &'a Map<String, Value>, key: &str, default: &'a Value) -> &'a Value {
    case.get(key).unwrap_or(default)
}

fn boolean(case: &Map<String, Value>, key: &str, default: bool) -> Result<bool, String> {
    match case.get(key) {
        None => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(fail("TypeError", &format!("{key} must be a bool"))),
    }
}

fn choice<'a>(
    case: &'a Map<String, Value>,
    key: &str,
    choices: &[&'a str],
) -> Result<&'a str, String> {
    match case.get(key) {
        None => Ok(choices[0]),
        Some(Value::String(s)) if choices.contains(&s.as_str()) => Ok(s),
        Some(_) => Err(fail(
            "ValueError",
            &format!("{key} is not one of the choices"),
        )),
    }
}

fn dict<'a>(case: &'a Value, allowed: &[&str]) -> Result<&'a Map<String, Value>, String> {
    match PyArg::of(case) {
        PyArg::Dict(map) if map.keys().all(|k| allowed.contains(&k.as_str())) => Ok(map),
        PyArg::Dict(_) | PyArg::Pairs(_) => Err(fail("ValueError", "unknown key")),
        _ => Err(fail("TypeError", "case must be a dict")),
    }
}

/// `_segment`: one plain file name (no separator, drive, reserved character or device name).
fn segment<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    let value = string(value, key)?;
    let supers = ['\u{b9}', '\u{b2}', '\u{b3}'];
    let stem: String = value
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .chars()
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let device = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || (stem.chars().count() == 4
            && ["COM", "LPT"].iter().any(|p| stem.starts_with(p))
            && stem
                .chars()
                .last()
                .is_some_and(|c| c.is_ascii_digit() || supers.contains(&c)));
    let bad = ["", ".", ".."].contains(&value)
        || value
            .chars()
            .any(|c| "/:*?\"<>|\\".contains(c) || (c as u32) < 32)
        || device
        || value.ends_with(['.', ' ']);
    if bad {
        Err(fail(
            "ValueError",
            &format!("{key} must be one plain path segment"),
        ))
    } else {
        Ok(value)
    }
}

/// A fresh folder in the temporary directory (`tempfile.mkdtemp`).
fn folder(prefix: &str) -> Result<PathBuf, String> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir();
    for _ in 0..100 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let name = format!(
            "{prefix}{}-{}-{nanos}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        );
        let path = base.join(name);
        if fs::create_dir(&path).is_ok() {
            return Ok(path);
        }
    }
    Err("OSError: harness: no temporary folder".into())
}

fn scrub(text: &str, folder: &Path) -> String {
    let base = folder.display().to_string();
    text.replace(&base.replace('\\', "\\\\"), "<tmp>")
        .replace(&base, "<tmp>")
}

/// `_error`: `[class, text]`, the Windows message of an `OSError` masked.
fn error_pair(e: &BackupError, folder: &Path) -> (String, String) {
    let text = match e {
        BackupError::Os(
            os @ OsError {
                code: OsCode::WinError(n),
                ..
            },
        ) => {
            let mut text = format!("[WinError {n}] <os text>");
            if let Some(name) = &os.filename {
                text += &format!(": {}", py_text::repr(name));
            }
            if let Some(name) = &os.filename2 {
                text += &format!(" -> {}", py_text::repr(name));
            }
            text
        }
        other => other.to_string(),
    };
    (e.class().to_string(), scrub(&text, folder))
}

fn os(e: std::io::Error, path: &Path) -> BackupError {
    BackupError::Os(OsError::io(&e, path))
}

fn write(path: &Path, data: &[u8]) -> Result<(), BackupError> {
    fs::write(path, data).map_err(|e| BackupError::Os(OsError::open(&e, path)))
}

/// `os.utime(path, (t, t))`.
fn utime(path: &Path, t: f64) -> Result<(), BackupError> {
    let time = if t >= 0.0 {
        UNIX_EPOCH + Duration::from_secs_f64(t)
    } else {
        UNIX_EPOCH - Duration::from_secs_f64(-t)
    };
    let file = fs::File::options()
        .write(true)
        .open(path)
        .map_err(|e| os(e, path))?;
    file.set_modified(time).map_err(|e| os(e, path))
}

fn sql_error(e: rusqlite::Error) -> String {
    format!("{}: {}", sqlite_error_class(&e), BackupError::Sqlite(e))
}

fn epoch(conn: &Connection) -> Result<Option<Sql>, String> {
    match conn.query_row(
        "SELECT value FROM integration_meta WHERE name='feed_epoch'",
        [],
        |r| r.get::<_, Sql>(0),
    ) {
        Ok(value) => Ok(Some(value)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) if sqlite_error_class(&e) == "OperationalError" => Ok(None),
        Err(e) => Err(sql_error(e)),
    }
}

fn cell(value: Sql) -> Value {
    match value {
        Sql::Null => Value::Null,
        Sql::Integer(i) => json!(i),
        Sql::Real(x) => json!(x),
        Sql::Text(s) => json!(s),
        Sql::Blob(b) => json!([
            "blob",
            b.iter().map(|x| format!("{x:02x}")).collect::<String>()
        ]),
    }
}

fn rows(conn: &Connection, sql: &str) -> Result<Vec<Vec<Value>>, String> {
    let mut statement = conn.prepare(sql).map_err(sql_error)?;
    let columns = statement.column_count();
    let rows = statement
        .query_map([], |row| {
            (0..columns)
                .map(|i| row.get::<_, Sql>(i).map(cell))
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(sql_error)?;
    rows.collect::<Result<_, _>>().map_err(sql_error)
}

/// `_dump`: schema, rows of every table (without the feed epoch), epoch, free pages, check.
fn dump(path: &Path, live: &Option<Sql>) -> Result<Value, String> {
    let conn =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(sql_error)?;
    let schema = rows(
        &conn,
        "SELECT type,name,tbl_name,sql FROM sqlite_master ORDER BY type,name",
    )?;
    let mut tables = Map::new();
    for name in rows(
        &conn,
        "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name",
    )? {
        let name = name[0].as_str().unwrap_or("").to_string();
        let columns = rows(&conn, &format!("PRAGMA table_info(\"{name}\")"))?.len();
        let order = (1..=columns)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let filter = if name == "integration_meta" {
            " WHERE name<>'feed_epoch'"
        } else {
            ""
        };
        tables.insert(
            name.clone(),
            json!(rows(
                &conn,
                &format!("SELECT * FROM \"{name}\"{filter} ORDER BY {order}")
            )?),
        );
    }
    let epoch = match epoch(&conn)? {
        None => "none",
        Some(value) if Some(&value) == live.as_ref() => "same",
        Some(_) => "new",
    };
    let freelist = rows(&conn, "PRAGMA freelist_count")?;
    let check: Vec<Value> = rows(&conn, "PRAGMA quick_check")?
        .into_iter()
        .map(|r| r[0].clone())
        .collect();
    Ok(
        json!({"schema": schema, "tables": tables, "epoch": epoch, "freelist": freelist[0][0], "quick_check": check}),
    )
}

fn describe(target: &Path, folder: &Path, live: &Option<Sql>) -> Result<Value, String> {
    let data = fs::read(target).map_err(|e| e.to_string())?;
    if data.starts_with(&[0x1f, 0x8b]) {
        let mut unpacked = Vec::new();
        flate2::read::MultiGzDecoder::new(&data[..])
            .read_to_end(&mut unpacked)
            .map_err(|e| e.to_string())?;
        let path = folder.join("unpacked.db");
        fs::write(&path, unpacked).map_err(|e| e.to_string())?;
        let head: String = data[..10.min(data.len())]
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect();
        return Ok(json!({"gzip": head, "db": dump(&path, live)?}));
    }
    if data.starts_with(SQLITE_HEADER) {
        return Ok(json!({"gzip": null, "db": dump(target, live)?}));
    }
    Ok(json!({"bytes": data.iter().map(|&b| char::from(b)).collect::<String>()}))
}

fn kind(path: &Path) -> &'static str {
    if path.is_dir() {
        return "dir";
    }
    let data = fs::read(path).unwrap_or_default();
    if data.starts_with(&[0x1f, 0x8b]) {
        "gz"
    } else if data.starts_with(SQLITE_HEADER) {
        "db"
    } else {
        "other"
    }
}

fn names(directory: &Path) -> Option<Vec<String>> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    Some(names)
}

fn listing(directory: &Path) -> Value {
    if !directory.is_dir() {
        return Value::Null;
    }
    json!(
        names(directory)
            .unwrap_or_default()
            .iter()
            .map(|n| json!([n, kind(&directory.join(n))]))
            .collect::<Vec<_>>()
    )
}

/// Removes the folder however the case ended (`shutil.rmtree(..., ignore_errors=True)`).
fn in_folder(prefix: &str, run: impl FnOnce(&Path) -> Out) -> Out {
    let folder = folder(prefix)?;
    let result = run(&folder);
    let _ = fs::remove_dir_all(&folder);
    result
}

/// Harness export `auto_copies_in(names, prefix)`.
pub fn auto_copies_in(names: &Value, prefix: &Value) -> Out {
    let names = list(names, "names")?;
    for name in names {
        segment(name, "name")?;
    }
    let prefix = string(prefix, "prefix")?;
    if prefix.contains(['/', '\\']) {
        return Err(fail("ValueError", "prefix must not hold a separator"));
    }
    in_folder("backup-twin-", |folder| {
        let run = || -> Result<Vec<PathBuf>, BackupError> {
            for name in names {
                write(&folder.join(name.as_str().unwrap_or("")), b"")?;
            }
            api::auto_copies(folder, prefix)
        };
        match run() {
            Ok(paths) => Ok(json!(
                paths
                    .iter()
                    .map(|p| p.file_name().unwrap_or_default().to_string_lossy())
                    .collect::<Vec<_>>()
            )),
            Err(e) => {
                let (class, text) = error_pair(&e, folder);
                Err(format!("{class}: {text}"))
            }
        }
    })
}

fn injected() -> BackupError {
    BackupError::Os(OsError::plain("injected failure"))
}

/// Harness export `backup_sqlite_in(case)`.
pub fn backup_sqlite_in(case: &Value) -> Out {
    let allowed = [
        "sql",
        "wal",
        "source",
        "target",
        "target_dir",
        "compress",
        "level",
        "leftovers",
        "existing_target",
        "low_on_probe",
        "fast_clock",
        "fail",
    ];
    let case = dict(case, &allowed)?;
    let empty = json!([]);
    let sql = list(get(case, "sql", &empty), "sql")?
        .iter()
        .map(|s| string(s, "sql"))
        .collect::<Result<Vec<_>, _>>()?;
    let wal = boolean(case, "wal", false)?;
    let source_kind = choice(case, "source", &["file", "missing"])?;
    let compress = boolean(case, "compress", false)?;
    let default_name = json!(format!(
        "dtek-auto-20261105T000000Z.db{}",
        if compress { ".gz" } else { "" }
    ));
    let name = segment(get(case, "target", &default_name), "target")?;
    let target_dir = choice(case, "target_dir", &["present", "missing"])?;
    let level = case
        .get("level")
        .map(|l| int(l, "level"))
        .transpose()?
        .unwrap_or(api::GZIP_LEVEL);
    let leftovers = list(get(case, "leftovers", &empty), "leftovers")?;
    let leftovers = leftovers
        .iter()
        .map(|s| {
            s.as_str()
                .filter(|s| LEFTOVERS.contains(s))
                .ok_or_else(|| fail("ValueError", "leftovers is not one of the choices"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let existing = boolean(case, "existing_target", false)?;
    let low = match case.get("low_on_probe") {
        None | Some(Value::Null) => None,
        Some(v) => Some(int(v, "low_on_probe")?),
    };
    let fast = boolean(case, "fast_clock", false)?;
    let failure = match case.get("fail") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if FAILS.contains(&s.as_str()) => Some(s.as_str()),
        Some(_) => return Err(fail("ValueError", "fail is not one of the choices")),
    };
    in_folder("backup-twin-", |folder| {
        let os_text = |e: std::io::Error| e.to_string();
        fs::create_dir(folder.join("db")).map_err(os_text)?;
        let source = folder.join("db").join(if source_kind == "file" {
            "source.db"
        } else {
            "missing.db"
        });
        let mut writer = None;
        let mut live = None;
        if source_kind == "file" {
            let conn = Connection::open(&source).map_err(sql_error)?;
            if wal {
                conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))
                    .map_err(sql_error)?;
            }
            conn.execute_batch(&sql.join(";\n")).map_err(sql_error)?;
            live = epoch(&conn)?;
            if wal {
                writer = Some(conn);
            }
        }
        let copies = folder.join("copies");
        if target_dir == "present" {
            fs::create_dir(&copies).map_err(os_text)?;
            for suffix in &leftovers {
                fs::write(
                    copies.join(format!(".{name}{suffix}")),
                    b"left by a crashed copy",
                )
                .map_err(os_text)?;
            }
            if existing {
                fs::write(copies.join(name), b"previous backup").map_err(os_text)?;
            }
        }
        let target = copies.join(name);
        let probes = twin_probes(low, fast, failure);
        let error = api::backup_sqlite(&source, &target, compress, level, &probes).err();
        drop(writer);
        let error = error.map(|e| {
            let (class, text) = error_pair(&e, folder);
            json!([class, text])
        });
        let files = if copies.is_dir() {
            json!(names(&copies))
        } else {
            Value::Null
        };
        let copy = if target.is_file() {
            describe(&target, folder, &live)?
        } else {
            Value::Null
        };
        Ok(json!({"error": error, "files": files, "copy": copy}))
    })
}

fn twin_probes(low: Option<i64>, fast: bool, failure: Option<&str>) -> Probes {
    let mut probes = Probes::default();
    let count = Arc::new(AtomicU64::new(0));
    probes.free_bytes = Arc::new(move |_| {
        let n = count.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(if low.is_some_and(|low| i128::from(n) >= i128::from(low)) {
            1
        } else {
            1_000_000_000_000
        })
    });
    if fast {
        let ticks = Arc::new(Mutex::new(0.0_f64));
        probes.monotonic = Arc::new(move || {
            let mut t = ticks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *t += 10.0;
            *t
        });
    } else {
        let start = Instant::now();
        probes.monotonic = Arc::new(move || start.elapsed().as_secs_f64());
    }
    match failure {
        Some("check") => {
            probes.quick_check = Arc::new(|_| Ok(vec!["*** in database main ***".to_string()]))
        }
        Some("epoch") => probes.rotate = Arc::new(|_| Err(injected())),
        Some("sync") => probes.sync = Arc::new(|_| Err(injected())),
        Some("compress") => probes.write = Arc::new(|_, _| Err(injected())),
        _ => {}
    }
    probes
}

enum Step {
    Run,
    Advance(f64),
    Age(String, f64, String),
    Due(String),
}

fn step(value: &Value) -> Result<Step, String> {
    let unknown = || fail("ValueError", "unknown step");
    let items = value
        .as_array()
        .filter(|s| !s.is_empty())
        .ok_or_else(unknown)?;
    let n = items.len();
    match items[0].as_str() {
        Some("run") if n == 1 => Ok(Step::Run),
        Some("run") => Err(fail("ValueError", "run takes no arguments")),
        Some("advance") if n == 2 => Ok(Step::Advance(number(&items[1], "hours")?)),
        Some("advance") => Err(fail("ValueError", "advance takes hours")),
        Some("age") if n == 4 => Ok(Step::Age(
            segment(&items[1], "prefix")?.to_string(),
            number(&items[2], "hours")?,
            segment(&items[3], "name")?.to_string(),
        )),
        Some("age") => Err(fail("ValueError", "age takes prefix, hours and a new name")),
        Some("due") if n == 2 => Ok(Step::Due(segment(&items[1], "prefix")?.to_string())),
        Some("due") => Err(fail("ValueError", "due takes a prefix")),
        _ => Err(unknown()),
    }
}

/// Harness export `backup_due_in(case)`.
pub fn backup_due_in(case: &Value) -> Out {
    let allowed = [
        "now",
        "interval_hours",
        "keep",
        "compress",
        "gzip_level",
        "databases",
        "files",
        "backup_dir",
        "steps",
    ];
    let case = dict(case, &allowed)?;
    let start = number(get(case, "now", &json!(1_793_836_800)), "now")?;
    if !(0.0..32_536_850_399.0).contains(&start) {
        return Err(fail("ValueError", "now is out of range"));
    }
    let interval = number(get(case, "interval_hours", &json!(24)), "interval_hours")?;
    let keep = int(get(case, "keep", &json!(14)), "keep")?;
    let compress = boolean(case, "compress", true)?;
    let gzip_level = case
        .get("gzip_level")
        .map(|l| int(l, "gzip_level"))
        .transpose()?;
    let empty = json!([]);
    let mut databases = Vec::new();
    for item in list(get(case, "databases", &empty), "databases")? {
        let pair = item
            .as_array()
            .filter(|p| p.len() == 2)
            .ok_or_else(|| fail("TypeError", "databases holds [prefix, kind] pairs"))?;
        let prefix = segment(&pair[0], "prefix")?;
        let kind = pair[1]
            .as_str()
            .filter(|k| ["db", "missing", "memory", "dir", "notdb"].contains(k))
            .ok_or_else(|| fail("ValueError", "kind is not one of the choices"))?;
        databases.push((prefix, kind));
    }
    let mut files = Vec::new();
    for item in list(get(case, "files", &empty), "files")? {
        let pair = item
            .as_array()
            .filter(|p| p.len() == 2)
            .ok_or_else(|| fail("TypeError", "files holds [name, age_hours] pairs"))?;
        files.push((segment(&pair[0], "name")?, number(&pair[1], "age_hours")?));
    }
    let backup_dir = choice(case, "backup_dir", &["present", "missing", "file"])?;
    let default_steps = json!([["run"]]);
    let steps = list(get(case, "steps", &default_steps), "steps")?
        .iter()
        .map(step)
        .collect::<Result<Vec<_>, _>>()?;
    in_folder("backup-twin-", |folder| {
        let text = |e: std::io::Error| e.to_string();
        fs::create_dir(folder.join("db")).map_err(text)?;
        let mut paths = IndexMap::new();
        for (index, (prefix, kind)) in databases.iter().enumerate() {
            let path = folder.join("db").join(format!("{index}.db"));
            match *kind {
                "db" => {
                    let conn = Connection::open(&path).map_err(sql_error)?;
                    conn.execute_batch("CREATE TABLE t(v TEXT)")
                        .map_err(sql_error)?;
                    conn.execute("INSERT INTO t VALUES(?1)", [prefix])
                        .map_err(sql_error)?;
                }
                "notdb" => fs::write(&path, b"not a database ".repeat(100)).map_err(text)?,
                "dir" => fs::create_dir(&path).map_err(text)?,
                _ => {}
            }
            let value = if *kind == "memory" {
                ":memory:".to_string()
            } else {
                path.display().to_string()
            };
            paths.insert(prefix.to_string(), value);
        }
        let directory = folder.join("backups");
        match backup_dir {
            "present" => {
                fs::create_dir(&directory).map_err(text)?;
                for (name, age) in &files {
                    let path = directory.join(name);
                    fs::write(&path, b"older copy").map_err(text)?;
                    utime(&path, start - age * 3600.0).map_err(|e| e.to_string())?;
                }
            }
            "file" => fs::write(&directory, b"not a directory").map_err(text)?,
            _ => {}
        }
        let now = Arc::new(Mutex::new(start));
        let clock = Arc::clone(&now);
        let probes = Probes {
            now: Arc::new(move || {
                *clock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            }),
            ..Probes::default()
        };
        let settings = BackupSettings {
            backup_dir: directory.clone(),
            backup_interval_hours: interval,
            backup_keep: keep,
            backup_compress: compress,
            backup_gzip_level: gzip_level,
        };
        let service = BackupService::new(settings, paths, probes);
        let current = || {
            *now.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        let mut observed = Vec::new();
        for step in &steps {
            let result = match step {
                Step::Run => service.backup_due().and_then(|created| {
                    for path in &created {
                        utime(path, current())?;
                    }
                    let names: Vec<String> = created
                        .iter()
                        .map(|p| {
                            p.file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned()
                        })
                        .collect();
                    Ok(json!({"created": names, "files": listing(&directory)}))
                }),
                Step::Advance(hours) => {
                    *now.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) += hours * 3600.0;
                    Ok(Value::Null)
                }
                Step::Age(prefix, hours, name) => match api::auto_copies(&directory, prefix) {
                    Ok(copies) => match copies.last() {
                        None => {
                            observed.push(json!({"error": ["IndexError", "list index out of range"], "files": listing(&directory)}));
                            continue;
                        }
                        Some(newest) => utime(newest, current() - hours * 3600.0)
                            .and_then(|()| {
                                py_os::rename(newest, &newest.with_file_name(name))
                                    .map_err(BackupError::Os)
                            })
                            .map(|()| Value::Null),
                    },
                    Err(e) => Err(e),
                },
                Step::Due(prefix) => service.due(prefix, None).map(|due| json!(due)),
            };
            observed.push(match result {
                Ok(value) => value,
                Err(e) => {
                    let (class, text) = error_pair(&e, folder);
                    json!({"error": [class, text], "files": listing(&directory)})
                }
            });
        }
        Ok(json!(observed))
    })
}
