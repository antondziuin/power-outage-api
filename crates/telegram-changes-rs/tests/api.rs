//! The typed API on paths the recorded script cases reach only through the scripted request: a
//! long poll woken by a commit of another task while it waits, a long poll that ends at its
//! deadline, and the checks before any SQL runs. The store is the smallest `ChangeStore`: every
//! scope is allowed and the sources are fixed.

use change_signal_rs::port::api::ChangeSignal;
use db_rs::port::api::{DEFAULT_SOURCE, Database};
use py_sqlite_rows::Cell;
use py_value::PyError;
use rusqlite::Connection;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use telegram_changes_rs::port::api::{self, ChangeStore, Disconnect};

struct Store {
    db: Arc<Database>,
    sources: BTreeSet<String>,
}

impl ChangeStore for Store {
    fn context<R, F>(
        &self,
        _client_id: &str,
        _token: &str,
        _scope: &str,
        _schedules: bool,
        body: F,
    ) -> Result<R, PyError>
    where
        F: FnOnce(&Connection, &BTreeSet<String>) -> Result<R, PyError>,
    {
        self.db.snapshot_read(|conn| body(conn, &self.sources))
    }

    fn authorize_mutation(&self, _: &Connection, _: &str, _: &str, _: &str) -> Result<(), PyError> {
        Ok(())
    }

    fn change_signal(&self) -> &ChangeSignal {
        self.db.change_signal()
    }
}

struct Connected;

impl Disconnect for Connected {
    async fn is_disconnected(&self) -> bool {
        false
    }
}

const FIXTURE: &str = "
CREATE TABLE integration_meta (name TEXT PRIMARY KEY, value INTEGER NOT NULL);
INSERT INTO integration_meta VALUES('retention_floor',0),('feed_epoch',5);
CREATE TABLE integration_events (cursor INTEGER PRIMARY KEY AUTOINCREMENT, event_id TEXT NOT NULL UNIQUE,
    address_id TEXT NOT NULL, source_id TEXT NOT NULL, kind TEXT NOT NULL, revision INTEGER NOT NULL,
    occurred_at TEXT NOT NULL, payload_json TEXT NOT NULL);
INSERT INTO snapshots(id,source_id,fetched_at,content_hash,streets_json,preset_json,fact_json,messages_json,
    flags_json) VALUES(1,'dtek-kyiv','t0','h','{}','{}','{}','{}','{}');
";

fn store(name: &str) -> (Arc<Store>, std::path::PathBuf) {
    let folder = std::env::temp_dir().join(format!(
        "telegram-changes-api-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&folder);
    let db = Database::open(folder.join("power.db"), DEFAULT_SOURCE).expect("database");
    db.transaction(|conn| {
        conn.execute_batch(FIXTURE)
            .map_err(|e| py_sqlite::error(&e))
    })
    .expect("fixture");
    let sources = BTreeSet::from(["dtek-kyiv".to_string()]);
    (
        Arc::new(Store {
            db: Arc::new(db),
            sources,
        }),
        folder,
    )
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_time()
        .build()
        .expect("runtime")
}

#[test]
fn a_local_commit_wakes_the_wait_before_the_recheck() {
    let (store, folder) = store("wake");
    let rt = runtime();
    let started = Instant::now();
    let page = rt.block_on(async {
        let writer = Arc::clone(&store);
        let wait = api::wait_for_changes(&Connected, &store, "c", "t", Cell::Int(1), Some(0), Some(5), 20);
        let write = async move {
            // Wait until the long poll listens, then commit a snapshot and signal it.
            while writer.db.change_signal().listener_count() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            writer
                .db
                .transaction(|conn| {
                    conn.execute(
                        "INSERT INTO snapshots(id,source_id,fetched_at,content_hash,streets_json,preset_json,\
                         fact_json,messages_json,flags_json) VALUES(2,'dtek-kyiv','t1','h','{}','{}','{}','{}','{}')",
                        [],
                    )
                    .map_err(|e| py_sqlite::error(&e))?;
                    writer.db.change_signal().pending.store(true, Ordering::SeqCst);
                    Ok(())
                })
                .expect("write");
        };
        let (page, ()) = tokio::join!(wait, write);
        page
    });
    let page = page.expect("page");
    assert!(!page.reset);
    assert_eq!(page.regional_cursor, Cell::Int(2));
    assert_eq!(page.regions.len(), 1);
    assert_eq!(page.regions[0].snapshot_id, 2);
    assert_eq!(page.regions[0].committed_at, Cell::Text("t1".into()));
    // The first recheck of the original would come after 0.4 s; the wake ends the wait sooner,
    // and no listener stays registered.
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(store.db.change_signal().listener_count(), 0);
    store.db.close();
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn an_empty_feed_returns_at_the_deadline() {
    let (store, folder) = store("deadline");
    let rt = runtime();
    let started = Instant::now();
    let page = rt
        .block_on(api::wait_for_changes(
            &Connected,
            &store,
            "c",
            "t",
            Cell::Int(1),
            Some(0),
            Some(5),
            1,
        ))
        .expect("page");
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_secs(1), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    assert!(!page.reset && page.regions.is_empty() && page.addresses.is_empty());
    assert_eq!((page.address_cursor, page.epoch), (0, Cell::Int(5)));
    store.db.close();
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn empty_inputs_run_no_sql() {
    // No table exists on this connection: these return before any statement.
    let conn = Connection::open_in_memory().expect("connection");
    assert_eq!(api::missing_interests(&conn, "c", &[]), Ok(Vec::new()));
    assert_eq!(
        api::address_page(&conn, "c", &BTreeSet::new(), 0, 7),
        Ok((Vec::new(), 7))
    );
    let sources = BTreeSet::from(["x".to_string()]);
    assert_eq!(
        api::address_page(&conn, "c", &sources, 7, 7),
        Ok((Vec::new(), 7))
    );
    let error = api::record_interests(&conn, "c", 1, &[]).expect_err("prepared before the loop");
    assert_eq!(
        (error.class, error.message.as_str()),
        (
            "OperationalError",
            "no such table: integration_telegram_interests"
        )
    );
}
