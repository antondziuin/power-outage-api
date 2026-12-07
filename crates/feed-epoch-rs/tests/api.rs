//! Tests of the Rust API (`port::api`). They live here, not in `src/port/`: `gate` counts every
//! code line under `src/port.rs` and `src/port/` (except the generated `pinned.rs`) against the size limit.

use feed_epoch_rs::port::api::{new_epoch, rotate_feed_epoch, sqlite_error_class};
use rusqlite::Connection;

const LIMIT: i64 = 1 << 52;

fn meta_db() -> Connection {
    let conn = Connection::open_in_memory().expect("in-memory database");
    conn.execute_batch(
        "CREATE TABLE integration_meta (name TEXT PRIMARY KEY, value INTEGER NOT NULL);",
    )
    .expect("schema");
    conn
}

#[test]
fn epochs_are_odd_positive_below_2_pow_52_and_differ_from_previous() {
    // tests/test_state_feed.py:467
    let mut seen = std::collections::HashSet::new();
    for _ in 0..50 {
        let value = new_epoch(Some(5)).expect("epoch");
        assert!(value > 0 && value < LIMIT && value % 2 == 1 && value != 5);
        seen.insert(value);
    }
    assert_eq!(seen.len(), 50);
}

#[test]
fn rotation_replaces_the_stored_epoch() {
    // tests/test_state_feed.py:447-460
    let conn = meta_db();
    conn.execute(
        "INSERT INTO integration_meta VALUES('feed_epoch', 1780927790540531)",
        [],
    )
    .expect("insert");
    let rotated = rotate_feed_epoch(&conn).expect("rotate").expect("epoch");
    assert!(rotated != 1780927790540531 && 0 < rotated && rotated < LIMIT);
    let stored: i64 = conn
        .query_row(
            "SELECT value FROM integration_meta WHERE name='feed_epoch'",
            [],
            |row| row.get(0),
        )
        .expect("stored");
    assert_eq!(stored, rotated);
}

#[test]
fn databases_before_the_feed_have_no_epoch() {
    // tests/test_state_feed.py:461-465: no table, then a table without the row.
    let conn = Connection::open_in_memory().expect("in-memory database");
    assert_eq!(rotate_feed_epoch(&conn).expect("no table"), None);
    let conn = meta_db();
    assert_eq!(rotate_feed_epoch(&conn).expect("no row"), None);
    // A table without the `value` column is an OperationalError in Python too.
    let conn = Connection::open_in_memory().expect("in-memory database");
    conn.execute_batch("CREATE TABLE integration_meta (name TEXT PRIMARY KEY);")
        .expect("schema");
    assert_eq!(rotate_feed_epoch(&conn).expect("no column"), None);
}

#[test]
fn a_text_value_is_never_equal_to_the_new_epoch() {
    let conn = Connection::open_in_memory().expect("in-memory database");
    conn.execute_batch(
        "CREATE TABLE integration_meta (name TEXT PRIMARY KEY, value);
         INSERT INTO integration_meta VALUES('feed_epoch', 'x');",
    )
    .expect("schema");
    let rotated = rotate_feed_epoch(&conn).expect("rotate").expect("epoch");
    assert!(rotated % 2 == 1 && rotated < LIMIT);
}

#[test]
fn sqlite_errors_map_to_the_python_exception_classes() {
    let conn = Connection::open_in_memory().expect("in-memory database");
    let missing = conn
        .execute("SELECT * FROM nowhere", [])
        .expect_err("no such table");
    assert_eq!(sqlite_error_class(&missing), "OperationalError");
    conn.execute_batch("CREATE TABLE t (a INTEGER PRIMARY KEY); INSERT INTO t VALUES(1);")
        .expect("schema");
    let duplicate = conn
        .execute("INSERT INTO t VALUES(1)", [])
        .expect_err("duplicate");
    assert_eq!(sqlite_error_class(&duplicate), "IntegrityError");
}
