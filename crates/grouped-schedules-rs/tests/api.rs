//! The Rust API over a database written by db-rs (`Database::save_snapshot`, as
//! tests/test_grouped_schedules.py writes it with app.db), and what the recorded cases cannot
//! carry: values nested deeper than rust-anything's JSON reader takes.

use db_rs::port::api::Database;
use grouped_schedules_rs::port::api::{self, GroupVersion};
use py_value::{PyValue, loads};
use scraper_rs::port::api::Snapshot;

const SOURCE: &str = "dtek-kyiv";
const OTHER: &str = "dtek-odesa";
const GROUP: &str = "GPV1.1";
const DAY: &str = "1790802000";

fn dict(text: &str) -> indexmap::IndexMap<String, PyValue> {
    loads(text)
        .ok()
        .and_then(|v| v.into_dict().ok())
        .expect("a dict")
}

/// tests/test_grouped_schedules.py `save_snapshot(database, minute, hours)`.
fn save(db: &Database, minute: i64, hours: &str) -> i64 {
    let fetched_at: jiff::Timestamp = "2026-10-01T06:00:00Z".parse().expect("time");
    let snapshot = Snapshot {
        fetched_at: fetched_at + jiff::SignedDuration::from_mins(minute),
        streets: Vec::new(),
        fact: dict(&format!(
            r#"{{"data": {{"{DAY}": {hours}}}, "today": {DAY}}}"#
        )),
        preset: dict(&format!(
            r#"{{"data": {{}}, "sch_names": {{"{GROUP}": "Черга 1.1"}},
            "time_zone": {{"1": ["00-01", "00:00", "01:00"]}},
            "time_type": {{"yes": "Світло є", "no": "Світла немає"}}}}"#
        )),
        messages: PyValue::List(Vec::new()),
        flags: dict("{}"),
        current_week_day_index: PyValue::Null,
        source_update: PyValue::Str(format!("01.10.2026 06:{minute:02}")),
        address_catalog: PyValue::Null,
    };
    db.save_snapshot(&snapshot, None, false)
        .expect("saved")
        .snapshot_id
}

fn versions(events: &[GroupVersion]) -> Vec<(String, i64)> {
    events
        .iter()
        .map(|e| (e.group.clone(), e.version))
        .collect()
}

#[test]
fn bootstrap_and_pages_stay_inside_source() {
    let now = jiff::Timestamp::now();
    let database = Database::open(":memory:", SOURCE).expect("open");
    let other = database.for_source(OTHER);
    database
        .snapshot_read(|conn| {
            assert!(api::current_groups(conn, SOURCE, now)?.1.is_empty());
            assert_eq!(api::group_changes(conn, SOURCE, 0, 1, now)?.0, 0);
            Ok(())
        })
        .expect("empty");
    let first = save(
        &database,
        1,
        r#"{"GPV2.1": {"1": "no"}, "GPV1.1": {"1": "yes"}}"#,
    );
    let foreign = save(&other, 2, r#"{"GPV1.1": {"1": "maybe"}}"#);
    let next = save(
        &database,
        3,
        r#"{"GPV2.1": {"1": "no"}, "GPV1.1": {"1": "no"}}"#,
    );
    database
        .snapshot_read(|conn| {
            let (cursor, groups) = api::current_groups(conn, SOURCE, now)?;
            assert_eq!(cursor, next);
            let seen: Vec<_> = groups
                .iter()
                .map(|g| (g.group.as_str(), g.version))
                .collect();
            assert_eq!(seen, [(GROUP, next), ("GPV2.1", next)]);
            let day = groups[0]
                .entry
                .schedule
                .get("days")
                .and_then(|d| d.get(DAY));
            let expected = loads(r#"{"date": "2026-10-01", "hours": {"1": "no"}}"#).ok();
            assert!(py_ops::py_eq(day.expect("day"), &expected.expect("value")));
            assert_eq!(api::current_groups(conn, OTHER, now)?.0, foreign);
            let (cursor, more, events) = api::group_changes(conn, SOURCE, 0, 1, now)?;
            assert_eq!((cursor, more), (first, true));
            assert_eq!(
                versions(&events),
                [(GROUP.into(), first), ("GPV2.1".into(), first)]
            );
            let (cursor, more, events) = api::group_changes(conn, SOURCE, foreign, 1, now)?;
            assert_eq!((cursor, more), (next, false));
            assert_eq!(versions(&events), [(GROUP.into(), next)]);
            Ok(())
        })
        .expect("pages");
    for limit in [0, 101, -1] {
        let refused = database.read(|conn| api::group_changes(conn, SOURCE, 0, limit, now));
        assert_eq!(
            refused.err().map(|e| e.to_string()).as_deref(),
            Some("ValueError: Invalid grouped schedule page size")
        );
    }
}

#[test]
fn page_size_takes_only_ints_in_range() {
    let refused = [
        PyValue::Bool(true),
        PyValue::Float(1.0),
        PyValue::Str("1".into()),
        PyValue::Null,
    ];
    for value in refused {
        assert!(api::page_size(&value).is_err());
    }
    assert_eq!(api::page_size(&loads("100").expect("int")).ok(), Some(100));
}

/// Hours nested 600 levels deep: `deepcopy` in the original raises RecursionError from about
/// 495 levels (README, Limits); the port returns the copy. rust-anything cannot record such
/// values (its JSON reader stops at 128 levels), so this test states the port's side only.
#[test]
fn deep_hours_are_copied() {
    let run = || {
        let mut hours = String::from("\"yes\"");
        for _ in 0..600 {
            hours = format!(r#"{{"x": {hours}}}"#);
        }
        let fact = loads(&format!(
            r#"{{"data": {{"{DAY}": {{"{GROUP}": {{"1": {hours}}}}}}}}}"#
        ));
        let preset = loads(r#"{"data": {}}"#).expect("preset");
        let at = PyValue::Null;
        let groups = api::snapshot_groups(
            &fact.expect("fact"),
            &preset,
            &at,
            &at,
            jiff::Timestamp::now(),
        );
        let groups = groups.expect("no error").expect("complete");
        let copied = groups[GROUP].schedule.get("days").and_then(|d| d.get(DAY));
        let copied = copied.and_then(|d| d.get("hours")).and_then(|h| h.get("1"));
        assert!(py_value::bridge::deeper_than(copied.expect("hours"), 600));
    };
    let worker = std::thread::Builder::new().stack_size(2 << 20).spawn(run);
    worker.expect("thread").join().expect("deep copy");
}
