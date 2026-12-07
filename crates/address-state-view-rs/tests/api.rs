//! The typed API on its own, as rust/app will call it: the freshness rules and the saved view of
//! an address over a rusqlite connection with a `sqlite3.Row`-like or dict row. The recorded
//! cases (tests/cases.rs) prove the behaviour against the original; these tests pin the Rust
//! signatures and the rules the views rest on.

use address_state_view_rs::port::DictRow;
use address_state_view_rs::port::api::{self, DataStatus, PyInt, PyValue, ReferenceSettings, Row};
use rusqlite::{Connection, types::Value};

// 2023-11-14T22:13:20Z (Kyiv date 2023-11-15).
const NOW: i64 = 1_700_000_000;

fn now() -> jiff::Timestamp {
    jiff::Timestamp::from_second(NOW).expect("timestamp")
}

fn age(seconds: i64) -> PyValue {
    PyValue::Int(PyInt::Small(seconds))
}

#[test]
fn expired_check_reads_iso_text_and_compares_exactly() {
    let limit = age(600);
    assert!(api::expired_check(None, &limit, now()));
    assert!(!api::expired_check(
        Some("2023-11-14T22:03:20Z"),
        &limit,
        now()
    ));
    assert!(api::expired_check(
        Some("2023-11-14T22:03:19.999999Z"),
        &limit,
        now()
    ));
    // Naive text is UTC; an offset is applied.
    assert!(!api::expired_check(
        Some("2023-11-14T22:13:20"),
        &limit,
        now()
    ));
    assert!(!api::expired_check(
        Some("2023-11-15T00:13:20+02:00"),
        &limit,
        now()
    ));
    assert!(api::expired_check(Some("garbage"), &limit, now()));
    // A limit that is not a number is the original's caught TypeError; NaN compares false.
    assert!(api::expired_check(
        Some("2023-11-14T22:13:20Z"),
        &PyValue::Str("600".into()),
        now()
    ));
    assert!(!api::expired_check(
        Some("2000-01-01T00:00:00Z"),
        &PyValue::Float(f64::NAN),
        now()
    ));
    let huge = PyValue::Int(PyInt::Big("1000000000000000000000000000000".into()));
    assert!(!api::expired_check(
        Some("0001-01-01T00:00:00+05:00"),
        &huge,
        now()
    ));
}

#[test]
fn freshness_metadata_keeps_or_replaces_the_availability() {
    let checked = Some("2023-11-14T22:13:20Z");
    let fresh = api::freshness_metadata(true, checked, false, true, &age(600), now());
    assert_eq!(
        (fresh.is_stale, fresh.replaced, fresh.data_status),
        (false, None, DataStatus::Current)
    );
    assert_eq!(fresh.data_status.message(), "");
    let stale = api::freshness_metadata(true, checked, true, true, &age(600), now());
    assert_eq!(stale.replaced, Some("stale"));
    assert_eq!(stale.data_status.as_str(), "retained");
    assert_eq!(stale.data_status.message(), api::RETAINED_MESSAGE);
    // An availability other than "available" ("manual") is kept while stale.
    let kept = api::freshness_metadata(true, None, false, false, &age(600), now());
    assert_eq!((kept.is_stale, kept.replaced), (true, None));
    let pending = api::freshness_metadata(false, checked, false, false, &age(600), now());
    assert_eq!(
        (pending.is_stale, pending.replaced),
        (true, Some("pending"))
    );
    assert_eq!(pending.data_status.message(), api::PENDING_MESSAGE);
}

fn database() -> Connection {
    let conn = Connection::open_in_memory().expect("memory database");
    conn.execute_batch(
        "CREATE TABLE address_snapshots (id INTEGER PRIMARY KEY AUTOINCREMENT, source_id TEXT,
            subscription_id INTEGER, street_response_id INTEGER, observed_at TEXT, state_json TEXT);
         CREATE TABLE integration_addresses (address_id TEXT PRIMARY KEY, source_id TEXT,
            settlement TEXT, street TEXT, building TEXT, revision INTEGER DEFAULT 0, state_json TEXT,
            is_stale INTEGER DEFAULT 0, availability TEXT DEFAULT 'available',
            last_checked_at TEXT, updated_at TEXT);
         INSERT INTO address_snapshots(source_id,subscription_id,street_response_id,observed_at,state_json)
            VALUES('dtek-kyiv',1,1,'2023-11-14T22:00:00+00:00','{\"lines\":[],\"schedule_status\":{\"reason\":null}}');",
    )
    .expect("schema");
    conn
}

fn subscription(checked: &str) -> Vec<(String, Value)> {
    let text = |s: &str| Value::Text(s.into());
    vec![
        ("address_subscription_id".into(), Value::Integer(1)),
        ("source_id".into(), text("dtek-kyiv")),
        ("settlement".into(), text("")),
        ("street".into(), text("вул. Вишняківська")),
        ("building".into(), text("1")),
        ("last_checked_at".into(), text(checked)),
        ("last_error".into(), Value::Null),
    ]
}

#[test]
fn saved_address_state_reads_the_snapshot_then_the_projection() {
    let conn = database();
    let settings = ReferenceSettings {
        group_lookup_enabled: false,
        ..ReferenceSettings::default()
    };
    let row = Row(subscription("2023-11-14T22:12:00+00:00"));
    let (view, projection, snapshot) =
        api::saved_address_state(&conn, &row, &age(600), &settings, now()).expect("view");
    assert!(projection.is_none() && snapshot.is_some());
    assert_eq!(view.address_id, Value::Null);
    assert_eq!(
        view.observed_at,
        Value::Text("2023-11-14T22:00:00+00:00".into())
    );
    assert_eq!(view.freshness.data_status, DataStatus::Current);
    let state = view.state.expect("state");
    assert_eq!(
        py_ops::get(&state, "schedule_status").expect("dict").map(|s| s.repr()),
        Some("{'availability': 'unknown', 'reason': 'group_not_reported', 'message': 'Постачальник не підтвердив усі черги живлення будинку; погодинний графік невідомий.'}".to_string())
    );
    assert!(view.schedule_fallback.is_none());

    conn.execute(
        "INSERT INTO integration_addresses(address_id,source_id,settlement,street,building,state_json,
            is_stale,availability,last_checked_at,updated_at)
         VALUES('addr-1','dtek-kyiv','','вул. Вишняківська','1','{}',1,'available','old','u')",
        [],
    )
    .expect("projection");
    let row = DictRow(subscription("2023-11-14T22:12:00+00:00"));
    let (view, projection, _) =
        api::saved_address_state(&conn, &row, &age(600), &settings, now()).expect("view");
    assert!(projection.is_some());
    assert_eq!(view.address_id, Value::Text("addr-1".into()));
    assert_eq!(view.last_checked_at, Value::Text("old".into()));
    assert_eq!(view.availability, Value::Text("stale".into()));
    assert_eq!(view.freshness.data_status, DataStatus::Retained);
}

#[test]
fn saved_address_state_raises_the_original_errors() {
    let conn = database();
    let settings = ReferenceSettings::default();
    let mut columns = subscription("x");
    columns.retain(|(name, _)| name != "street");
    let missing = api::saved_address_state(
        &conn,
        &DictRow(columns.clone()),
        &age(600),
        &settings,
        now(),
    );
    let error = missing.expect_err("KeyError");
    assert_eq!(
        (error.class, error.message.as_str()),
        ("KeyError", "'street'")
    );
    let missing = api::saved_address_state(&conn, &Row(columns), &age(600), &settings, now());
    assert_eq!(missing.expect_err("IndexError").class, "IndexError");
    conn.execute("DROP TABLE address_snapshots", [])
        .expect("drop");
    let row = Row(subscription("x"));
    let error =
        api::saved_address_state(&conn, &row, &age(600), &settings, now()).expect_err("table");
    assert_eq!(
        (error.class, error.message.as_str()),
        ("OperationalError", "no such table: address_snapshots")
    );
}
