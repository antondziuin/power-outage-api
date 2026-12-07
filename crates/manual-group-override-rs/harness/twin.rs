//! Rust twin of record-env/manual_group_override_twin.py: the harness exports
//! `cached_manual_group_in` and `apply_override_in`. Not a function of the original, so it lives
//! outside src/ (gate's size check counts only the port). Each case builds its database from SQL
//! statements, runs the port with the seams replaced as the Python twin replaces them, and
//! describes the result the same way: the return value or `[class, text]`, the files left in the
//! temporary folder and a dump of its databases, with the folder as `<tmp>` and Windows system
//! texts as `<os text>`.

use super::api;
use py_datetime::Aware;
use py_value::{PyError, PyValue, bridge};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

const CACHED: [&str; 3] = ["setup", "key", "now"];
const APPLY: [&str; 9] = [
    "setup", "main", "database", "backups", "files", "request", "now", "token", "backup",
];
const BACKUPS: [&str; 4] = ["real", "raise", "fenced", "timeout"];
const DEFAULT_NOW: &str = "2026-11-23T10:20:30.123456+00:00";
const DEFAULT_TOKEN: &str = "0123456789ab";
const MAIN: &str = "data/db/dtek.db";
const COMPETING: &str =
    r#"UPDATE integration_addresses SET state_json='{"lines":[{"group":"GPV48.1"}]}'"#;

fn fail(class: &str, text: &str) -> String {
    format!("{class}: harness: {text}")
}

/// The case dict (a one-key `$` object other than `$dict` is a marker of another type).
fn case<'a>(value: &'a Value, allowed: &[&str]) -> Result<&'a Map<String, Value>, String> {
    let marker = |map: &Map<String, Value>| {
        map.len() == 1 && map.keys().all(|k| k.starts_with('$') && k != "$dict")
    };
    let map = match value {
        Value::Object(map) if !marker(map) => map,
        _ => return Err(fail("TypeError", "case must be a dict")),
    };
    if map.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(fail("ValueError", "unknown key"));
    }
    Ok(map)
}

fn strs(value: &Value, key: &str) -> Result<Vec<String>, String> {
    match value {
        Value::Array(items) if items.iter().all(Value::is_string) => Ok(items
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect()),
        _ => Err(fail("TypeError", &format!("{key} must be a list of str"))),
    }
}

fn str_of<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    value
        .as_str()
        .ok_or_else(|| fail("TypeError", &format!("{key} must be a str")))
}

/// A path under the temporary folder: '/'-separated plain segments, '..' allowed inside.
fn relative(value: &Value, key: &str) -> Result<String, String> {
    let text = str_of(value, key)?;
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    let mut depth = 0;
    for part in text.split('/') {
        if part == ".." {
            depth -= 1;
        } else if part.is_empty() || part == "." || !part.chars().all(plain) || part.ends_with('.')
        {
            let text = format!("{key} must be a relative path of plain segments");
            return Err(fail("ValueError", &text));
        } else {
            depth += 1;
        }
        if depth < 0 {
            return Err(fail(
                "ValueError",
                &format!("{key} must stay in the folder"),
            ));
        }
    }
    Ok(text.to_string())
}

fn aware(value: &Value, key: &str) -> Result<Aware, String> {
    match py_datetime::fromisoformat(str_of(value, key)?) {
        Some((local, Some(offset))) => Ok(Aware { local, offset }),
        _ => Err(fail(
            "ValueError",
            &format!("{key} must be an aware ISO time"),
        )),
    }
}

fn seed(conn: &Connection, setup: &[String]) -> Result<(), String> {
    for sql in setup {
        let run = || -> rusqlite::Result<()> {
            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query([])?;
            while rows.next()?.is_some() {}
            Ok(())
        };
        run().map_err(|_| fail("ValueError", "setup failed"))?;
    }
    Ok(())
}

fn scrub(text: &str, root: &Path) -> String {
    let base = root.display().to_string();
    text.replace(&base.replace('\\', r"\\"), "<tmp>")
        .replace(&base, "<tmp>")
}

fn error(e: &PyError, root: &Path) -> Value {
    let mut text = e.message.clone();
    if let (true, Some(end)) = (text.starts_with("[WinError "), text.find("] ")) {
        let file = text[end..].find(": '").map_or("", |i| &text[end + i..]);
        text = format!("{} <os text>{file}", &text[..=end]);
    }
    json!([e.class, scrub(&text, root)])
}

fn hex(raw: &[u8]) -> String {
    raw.iter().map(|b| format!("{b:02x}")).collect()
}

fn cell(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(x) => json!(x),
        ValueRef::Text(raw) => {
            std::str::from_utf8(raw).map_or_else(|_| json!(["text", hex(raw)]), |t| json!(t))
        }
        ValueRef::Blob(raw) => json!(["blob", hex(raw)]),
    }
}

fn column(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<Value>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |row| Ok(cell(row.get_ref(0)?)))?;
    rows.collect()
}

fn dump(path: &Path) -> rusqlite::Result<Value> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    let conn = Connection::open_with_flags(path, flags)?;
    let mut tables = Map::new();
    let names = column(
        &conn,
        "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name",
    )?;
    for name in names.iter().filter_map(Value::as_str) {
        let columns = column(&conn, &format!("PRAGMA table_info(\"{name}\")"))?.len();
        let order: Vec<String> = (1..=columns).map(|i| i.to_string()).collect();
        let sql = format!("SELECT * FROM \"{name}\" ORDER BY {}", order.join(","));
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| {
            (0..columns)
                .map(|i| Ok(cell(row.get_ref(i)?)))
                .collect::<rusqlite::Result<Vec<_>>>()
        })?;
        tables.insert(
            name.to_string(),
            json!(rows.collect::<rusqlite::Result<Vec<_>>>()?),
        );
    }
    let mode = column(&conn, "PRAGMA journal_mode")?;
    let check = column(&conn, "PRAGMA quick_check")?;
    Ok(json!({"tables": tables, "journal_mode": mode.first(), "quick_check": check}))
}

/// Every file and folder under `root` (folders end with '/'), without SQLite's side files.
fn files(root: &Path, prefix: &str, found: &mut Vec<String>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let name = format!("{prefix}{}", entry.file_name().to_string_lossy());
        if entry.file_type()?.is_dir() {
            found.push(format!("{name}/"));
            files(&entry.path(), &format!("{name}/"), found)?;
        } else if !["-wal", "-shm", "-journal"]
            .iter()
            .any(|s| name.ends_with(s))
        {
            found.push(name);
        }
    }
    Ok(())
}

/// `cached_manual_group` on an in-memory database built by `case["setup"]`.
pub fn cached_manual_group_in(value: &Value) -> Result<Value, String> {
    let map = case(value, &CACHED)?;
    let setup = map
        .get("setup")
        .map_or(Ok(Vec::new()), |v| strs(v, "setup"))?;
    let key = strs(map.get("key").unwrap_or(&Value::Null), "key")?;
    let key: api::Key = key
        .try_into()
        .map_err(|_| fail("ValueError", "key must hold four str"))?;
    let now = match map.get("now") {
        None | Some(Value::Null) => None,
        Some(v) => Some(aware(v, "now")?),
    };
    let conn = Connection::open_in_memory().map_err(|e| e.to_string())?;
    seed(&conn, &setup)?;
    Ok(match api::cached_manual_group(&conn, &key, now) {
        Ok(found) => {
            json!({"result": found.map_or(Value::Null, |g| bridge::to_bridge(&g.to_py()))})
        }
        Err(e) => json!({"error": [e.class, e.message]}),
    })
}

/// A new temporary folder, resolved as `Path.resolve()` gives it.
fn folder() -> Result<PathBuf, String> {
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = format!(
        "manual-group-twin-{}-{}-{n}",
        std::process::id(),
        nanos.as_nanos()
    );
    let path = std::env::temp_dir().join(name);
    std::fs::create_dir(&path).map_err(|e| e.to_string())?;
    api::resolve(&path, true).map_err(|e| e.to_string())
}

/// `apply_override` in a fresh folder: the database at `case["main"]` built by `case["setup"]`.
pub fn apply_override_in(value: &Value) -> Result<Value, String> {
    let map = case(value, &APPLY)?;
    let setup = map
        .get("setup")
        .map_or(Ok(Vec::new()), |v| strs(v, "setup"))?;
    let main_name = relative(map.get("main").unwrap_or(&json!(MAIN)), "main")?;
    if main_name.split('/').any(|p| p == "..")
        || !main_name.contains('/')
        || !main_name.ends_with(".db")
    {
        return Err(fail(
            "ValueError",
            "main must be a plain path of a .db file",
        ));
    }
    let names = map
        .get("files")
        .map_or(Ok(Vec::new()), |v| strs(v, "files"))?;
    let names = names
        .iter()
        .map(|n| relative(&json!(n), "files"))
        .collect::<Result<Vec<_>, _>>()?;
    let database = relative(map.get("database").unwrap_or(&json!(MAIN)), "database")?;
    let default = json!("data/operator-backups/group-overrides");
    let backups = relative(map.get("backups").unwrap_or(&default), "backups")?;
    let now = aware(map.get("now").unwrap_or(&json!(DEFAULT_NOW)), "now")?;
    let token = map.get("token").unwrap_or(&json!(DEFAULT_TOKEN)).clone();
    let token = token
        .as_str()
        .filter(|t| t.chars().count() == 12 && t.chars().all(|c| "0123456789abcdef".contains(c)));
    let token = token
        .ok_or_else(|| fail("ValueError", "token must be 12 lowercase hex digits"))?
        .to_string();
    let real = json!("real");
    let mode = map.get("backup").unwrap_or(&real).as_str();
    let mode = mode.filter(|m| BACKUPS.contains(m));
    let mode = mode
        .ok_or_else(|| fail("ValueError", "backup is not one of the choices"))?
        .to_string();
    let request = map.get("request").map_or(PyValue::Null, |v| {
        bridge::from_bridge(v).unwrap_or(PyValue::Null)
    });
    let root = folder()?;
    let out = run(
        &root, &setup, &main_name, &names, &database, &backups, now, token, &mode, &request,
    );
    let _ = std::fs::remove_dir_all(&root);
    out
}

#[expect(
    clippy::too_many_arguments,
    reason = "the parsed fields of one harness case"
)]
fn run(
    root: &Path,
    setup: &[String],
    main_name: &str,
    names: &[String],
    database: &str,
    backups: &str,
    now: Aware,
    token: String,
    mode: &str,
    request: &PyValue,
) -> Result<Value, String> {
    let main = root.join(main_name);
    std::fs::create_dir_all(main.parent().unwrap_or(root)).map_err(|e| e.to_string())?;
    seed(&Connection::open(&main).map_err(|e| e.to_string())?, setup)?;
    for name in names {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap_or(root)).map_err(|e| e.to_string())?;
        std::fs::write(&path, b"").map_err(|e| e.to_string())?;
    }
    let at = jiff::Timestamp::from_microsecond(now.local.unix_us() - now.offset);
    let at = at.map_err(|_| fail("ValueError", "now must be an aware ISO time"))?;
    let real = api::Probes::default().monotonic;
    let (ticks, timeout) = (Cell::new(0), mode == "timeout");
    let monotonic = move || match timeout {
        true => {
            ticks.set(ticks.get() + 1);
            if ticks.get() == 1 { 0.0 } else { 1000.0 }
        }
        false => real(),
    };
    let probes = api::Probes {
        now: Box::new(move || at),
        token: Box::new(move || token.clone()),
        monotonic: Box::new(monotonic),
    };
    let fenced = RefCell::new(Vec::new());
    let step = |db: &Path, dir: &Path| -> Result<PathBuf, PyError> {
        match mode {
            "raise" => return Err(PyError::new("OSError", "no space")),
            "fenced" => {
                let competing = Connection::open(&main).and_then(|c| {
                    c.busy_timeout(std::time::Duration::ZERO)?;
                    c.execute(COMPETING, [])
                });
                fenced.borrow_mut().push(match competing {
                    Ok(_) => json!("written"),
                    Err(e) => json!([py_sqlite::error_class(&e), py_sqlite::error(&e).message]),
                });
            }
            _ => {}
        }
        api::backup(db, dir, api::BACKUP_TIMEOUT, &probes)
    };
    let outcome = api::apply_override_with(
        &root.join(database),
        &root.join(backups),
        request,
        &probes,
        &step,
    );
    let mut out = Map::new();
    match outcome {
        Ok(outcome) => {
            let Value::Object(mut result) = bridge::to_bridge(&outcome.to_py()) else {
                return Err("harness: the result is not a dict".into());
            };
            if let Some(Value::String(path)) = result.get_mut("backup") {
                *path = scrub(path, root);
            }
            out.insert("result".into(), Value::Object(result));
        }
        Err(e) => {
            out.insert("error".into(), error(&e, root));
        }
    }
    if mode == "fenced" {
        out.insert("fenced".into(), Value::Array(fenced.take()));
    }
    let mut found = Vec::new();
    files(root, "", &mut found).map_err(|e| e.to_string())?;
    found.sort();
    let mut databases = Map::new();
    for name in found.iter().filter(|n| n.ends_with(".db")) {
        if name == main_name || name.contains("/before-group-override-") {
            let dumped = dump(&root.join(name)).map_err(|e| py_sqlite::error(&e).to_string())?;
            databases.insert(name.clone(), dumped);
        }
    }
    out.insert("files".into(), json!(found));
    out.insert("databases".into(), Value::Object(databases));
    Ok(Value::Object(out))
}
