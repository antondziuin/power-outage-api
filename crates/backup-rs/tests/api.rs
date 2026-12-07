//! The Rust API with the original's own seams (`Probes::default()`), against what
//! app/backup.py does (tests/test_backup.py scenarios), and the helpers' Python semantics.

use std::path::PathBuf;
use std::sync::Arc;

use backup_rs::port::api::{
    BackupService, BackupSettings, Probes, auto_copies, backup_sqlite, drop_count, utc_stamp,
};
use indexmap::IndexMap;
use rusqlite::Connection;

fn folder(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("backup-rs-api-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn live_database(path: &std::path::Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))
        .unwrap();
    conn.execute_batch(
        "CREATE TABLE integration_meta(name TEXT PRIMARY KEY, value INTEGER NOT NULL);
         INSERT INTO integration_meta VALUES('feed_epoch', 7);
         CREATE TABLE removed(v BLOB);
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<99)
         INSERT INTO removed SELECT zeroblob(4000) FROM n;
         DELETE FROM removed;",
    )
    .unwrap();
    conn
}

#[test]
fn online_copies_are_compact_checked_and_get_a_new_feed_epoch() {
    let dir = folder("copy");
    let source = dir.join("dtek.db");
    let live = live_database(&source);
    for (name, compress) in [("dtek-auto-1.db", false), ("dtek-auto-1.db.gz", true)] {
        let target = dir.join(name);
        backup_sqlite(&source, &target, compress, 1, &Probes::default()).unwrap();
        let bytes = std::fs::read(&target).unwrap();
        let db = if compress {
            assert_eq!(&bytes[..10], &[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 4, 0xff]);
            let mut plain = Vec::new();
            std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&bytes[..]), &mut plain)
                .unwrap();
            let path = dir.join("unpacked.db");
            std::fs::write(&path, plain).unwrap();
            path
        } else {
            target.clone()
        };
        let copy = Connection::open(&db).unwrap();
        let epoch: i64 = copy
            .query_row("SELECT value FROM integration_meta", [], |r| r.get(0))
            .unwrap();
        let free: i64 = copy
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap();
        assert!(epoch != 7 && epoch % 2 == 1 && free == 0);
    }
    let names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(
        names.iter().all(|n| !n.to_string_lossy().contains(".tmp")),
        "{names:?}"
    );
    drop(live);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_service_copies_due_databases_in_the_background_and_stops() {
    let dir = folder("service");
    let source = dir.join("kd.db");
    drop(live_database(&source));
    let settings = BackupSettings {
        backup_dir: dir.join("backups"),
        backup_interval_hours: 24.0,
        backup_keep: 2,
        backup_compress: true,
        backup_gzip_level: None,
    };
    let databases = IndexMap::from([("kd".to_string(), source.display().to_string())]);
    let service = Arc::new(BackupService::new(settings, databases, Probes::default()));
    service.start();
    for _ in 0..200 {
        if !auto_copies(&dir.join("backups"), "kd").unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    service.stop().await;
    assert_eq!(auto_copies(&dir.join("backups"), "kd").unwrap().len(), 1);
    assert_eq!(*service.last_error.lock().unwrap(), None);
    assert!(!service.due("kd", None).unwrap());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn stamps_and_rotation_follow_python() {
    // datetime.fromtimestamp(t, timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    assert_eq!(
        utc_stamp(1_793_836_800.5).as_deref(),
        Some("20261105T000000Z")
    );
    assert_eq!(
        utc_stamp(1_793_836_800.999_999_9).as_deref(),
        Some("20261105T000001Z")
    );
    assert_eq!(
        utc_stamp(951_782_400.0).as_deref(),
        Some("20000229T000000Z")
    );
    if cfg!(windows) {
        assert_eq!(utc_stamp(-43_201.0), None);
        assert_eq!(utc_stamp(32_536_850_400.0), None);
    }
    // len(list(range(5))[:-keep]) for keep in -7..=7
    let expected = [5, 5, 5, 4, 3, 2, 1, 0, 4, 3, 2, 1, 0, 0, 0];
    let actual: Vec<usize> = (-7..=7).map(|keep| drop_count(5, keep)).collect();
    assert_eq!(actual, expected);
}
