//! The typed API on its own, as rust/app will call it: a reference graph from a cached hint and
//! the latest regional snapshot, the memo shared between houses, the settings read from
//! config-rs's `Settings`, and the fingerprints. The recorded cases (tests/cases.rs) prove the
//! behaviour against the original; these tests pin the Rust signatures.

use address_schedule_fallback_rs::port::api::{
    self, PyValue, ReferenceSettings, RegionalMemo, Settings, When,
};
use rusqlite::Connection;

const KEY: [&str; 4] = ["dtek-kyiv", "", "вул. Вишняківська", "1"];
// 2026-10-16T13:30:00Z; Kyiv midnight of that day is 1792098000.
const NOW: i64 = 1_792_157_400;
const TODAY: i64 = 1_792_098_000;

fn key() -> api::Key {
    KEY.map(str::to_string)
}

fn hours() -> String {
    let items: Vec<String> = (1..=24)
        .map(|h| format!("\"{h}\":\"{}\"", if h <= 8 { "no" } else { "yes" }))
        .collect();
    format!("{{{}}}", items.join(","))
}

fn database(published: &str) -> Connection {
    let conn = Connection::open_in_memory().expect("memory database");
    conn.execute_batch(
        "CREATE TABLE snapshots (id INTEGER PRIMARY KEY AUTOINCREMENT, source_id TEXT,
            fetched_at TEXT, source_update TEXT, preset_json TEXT, fact_json TEXT);
         CREATE TABLE address_group_lookup_cache (source_id TEXT NOT NULL, settlement TEXT NOT NULL,
            street TEXT NOT NULL, building TEXT NOT NULL, group_code TEXT, checked_at TEXT,
            expires_at TEXT, last_attempted_at TEXT NOT NULL, next_allowed_at TEXT NOT NULL,
            last_error TEXT, reservation_token TEXT,
            PRIMARY KEY (source_id,settlement,street,building));",
    )
    .expect("schema");
    conn.execute(
        "INSERT INTO address_group_lookup_cache VALUES(?,?,?,?,'GPV4.1',
            '2026-10-16T13:00:00+00:00','2026-10-23T13:00:00+00:00','now','now',NULL,NULL)",
        KEY,
    )
    .expect("hint");
    let preset = format!(
        "{{\"data\":{{\"GPV4.1\":{{\"1\":{h}}}}},\"sch_names\":{{\"GPV4.1\":\"Черга 4.1\"}}}}",
        h = hours()
    );
    let fact = format!(
        "{{\"data\":{{\"{TODAY}\":{{\"GPV4.1\":{h}}}}}}}",
        h = hours()
    );
    conn.execute(
        "INSERT INTO snapshots(source_id,fetched_at,source_update,preset_json,fact_json)
            VALUES('dtek-kyiv','2026-10-16T13:30:00+00:00',?,?,?)",
        [published, &preset, &fact],
    )
    .expect("snapshot");
    conn
}

fn now() -> When {
    When::from_timestamp(NOW as f64).expect("a time in range")
}

fn status(reference: &Option<PyValue>) -> Option<String> {
    let PyValue::Dict(map) = reference.as_ref()? else {
        return None;
    };
    map.get("status").map(PyValue::py_str)
}

#[test]
fn a_hint_with_a_fresh_regional_day_is_an_available_reference() {
    let conn = database("2026-10-16T13:28:00+00:00");
    let settings = ReferenceSettings::default();
    let reference = api::reference_schedule(&conn, &key(), None, &settings, &now(), None);
    let reference = reference.expect("no error");
    assert_eq!(status(&reference).as_deref(), Some("available"));
    let fingerprint = api::reference_fingerprint(reference.as_ref()).expect("hashable");
    assert_eq!(fingerprint.map(|f| f.len()), Some(64));
    let off = ReferenceSettings {
        group_lookup_enabled: false,
        ..settings
    };
    let none = api::reference_schedule(&conn, &key(), None, &off, &now(), None);
    assert_eq!(none.expect("no error"), None);
}

#[test]
fn an_old_publication_leaves_the_reference_pending() {
    let conn = database("2026-10-14T13:28:00+00:00");
    let reference = api::reference_schedule(
        &conn,
        &key(),
        None,
        &ReferenceSettings::default(),
        &now(),
        None,
    );
    assert_eq!(
        status(&reference.expect("no error")).as_deref(),
        Some("schedule_pending")
    );
}

#[test]
fn the_memo_keeps_the_unpacked_snapshot_until_a_newer_row_exists() {
    let conn = database("2026-10-16T13:28:00+00:00");
    let mut memo = RegionalMemo::default();
    let first = api::regional(&conn, "dtek-kyiv", Some(&mut memo)).expect("readable");
    conn.execute("UPDATE snapshots SET fact_json='[]'", [])
        .expect("update");
    let again = api::regional(&conn, "dtek-kyiv", Some(&mut memo)).expect("readable");
    assert_eq!(first, again);
    let fresh = api::regional(&conn, "dtek-kyiv", None).expect("readable");
    assert_eq!(fresh.map(|r| r.fact), Some(PyValue::List(Vec::new())));
}

#[test]
fn settings_come_from_the_service_settings() {
    let vars: std::collections::BTreeMap<String, String> = Default::default();
    let settings = Settings::from_vars(&vars, std::path::Path::new(".")).expect("defaults");
    let reference = ReferenceSettings::from(&settings);
    assert_eq!(
        reference.group_lookup_enabled,
        settings.group_lookup_enabled
    );
    assert_eq!(
        reference.max_age_seconds,
        settings.schedule_fallback_max_age_seconds
    );
}

#[test]
fn the_content_fingerprint_ignores_day_labels() {
    let line = |label: &str| {
        py_value::loads(&format!(
            "{{\"status\":\"available\",\"lines\":[{{\"schedule\":{{\"days\":{{\"1\":{{\"label\":\"{label}\",\"hours\":{{}}}}}}}}}}]}}"
        ))
        .expect("json")
    };
    let (today, tomorrow) = (line("Сьогодні"), line("Завтра"));
    let content = |v: &PyValue| api::reference_content_fingerprint(Some(v)).expect("hashable");
    assert_eq!(content(&today), content(&tomorrow));
    assert!(api::confirmed_groups(Some(&today)).is_ok());
}
