//! The typed API where the harness export does not reach: threads, the trait other units read
//! through, the observed connection lock and the change signal's wake-up.

use db_rs::port::api::{
    Catalog, ChangeQuery, Database, PollEnd, ReadDb, SnapshotRow, StreetQuery, system_clock,
};
use indexmap::IndexMap;
use py_value::PyValue;
use scraper_rs::port::api::Snapshot;
use std::path::PathBuf;
use std::sync::Arc;

fn folder(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("db-rs-api-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    path
}

fn text(s: &str) -> PyValue {
    PyValue::Str(s.to_string())
}

fn dict(items: &[(&str, PyValue)]) -> IndexMap<String, PyValue> {
    items
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

fn snapshot(minute: i64, status: &str) -> Snapshot {
    let hours = PyValue::Dict(dict(&[("1", text("yes")), ("2", text(status))]));
    let days = PyValue::Dict(dict(&[("1", hours)]));
    Snapshot {
        fetched_at: jiff::Timestamp::from_second(1_790_834_400 + 60 * minute).unwrap_or_default(),
        streets: vec!["B".into(), "A".into()],
        preset: dict(&[("data", PyValue::Dict(dict(&[("GPV1.1", days)])))]),
        fact: dict(&[("data", PyValue::Dict(IndexMap::new()))]),
        messages: PyValue::List(Vec::new()),
        flags: IndexMap::new(),
        current_week_day_index: PyValue::Null,
        source_update: text("01.10.2026 06:50"),
        address_catalog: PyValue::List(vec![text("A")]),
    }
}

fn open(name: &str) -> (PathBuf, Database) {
    let dir = folder(name);
    let db = Database::open(dir.join("power.db"), "dtek-kyiv");
    (dir, db.unwrap_or_else(|e| panic!("open: {e}")))
}

#[test]
fn database_is_shared_between_threads() {
    fn shared<T: Send + Sync>() {}
    shared::<Database>();
    let (dir, db) = open("threads");
    let db = Arc::new(db);
    let workers: Vec<_> = (0..4)
        .map(|i| {
            let scope = db.for_source(&format!("source-{i}"));
            std::thread::spawn(move || {
                for minute in 0..5 {
                    let status = if minute % 2 == 0 { "no" } else { "maybe" };
                    scope
                        .save_snapshot(&snapshot(minute, status), None, true)
                        .map(|r| r.snapshot_id)
                        .unwrap_or_else(|e| panic!("save: {e}"));
                }
                scope.stats().map(|s| (s.snapshots, s.changes))
            })
        })
        .collect();
    for worker in workers {
        let stats = worker.join().ok().and_then(Result::ok);
        // A baseline, then four schedule changes.
        assert_eq!(stats, Some((5, 5)));
    }
    let changes = db.for_source("source-0").changes(&ChangeQuery::default());
    assert_eq!(changes.map(|c| c.len()).ok(), Some(5));
    db.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn readers_of_other_units_use_the_trait() {
    let (dir, db) = open("trait");
    let catalog = Catalog::normalize(&PyValue::Dict(dict(&[(
        "streets",
        PyValue::List(vec![text("b"), text("a"), text("b")]),
    )])));
    let catalog = catalog.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(catalog.streets, ["a", "b"]);
    assert_eq!(db.save_catalog(&catalog, None).ok(), Some(1));
    let count = |conn: &rusqlite::Connection| {
        conn.query_row("SELECT COUNT(*) FROM streets", [], |r| r.get::<_, i64>(0))
    };
    assert_eq!(ReadDb::read(&db, count).ok(), Some(2));
    assert_eq!(ReadDb::snapshot_read(&db, count).ok(), Some(2));
    let rows = db.streets(&StreetQuery::default()).unwrap_or_default();
    assert_eq!(
        rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
        ["a", "b"]
    );
    // A failed read rolls its snapshot back and keeps the connection usable.
    let failed = ReadDb::snapshot_read(&db, |conn| conn.execute_batch("SELECT nothing"));
    assert!(failed.is_err());
    assert_eq!(
        ReadDb::read(&db, |conn| Ok(conn.is_autocommit())).ok(),
        Some(true)
    );
    db.close();
    let closed = ReadDb::read(&db, count).map_err(|e| e.to_string());
    assert!(closed.is_err_and(|e| e.contains("Cannot operate on a closed database.")));
    let closed = db.stats().map_err(|e| e.to_string());
    assert_eq!(
        closed.err().as_deref(),
        Some("ProgrammingError: Cannot operate on a closed database.")
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn commits_wake_listeners_only_for_new_snapshots() {
    let (dir, db) = open("signal");
    let runtime = tokio::runtime::Builder::new_current_thread().build();
    let runtime = runtime.unwrap_or_else(|e| panic!("{e}"));
    let _entered = runtime.enter();
    let woken = |write: &dyn Fn()| {
        let listener = db
            .change_signal()
            .listen()
            .unwrap_or_else(|e| panic!("{e}"));
        write();
        listener.event().is_set()
    };
    assert!(woken(&|| drop(db.save_snapshot(
        &snapshot(0, "no"),
        None,
        true
    ))));
    // The same content: no new row, nothing to wake.
    assert!(!woken(&|| drop(db.save_snapshot(
        &snapshot(1, "no"),
        None,
        true
    ))));
    assert!(!woken(&|| drop(db.record_poll_start())));
    let end = PollEnd {
        ok: true,
        snapshot_id: Some(1),
        ..PollEnd::default()
    };
    assert!(!woken(&|| drop(db.record_poll_end(1, &end))));
    // A scope shares the signal.
    let scope = db.for_source("dtek-odesa");
    assert!(woken(&|| drop(scope.save_snapshot(
        &snapshot(2, "no"),
        None,
        true
    ))));
    let last = db.recent_runs(1).unwrap_or_default();
    assert_eq!(
        last.first().map(|r| (r.ok, r.snapshot_id)),
        Some((1, Some(1)))
    );
    db.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn snapshot_data_reads_the_current_catalogue() {
    let dir = folder("data");
    let db = Database::open_with(dir.join("nested/power.db"), "dtek-kyiv", system_clock());
    let db = db.unwrap_or_else(|e| panic!("{e}"));
    let saved = db.save_snapshot(&snapshot(0, "no"), Some("<html/>"), true);
    assert_eq!(saved.as_ref().map(|r| r.catalog_changed).ok(), Some(true));
    let row: Option<SnapshotRow> = db.latest_snapshot().unwrap_or_default();
    let row = row.unwrap_or_else(|| panic!("no snapshot"));
    assert_eq!(
        (row.raw_html.as_deref(), row.fetched_at.as_str()),
        (Some("<html/>"), "2026-10-01T06:00:00+00:00")
    );
    let data = db
        .snapshot_data(&row, true)
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(data.streets, ["A", "B"]);
    assert_eq!(
        data.preset.get("address_catalog"),
        Some(&PyValue::List(vec![text("A")]))
    );
    let bare = db
        .snapshot_data(&row, false)
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(bare.streets.is_empty() && !bare.preset.contains_key("address_catalog"));
    let other = db
        .for_source("dtek-odesa")
        .snapshot_data(&row, true)
        .map_err(|e| e.to_string());
    assert_eq!(other.err().as_deref(), Some("KeyError: 1"));
    db.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_observed_database_reports_its_lock() {
    use db_lock_rs::port::api::{observe_database, samples};
    let dir = folder("observed");
    let path = dir.join("power.db");
    observe_database(Some(path.clone()));
    let db = Database::open(&path, "dtek-kyiv").unwrap_or_else(|e| panic!("{e}"));
    let held = db.read(|_| Ok(samples().iter().any(|s| s.owner.is_some())));
    observe_database(None);
    assert_eq!(held.ok(), Some(true));
    assert!(samples().iter().all(|s| s.owner.is_none()));
    db.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_panic_inside_a_transaction_rolls_it_back() {
    let (dir, db) = open("panic");
    for _ in 0..2 {
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = db.transaction(|_| -> Result<(), py_value::PyError> { panic!("inside") });
        }));
        assert!(unwound.is_err());
        let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = db.snapshot_read(|_| -> Result<(), py_value::PyError> { panic!("inside") });
        }));
        assert!(read.is_err());
    }
    // The connection is outside any transaction again: writes and snapshot reads work.
    assert!(db.record_poll_start().is_ok());
    assert!(db.save_snapshot(&snapshot(0, "no"), None, true).is_ok());
    assert!(db.snapshot_read(|_| Ok(())).is_ok());
    db.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn keys_python_cannot_order_are_its_type_error() {
    let (dir, db) = open("mixed");
    let saved = db.save_snapshot(&snapshot(0, "no"), None, true);
    assert!(saved.is_ok());
    let mut mixed: Vec<PyValue> = (0..15).map(|i| text(&format!("s{i}"))).collect();
    mixed.extend((0..15).map(|i| PyValue::Int(py_value::PyInt::Small(i))));
    for turn in 0..30 {
        mixed.rotate_left(7);
        mixed.swap(turn % 30, (turn * 11 + 3) % 30);
        let mut page = snapshot(turn as i64 + 1, "no");
        page.preset
            .insert("data".into(), PyValue::List(mixed.clone()));
        let failed = db.save_snapshot(&page, None, true).map_err(|e| e.class);
        assert_eq!(failed.err(), Some("TypeError"));
    }
    // Every failed save rolled back: the next one is ordinary.
    assert!(db.record_poll_start().is_ok());
    assert!(db.save_snapshot(&snapshot(40, "maybe"), None, true).is_ok());
    db.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_read_only_database_reads_what_the_writer_committed_and_writes_nothing() {
    let (dir, writer) = open("read-only");
    let path = dir.join("power.db");
    assert!(writer.save_snapshot(&snapshot(0, "no"), None, true).is_ok());
    let reader = Database::open_read_only(&path, "dtek-kyiv").unwrap_or_else(|e| panic!("{e}"));
    let latest = |db: &Database| db.latest_snapshot_id();
    assert_eq!(latest(&reader).ok(), latest(&writer).ok());
    assert!(latest(&reader).ok().flatten().is_some());
    // A commit of the writer is seen by the reader.
    assert!(
        writer
            .save_snapshot(&snapshot(1, "yes"), None, true)
            .is_ok()
    );
    assert_eq!(latest(&reader).ok(), latest(&writer).ok());
    // Scopes share the read-only connection; every write fails.
    let scope = reader.for_source("dtek-odesa");
    assert_eq!(
        scope.record_poll_start().map_err(|e| e.class).err(),
        Some("OperationalError")
    );
    assert!(reader.record_poll_start().is_err());
    assert!(scope.snapshot_read(|_| Ok(())).is_ok());
    // A file that does not exist is not created.
    let missing = dir.join("missing.db");
    assert!(Database::open_read_only(&missing, "dtek-kyiv").is_err());
    assert!(!missing.exists());
    reader.close();
    writer.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn decompress_enforces_streaming_size_limit_and_rejects_bombs() {
    use db_rs::port::api::{MAX_DECOMPRESSED_BYTES, decompress, decompress_bounded};
    use zlib_rs::{Deflate, DeflateConfig, DeflateFlush};

    fn compress_zeros(len: usize) -> Vec<u8> {
        let mut deflate = Deflate::new_with_config(DeflateConfig::new(9));
        let chunk = vec![0u8; 64 * 1024];
        let mut out = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut remaining = len;
        loop {
            let take = remaining.min(chunk.len());
            let flush = if remaining == take {
                DeflateFlush::Finish
            } else {
                DeflateFlush::NoFlush
            };
            let mut slice = &chunk[..take];
            remaining -= take;
            loop {
                let (in_before, out_before) = (deflate.total_in(), deflate.total_out());
                let status = deflate.compress(slice, &mut buf, flush).expect("deflate");
                let used = usize::try_from(deflate.total_in() - in_before).expect("used");
                let made = usize::try_from(deflate.total_out() - out_before).expect("made");
                slice = &slice[used..];
                out.extend_from_slice(&buf[..made]);
                if matches!(status, zlib_rs::Status::StreamEnd) {
                    return out;
                }
                if slice.is_empty() && flush == DeflateFlush::NoFlush {
                    break;
                }
            }
        }
    }

    // Empty stream succeeds at 0-byte limit; 1-byte stream fails at 0-byte limit.
    assert!(
        decompress_bounded(&compress_zeros(0), 0)
            .unwrap()
            .is_empty()
    );
    let err0 = decompress_bounded(&compress_zeros(1), 0).unwrap_err();
    assert_eq!(err0.class, "error");
    assert!(err0.message.contains("maximum size of 0 bytes"));

    // Exact 64 KiB chunk boundary succeeds, 64 KiB + 1 byte is rejected without over-allocating.
    let exact_chunk = compress_zeros(65_536);
    assert_eq!(
        decompress_bounded(&exact_chunk, 65_536).unwrap().len(),
        65_536
    );
    let over_chunk = compress_zeros(65_537);
    let err_chunk = decompress_bounded(&over_chunk, 65_536).unwrap_err();
    assert_eq!(err_chunk.class, "error");
    assert!(err_chunk.message.contains("maximum size of 65536 bytes"));

    // Trailing garbage after a valid stream within the limit is still ignored (CPython parity).
    let mut with_trailing = compress_zeros(16);
    with_trailing.extend_from_slice(b"trailing-bytes");
    assert_eq!(decompress_bounded(&with_trailing, 16).unwrap().len(), 16);

    // A 33 MiB decompression bomb (~33 KiB compressed) is rejected at the default 32 MiB cap.
    let bomb = compress_zeros(MAX_DECOMPRESSED_BYTES + 1);
    assert!(bomb.len() < 128 * 1024, "bomb should compress tightly");
    let err_bomb = decompress(&bomb).unwrap_err();
    assert_eq!(err_bomb.class, "error");
    assert!(
        err_bomb
            .message
            .contains(&format!("maximum size of {MAX_DECOMPRESSED_BYTES} bytes"))
    );
}
