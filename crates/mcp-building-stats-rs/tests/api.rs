//! The Rust API with its default clocks (the recorded cases run it through the harness with a
//! frozen clock): a real scan, the serialized shapes, and the process-wide report and query
//! slots. Tests that take slots hold `SERIAL`: the slots are statics of the process.

use mcp_building_stats_rs::port::api::{
    BUILDING_STATS_UNAVAILABLE, CAPACITY_ERROR, Diagnostics, Seconds, cached_building_stats,
    report_slot,
};
use mcp_data_rs::port::api::{McpReader, query_slot};
use rusqlite::Connection;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

static SERIAL: Mutex<()> = Mutex::new(());

const SCHEMA: &str = "CREATE TABLE address_street_checks(source_id,settlement,street,last_attempted_at,last_error);
CREATE TABLE address_street_responses(id INTEGER PRIMARY KEY,source_id,settlement,street,last_checked_at,raw_json);
CREATE TABLE address_street_heads(source_id,settlement,street,response_id);
CREATE TABLE address_building_heads(source_id,settlement,street,building,response_id,last_checked_at);";

/// A power database with one street checked `age` seconds ago: house 1 (GPV1.1), house 2 (no group).
fn database(name: &str, age: u64) -> (PathBuf, McpReader) {
    let dir = std::env::temp_dir().join(format!(
        "mcp-building-stats-api-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a folder");
    let path = dir.join("power.db");
    let conn = Connection::open(&path).expect("a database");
    conn.execute_batch(SCHEMA).expect("the schema");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("a clock")
        .as_secs();
    let checked = utc_iso(now - age);
    let raw = r#"{"result": true, "data": {"1": {"sub_type_reason": ["GPV1.1"]}, "2": {}}}"#;
    conn.execute(
        "INSERT INTO address_street_responses VALUES(1,'dtek-kyiv','','S',?1,?2)",
        (&checked, raw),
    )
    .expect("a response");
    conn.execute_batch("INSERT INTO address_street_heads VALUES('dtek-kyiv','','S',1)")
        .expect("a street head");
    drop(conn);
    (dir, McpReader::new([("power".to_string(), path)]))
}

/// ISO text of a Unix time in UTC (`Z`), without a date library.
fn utc_iso(seconds: u64) -> String {
    let at = py_datetime::Naive::from_unix_us(i64::try_from(seconds).expect("i64") * 1_000_000)
        .expect("a time");
    format!("{}Z", at.iso())
}

#[test]
fn a_scan_with_the_real_clocks_counts_and_reports_bounded_metrics() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for (age, fresh) in [(60, 2), (3600, 0)] {
        let (dir, reader) = database(&format!("scan-{age}"), age);
        let mut seen: Vec<Diagnostics> = Vec::new();
        let mut collect = |d: &Diagnostics| seen.push(d.clone());
        let ids = ["dtek-kyiv".to_string()];
        let stats = cached_building_stats(&reader, &ids, true, Some(&mut collect)).expect("stats");
        assert_eq!(stats[0].total_buildings, 2);
        assert_eq!(stats[0].unknown_group_buildings, 1);
        assert_eq!(stats[0].freshness.fresh_buildings, fresh);
        assert_eq!(stats[0].freshness.stale_buildings, 2 - fresh);
        let text = serde_json::to_string(&stats[0]).expect("JSON");
        assert!(
            text.starts_with(
                r#"{"source_id":"dtek-kyiv","total_buildings":2,"unknown_group_buildings":1,"#
            ),
            "{text}"
        );
        assert!(
            text.contains(r#""groups":[{"group":"GPV1.1","group_label":"Черга 1.1","count":1}]"#),
            "{text}"
        );
        let [diagnostics] = seen.as_slice() else {
            panic!("one diagnostics call")
        };
        assert!(diagnostics.ok && diagnostics.elapsed_ms >= 0.0);
        assert_eq!(
            (diagnostics.phase, diagnostics.limit_reason),
            ("result", None)
        );
        assert_eq!(diagnostics.limits.seconds, Seconds::Float(20.0));
        let text = serde_json::to_string(diagnostics).expect("JSON");
        assert!(text.starts_with(r#"{"ok":true,"elapsed_ms":"#), "{text}");
        assert!(text.ends_with(r#""limits":{"seconds":20.0,"bytes":536870912,"responses":50000,"building_keys":250000,"pending_bytes":16777216}}"#), "{text}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_held_report_or_both_query_slots_refuse_a_report_at_once() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, reader) = database("slots", 60);
    let ids = ["dtek-kyiv".to_string()];
    let refused = |reader: &McpReader| {
        let mut reason = None;
        let mut collect = |d: &Diagnostics| reason = d.limit_reason;
        let error =
            cached_building_stats(reader, &ids, true, Some(&mut collect)).expect_err("refused");
        assert_eq!(
            (error.class, error.message.as_str()),
            (BUILDING_STATS_UNAVAILABLE, CAPACITY_ERROR)
        );
        assert_eq!(reason, Some("capacity"));
    };
    let report = report_slot().expect("the report slot");
    assert!(report_slot().is_none());
    refused(&reader);
    drop(report);
    let one = query_slot().expect("a query slot");
    assert!(
        cached_building_stats(&reader, &ids, true, None).is_ok(),
        "one ordinary slot is left"
    );
    let two = query_slot().expect("the other query slot");
    refused(&reader);
    drop((one, two));
    assert!(cached_building_stats(&reader, &ids, false, None).is_ok());
    let _ = std::fs::remove_dir_all(dir);
}
