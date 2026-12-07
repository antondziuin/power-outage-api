//! The Rust API that rust/app and later units use, beyond what the recorded scripts cover:
//! sharing a store between threads, typed results, the column order of migrated tables, and
//! a datetime argument.

use address_db_rs::port::api::{AddressStore, NewSnapshot, ObservedAt};
use db_rs::port::api::{Clock, Database};
use indexmap::IndexMap;
use py_value::{PyInt, PyValue};
use std::sync::Arc;

fn folder(name: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("address-db-api-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn clock() -> Clock {
    Arc::new(|| jiff::Timestamp::from_second(1_790_000_000).unwrap())
}

fn json(text: &str) -> PyValue {
    py_value::loads(text).unwrap()
}

fn id(value: &PyValue) -> i64 {
    match value {
        PyValue::Int(PyInt::Small(i)) => *i,
        other => panic!("not an id: {other:?}"),
    }
}

#[test]
fn a_store_is_shared_between_threads() {
    fn shared<T: Send + Sync>() {}
    shared::<AddressStore>();
    let dir = folder("threads");
    let db = Arc::new(Database::open(dir.join("a.db"), "dtek-kyiv").unwrap());
    let store = Arc::new(AddressStore::with_clock(Arc::clone(&db), clock()).unwrap());
    let workers: Vec<_> = (0..4)
        .map(|n| {
            let store = Arc::clone(&store);
            std::thread::spawn(move || {
                (0..5)
                    .map(|i| {
                        let building = format!("{n}-{i}");
                        id(&store
                            .upsert_subscription("", "S", &building, "", true)
                            .unwrap()["id"])
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let mut ids: Vec<i64> = workers
        .into_iter()
        .flat_map(|w| w.join().unwrap())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, (1..=20).collect::<Vec<_>>());
    assert_eq!(store.subscriptions(false).unwrap().len(), 20);
    db.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn snapshots_events_and_inventory_are_typed() {
    let dir = folder("typed");
    let db = Arc::new(Database::open(dir.join("a.db"), "dtek-kyiv").unwrap());
    let store = AddressStore::with_clock(Arc::clone(&db), clock()).unwrap();
    let sub = store
        .upsert_subscription("", "S", "1", "Дім", true)
        .unwrap();
    let raw = json(r#"{"result": true, "data": {"1": {"g": 1}, "2": {}}}"#);
    let at = jiff::Timestamp::from_second(1_790_000_100).unwrap();
    let observed = ["1".to_string()];
    let time = Some(ObservedAt::Time(at));
    let response = store
        .save_street_response("", "S", &raw, time, &PyValue::Null, Some(&observed))
        .unwrap();
    let checked = PyValue::Str(db_rs::port::api::iso(at));
    assert_eq!(response["last_checked_at"], checked);
    let events = [json(
        r#"{"kind": "baseline", "message": "m", "new_value": [1]}"#,
    )];
    let new = NewSnapshot {
        events: &events,
        ..NewSnapshot::at(None)
    };
    let (sid, rid) = (id(&sub["id"]), id(&response["id"]));
    let state = json(r#"{"s": 1}"#);
    let saved = store.save_address_snapshot(sid, rid, &state, &new).unwrap();
    assert!(saved.changed && !saved.replaced && saved.events_count == 1);
    let again = store.save_address_snapshot(sid, rid, &state, &new).unwrap();
    assert_eq!(
        (again.snapshot_id, again.events_count),
        (saved.snapshot_id, 0)
    );
    let inventory = store.stored_address_inventory().unwrap();
    assert_eq!(inventory.addresses_count, 1);
    let houses: Vec<&str> = inventory.streets[0]
        .buildings
        .iter()
        .map(|b| b.building.as_str())
        .collect();
    assert_eq!(houses, ["1", "2"]);
    let map = inventory.to_py().into_dict().unwrap();
    let keys: Vec<&str> = map.keys().map(String::as_str).collect();
    let expected = [
        "addresses_count",
        "active_addresses_count",
        "archived_addresses_count",
        "streets",
    ];
    assert_eq!(keys, expected);
    let mut changes = IndexMap::new();
    changes.insert("bogus".to_string(), PyValue::Null);
    let refused = store.update_subscription(sid, &changes).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "ValueError: Невідомі поля підписки: bogus"
    );
    db.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_migrated_table_keeps_its_column_order() {
    let dir = folder("legacy");
    let path = dir.join("a.db");
    let legacy = rusqlite::Connection::open(&path).unwrap();
    legacy
        .execute_batch(
            "CREATE TABLE address_subscriptions (id INTEGER PRIMARY KEY AUTOINCREMENT,
             source_id TEXT NOT NULL, settlement TEXT NOT NULL DEFAULT '', street TEXT NOT NULL,
             building TEXT NOT NULL, label TEXT NOT NULL DEFAULT '',
             enabled INTEGER NOT NULL DEFAULT 1, archived INTEGER NOT NULL DEFAULT 0,
             created_at TEXT NOT NULL, updated_at TEXT NOT NULL, last_checked_at TEXT,
             last_error TEXT, UNIQUE (source_id, settlement, street, building));",
        )
        .unwrap();
    drop(legacy);
    let db = Arc::new(Database::open(&path, "dtek-kyiv").unwrap());
    let store = AddressStore::new(Arc::clone(&db)).unwrap();
    let row = store.upsert_subscription("", "S", "1", "", true).unwrap();
    assert_eq!(row.keys().last().map(String::as_str), Some("admin_managed"));
    assert_eq!(row["admin_managed"], PyValue::Bool(true));
    db.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_read_only_store_reads_the_writers_inventory_without_any_ddl() {
    let dir = folder("read-only");
    let path = dir.join("a.db");
    let db = Arc::new(Database::open(&path, "dtek-kyiv").unwrap());
    let store = AddressStore::with_clock(Arc::clone(&db), clock()).unwrap();
    store.upsert_subscription("", "S", "1", "", true).unwrap();
    let raw = json(r#"{"result": true, "data": {"1": {"sub_type_reason": ["GPV1.1"]}, "2": {}}}"#);
    let observed = ["1".to_string()];
    store
        .save_street_response("", "S", &raw, None, &PyValue::Null, Some(&observed))
        .unwrap();
    let reader = Arc::new(Database::open_read_only(&path, "dtek-kyiv").unwrap());
    let read_only = AddressStore::open_read_only(Arc::clone(&reader));
    assert_eq!(read_only.source_id, "dtek-kyiv");
    let inventory = |s: &AddressStore| s.stored_address_inventory().unwrap().to_py();
    assert_eq!(inventory(&read_only), inventory(&store));
    // Another source of the same reader: an empty inventory.
    let other = AddressStore::open_read_only(Arc::new(reader.for_source("dtek-odesa")));
    assert_eq!(other.stored_address_inventory().unwrap().streets.len(), 0);
    // No DDL ran: on a database without the address tables the read fails as sqlite3's does.
    let bare = dir.join("bare.db");
    drop(rusqlite::Connection::open(&bare).unwrap());
    let bare =
        AddressStore::open_read_only(Arc::new(Database::open_read_only(&bare, "x").unwrap()));
    let failed = bare.stored_address_inventory().unwrap_err();
    assert_eq!(failed.class, "OperationalError");
    // Writes fail on the read-only connection.
    assert!(
        read_only
            .upsert_subscription("", "S", "2", "", true)
            .is_err()
    );
    reader.close();
    db.close();
    let _ = std::fs::remove_dir_all(dir);
}
