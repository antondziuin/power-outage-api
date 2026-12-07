//! The Rust API with its own seams (the real clock, random backup names, the monotonic clock),
//! which the recorded cases replace with fixed ones.

use manual_group_override_rs::port::api::{self, Outcome, Probes};
use py_value::PyValue;
use rusqlite::Connection;
use std::path::{Path, PathBuf};

const REQUEST: &str = r#"{"source_id": "dtek-kyiv", "settlement": "", "street": "вул. Здолбунівська", "building": "9", "group": " gpv45.1 "}"#;

fn request() -> PyValue {
    py_value::loads(REQUEST).expect("request")
}

/// A fresh folder with data/db/dtek.db holding the address, as the original's test fixture.
fn folder(name: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("mgo-api-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("data/db")).expect("folder");
    let root = api::resolve(&root, true).expect("resolve");
    let database = root.join("data").join("db").join("dtek.db");
    let conn = Connection::open(&database).expect("open");
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE integration_addresses(source_id TEXT,settlement TEXT,street TEXT,building TEXT,state_json TEXT);
         INSERT INTO integration_addresses VALUES ('dtek-kyiv','','вул. Здолбунівська','9',NULL);",
    )
    .expect("seed");
    (root, database)
}

#[test]
fn validate_request_normalizes_the_group() {
    let (key, group) = api::validate_request(&request()).expect("valid");
    assert_eq!(
        key,
        ["dtek-kyiv", "", "вул. Здолбунівська", "9"].map(String::from)
    );
    assert_eq!(group, "GPV45.1");
    let error = api::validate_request(&PyValue::Null).expect_err("refused");
    assert_eq!(
        error.to_string(),
        "ValueError: Request requires exactly source_id, settlement, street, building and group strings."
    );
}

#[test]
fn group_pattern_and_digits() {
    for good in ["GPV1.1", "GPV45.10", "GPV999.9"] {
        assert!(api::is_group(good), "{good}");
    }
    for bad in [
        "GPV0.1", "GPV1.0", "GPV1.", "GPV.1", "GPV1.1\n", "gpv1.1", "GPV1.1.1", "GPV١.1",
    ] {
        assert!(!api::is_group(bad), "{bad}");
    }
    for digit in ['9', '²', '①', '٣', '፩', '\u{1F101}'] {
        assert!(api::is_digit(digit), "{digit}");
    }
    for other in ['½', 'Ⅷ', 'x', '.'] {
        assert!(!api::is_digit(other), "{other}");
    }
}

#[test]
fn apply_override_with_the_real_clock_backs_up_once_and_is_read_back() {
    let (root, database) = folder("apply");
    let backups = root
        .join("data")
        .join("operator-backups")
        .join("group-overrides");
    let probes = Probes::default();
    let before = jiff::Timestamp::now();
    let Outcome::Applied { group, backup } =
        api::apply_override(&database, &backups, &request(), &probes).expect("applied")
    else {
        panic!("not applied");
    };
    assert_eq!(group, "GPV45.1");
    let name = backup.file_name().and_then(|n| n.to_str()).expect("name");
    let (stamp, rest) = name
        .strip_prefix("before-group-override-")
        .expect("prefix")
        .split_at(15);
    assert_eq!(stamp.as_bytes()[8], b'-');
    let token = rest
        .strip_prefix('-')
        .and_then(|r| r.strip_suffix(".db"))
        .expect("token");
    assert!(
        token.len() == 12
            && token
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );
    assert_eq!(backup.parent(), Some(backups.as_path()));
    let copy = Connection::open(&backup).expect("backup");
    let mode: String = copy
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .expect("mode");
    assert_eq!(mode, "delete");
    let rows: i64 = copy
        .query_row("SELECT count(*) FROM integration_addresses", [], |r| {
            r.get(0)
        })
        .expect("rows");
    assert_eq!(rows, 1);
    drop(copy);

    let again = api::apply_override(&database, &backups, &request(), &probes).expect("again");
    assert_eq!(
        again,
        Outcome::Unchanged {
            group: "GPV45.1".into()
        }
    );
    assert_eq!(std::fs::read_dir(&backups).expect("backups").count(), 1);

    let conn = Connection::open(&database).expect("open");
    let key = ["dtek-kyiv", "", "вул. Здолбунівська", "9"].map(String::from);
    let hint = api::cached_manual_group(&conn, &key, None)
        .expect("read")
        .expect("hint");
    assert_eq!(hint.group, "GPV45.1");
    let checked: jiff::Timestamp = hint.checked_at.parse().expect("checked_at");
    assert!(checked.as_second() >= before.as_second() && checked <= jiff::Timestamp::now());
    let value = hint.to_py();
    let PyValue::Dict(value) = &value else {
        panic!("dict")
    };
    let Some(PyValue::Dict(provenance)) = value.get("provenance") else {
        panic!("provenance")
    };
    let keys: Vec<&str> = provenance.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        ["kind", "name", "url", "confirmed", "checked_at", "method"]
    );
    drop(conn);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_timed_out_backup_leaves_no_file() {
    let (root, database) = folder("timeout");
    let backups = root.join("data").join("b");
    let probes = Probes::default();
    let error = api::backup(&database, &backups, -1.0, &probes).expect_err("timeout");
    assert_eq!(
        error.to_string(),
        "TimeoutError: Online SQLite backup timed out; no override was written."
    );
    assert_eq!(std::fs::read_dir(&backups).expect("backups").count(), 0);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn resolve_keeps_a_missing_tail_unless_strict() {
    let (root, _) = folder("resolve");
    let missing = root.join("data").join("x").join("..").join("y").join("z");
    assert_eq!(
        api::resolve(&missing, false).expect("lenient"),
        root.join("data").join("y").join("z")
    );
    let error = api::resolve(&missing, true).expect_err("strict");
    assert_eq!(error.class, "FileNotFoundError");
    let shown = py_text::repr(&root.join("data").join("y").join("z").display().to_string());
    assert!(
        error.message.ends_with(&format!(": {shown}")),
        "{}",
        error.message
    );
    assert_eq!(api::resolve(Path::new(&root), true).expect("root"), root);
    let _ = std::fs::remove_dir_all(&root);
}
