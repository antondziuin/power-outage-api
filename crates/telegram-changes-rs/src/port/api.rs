//! `app/telegram_changes.py`: durable change hints for an authenticated Telegram worker's own
//! subscriptions (GLOSSARY: change page, Telegram change interest).
//!
//! The functions take a rusqlite connection where the original takes a `sqlite3` connection
//! inside the caller's transaction. Values the original reads from SQLite and compares as Python
//! objects (`integration_meta` values, `sqlite_sequence.seq`) stay [`Cell`]s and are compared
//! with Python's rules (`!=`, `<`, `>` across int, float, str and bytes).

use change_signal_rs::port::api::ChangeSignal;
use integration_db_rs::port::api::PROVENANCE_EVENT;
use py_sqlite_rows::{Cell, fetchall};
use py_value::{PyError, PyInt};
use rusqlite::{Connection, ToSql};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// A result with the original's exception (`Class`, message).
pub type Result<T> = std::result::Result<T, PyError>;
/// The client's sources a store hands over (a Python set; its order never reaches a result).
pub type Sources = BTreeSet<String>;

/// `ADDRESS_WINDOW`: the most journal cursors one address page scans.
pub const ADDRESS_WINDOW: i64 = 2048;
/// `ADDRESS_PAGE`: the most address hints one page returns.
pub const ADDRESS_PAGE: usize = 128;
/// `CROSS_PROCESS_RECHECK` (0.4 s): the longest wait before a long poll reads SQLite again, for
/// commits of another process, which no change signal announces.
pub const CROSS_PROCESS_RECHECK: Duration = Duration::from_millis(400);
/// `INTEREST_SCHEMA`: the live interests of Telegram workers in personal subscriptions.
pub const INTEREST_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS integration_telegram_interests (
    client_id TEXT NOT NULL REFERENCES integration_clients(id) ON DELETE CASCADE,
    subscription_id INTEGER NOT NULL REFERENCES client_subscriptions(id) ON DELETE CASCADE,
    PRIMARY KEY(client_id,subscription_id)) WITHOUT ROWID";

/// One region hint (`dict(row)`): the latest snapshot of a source after the checkpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct RegionHint {
    pub source_id: Cell,
    pub snapshot_id: i64,
    pub committed_at: Cell,
}

/// One address hint (`dict(row)`): a journal event of a house the worker's users follow.
#[derive(Debug, Clone, PartialEq)]
pub struct AddressHint {
    pub cursor: i64,
    pub event_id: Cell,
    pub address_id: Cell,
    pub source_id: Cell,
    pub kind: Cell,
    pub revision: Cell,
    pub committed_at: Cell,
}

/// The dict `change_page` returns (keys in this order).
#[derive(Debug, Clone, PartialEq)]
pub struct ChangePage {
    pub regional_cursor: Cell,
    pub address_cursor: i64,
    pub epoch: Cell,
    pub reset: bool,
    pub regions: Vec<RegionHint>,
    pub addresses: Vec<AddressHint>,
}

/// What `change_page` needs of bot_api's `BotStore`.
pub trait ChangeStore {
    /// `store.context(client_id, token, scope, schedules=...)` (write=False): `body` on a read
    /// snapshot after the scope is authorized, with the client's sources.
    fn context<R, F>(
        &self,
        client: &str,
        token: &str,
        scope: &str,
        schedules: bool,
        body: F,
    ) -> Result<R>
    where
        F: FnOnce(&Connection, &Sources) -> Result<R>;

    /// `store.auth.authorize_mutation(conn, client_id, token, scope)`.
    fn authorize_mutation(
        &self,
        conn: &Connection,
        client: &str,
        token: &str,
        scope: &str,
    ) -> Result<()>;

    /// `store.db.change_signal`.
    fn change_signal(&self) -> &ChangeSignal;

    /// Where the page reads run (`asyncio.to_thread`): `spawn_blocking` by default; rust/app's
    /// core mode gives its tracked pool (routes plan 3.8).
    fn blocking(&self) -> blocking_pool::BlockingPool {
        blocking_pool::BlockingPool::default()
    }
}

/// What `wait_for_changes` needs of the Starlette request.
pub trait Disconnect {
    /// `await request.is_disconnected()`.
    fn is_disconnected(&self) -> impl Future<Output = bool> + Send;
}

fn sql_error(e: rusqlite::Error) -> PyError {
    py_sqlite::error(&e)
}

/// An INTEGER PRIMARY KEY cell (always an int).
fn key(cell: &Cell) -> i64 {
    if let Cell::Int(i) = cell { *i } else { 0 }
}

impl From<[Cell; 7]> for AddressHint {
    fn from([cursor, event_id, address_id, source_id, kind, revision, at]: [Cell; 7]) -> Self {
        let (cursor, committed_at) = (key(&cursor), at);
        AddressHint {
            cursor,
            event_id,
            address_id,
            source_id,
            kind,
            revision,
            committed_at,
        }
    }
}

/// `missing_interests` (telegram_changes.py:16): the ids without a live interest of the client,
/// in their order.
pub fn missing_interests(conn: &Connection, client: &str, ids: &[i64]) -> Result<Vec<i64>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = vec!["?"; ids.len()].join(",");
    let sql = format!(
        "SELECT subscription_id FROM integration_telegram_interests
        WHERE client_id=? AND subscription_id IN ({placeholders})"
    );
    let mut params: Vec<&dyn ToSql> = vec![&client];
    params.extend(ids.iter().map(|i| i as &dyn ToSql));
    let rows = fetchall::<1>(conn, &sql, params.as_slice(), sql_error)?;
    let tracked: HashSet<&Cell> = rows.iter().map(|[id]| id).collect();
    let mut missing = ids.to_vec();
    missing.retain(|i| !tracked.contains(&Cell::Int(*i)));
    Ok(missing)
}

/// `record_interests` (telegram_changes.py:25): `executemany` of the interest insert, which
/// skips subscriptions the user does not own (also one deleted meanwhile).
pub fn record_interests(conn: &Connection, client: &str, user: i64, ids: &[i64]) -> Result<()> {
    let sql = "INSERT OR IGNORE INTO integration_telegram_interests(client_id,subscription_id)
        SELECT ?,id FROM client_subscriptions WHERE user_id=? AND id=?";
    // CPython prepares the statement before it reads the first parameters.
    let mut stmt = conn.prepare(sql).map_err(sql_error)?;
    for id in ids {
        stmt.execute((client, user, id)).map_err(sql_error)?;
    }
    Ok(())
}

/// `address_page` (telegram_changes.py:31): up to [`ADDRESS_PAGE`] journal events after `after`
/// (within [`ADDRESS_WINDOW`] cursors, at most `head`) of the houses behind the client's live
/// interests and import bindings, and the cursor to continue from.
pub fn address_page(
    conn: &Connection,
    client: &str,
    sources: &Sources,
    after: i64,
    head: i64,
) -> Result<(Vec<AddressHint>, i64)> {
    if sources.is_empty() || after == head {
        return Ok((Vec::new(), head));
    }
    let end = head.min(after.saturating_add(ADDRESS_WINDOW));
    // Imports predate live interest registration. An installation that has never performed an
    // import has no legacy link table.
    let imports =
        "SELECT 1 FROM sqlite_schema WHERE type='table' AND name='integration_subscription_links'";
    let mut bindings = String::from(
        "SELECT subscription_id FROM integration_telegram_interests WHERE client_id=:client",
    );
    if !fetchall::<1>(conn, imports, [], sql_error)?.is_empty() {
        bindings += " UNION SELECT user_subscription_id FROM integration_subscription_links WHERE client_id=:client";
    }
    let names: Vec<String> = (0..sources.len()).map(|i| format!(":s{i}")).collect();
    let source_list = names.join(",");
    let sql = format!(
        "WITH bindings(id) AS ({bindings})
        SELECT e.cursor,e.event_id,e.address_id,e.source_id,e.kind,e.revision,e.occurred_at AS committed_at
        FROM integration_events e WHERE e.cursor>:after AND e.cursor<=:end
        AND e.kind<>:provenance_event AND e.address_id IN (
            SELECT ia.address_id FROM bindings b
            JOIN client_subscriptions cs ON cs.id=b.id AND cs.enabled=1
            JOIN client_users u ON u.id=cs.user_id AND u.enabled=1
            JOIN address_subscriptions a ON a.id=cs.address_subscription_id AND a.enabled=1 AND a.archived=0
            JOIN integration_addresses ia ON ia.source_id=a.source_id AND ia.settlement=a.settlement
                AND ia.street=a.street AND ia.building=a.building
            WHERE a.source_id IN ({source_list})
        ) ORDER BY e.cursor LIMIT :limit"
    );
    let limit = ADDRESS_PAGE as i64 + 1;
    let mut params: Vec<(&str, &dyn ToSql)> = vec![(":client", &client), (":after", &after)];
    params.extend([
        (":end", &end as &dyn ToSql),
        (":provenance_event", &PROVENANCE_EVENT),
    ]);
    params.push((":limit", &limit));
    for (name, source) in names.iter().zip(sources) {
        params.push((name, source));
    }
    let rows = fetchall::<7>(conn, &sql, params.as_slice(), sql_error)?;
    let cursor = match rows.get(ADDRESS_PAGE - 1) {
        Some(row) if rows.len() > ADDRESS_PAGE => key(&row[0]),
        _ => end,
    };
    let hints = rows.into_iter().take(ADDRESS_PAGE).map(AddressHint::from);
    Ok((hints.collect(), cursor))
}

fn lt(a: &Cell, b: &Cell) -> Result<bool> {
    Ok(a.py_cmp("<", b)? == Some(Ordering::Less))
}

fn gt(a: &Cell, b: &Cell) -> Result<bool> {
    Ok(a.py_cmp(">", b)? == Some(Ordering::Greater))
}

fn optional(value: Option<i64>) -> Cell {
    value.map_or(Cell::Null, Cell::Int)
}

/// `IntegrationStore._cursor(conn)` (integration_db.py:414): the journal's head, `int(seq)` of
/// its `sqlite_sequence` row, 0 without one.
fn journal_head(conn: &Connection) -> Result<i64> {
    let sql = "SELECT seq FROM sqlite_sequence WHERE name='integration_events'";
    match fetchall::<1>(conn, sql, [], sql_error)?
        .first()
        .map(|[seq]| seq.int())
    {
        None => Ok(0),
        Some(seq) => match seq? {
            PyInt::Small(i) => Ok(i),
            PyInt::Big(_) => Err(PyError::new(
                "OverflowError",
                "Python int too large to convert to SQLite INTEGER",
            )),
        },
    }
}

/// `change_page` (telegram_changes.py:60): one page of region and address hints after the
/// checkpoint, or a reset when the checkpoint is missing, from another feed epoch, ahead of the
/// heads or behind the journal's retention floor; and whether more address hints wait.
pub fn change_page(
    store: &impl ChangeStore,
    client: &str,
    token: &str,
    regional_after: &Cell,
    address_after: Option<i64>,
    expected_epoch: Option<i64>,
) -> Result<(ChangePage, bool)> {
    store.context(client, token, "states:read", true, |conn, sources| {
        store.authorize_mutation(conn, client, token, "users:read")?;
        let sql = "SELECT name,value FROM integration_meta WHERE name IN ('retention_floor','feed_epoch')";
        let meta_rows = fetchall::<2>(conn, sql, [], sql_error)?;
        // `dict(rows)[name]`: the last row of a name wins.
        let meta = |name: &str| {
            let row = meta_rows.iter().rev().find(|[n, _]| *n == Cell::Text(name.into()));
            row.map(|[_, value]| value).ok_or_else(|| PyError::new("KeyError", format!("'{name}'")))
        };
        let epoch = meta("feed_epoch")?.clone();
        let sql = "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='snapshots'),0)";
        let [region_head] = fetchall::<1>(conn, sql, [], sql_error)?.pop().unwrap_or([Cell::Int(0)]);
        let address_head = journal_head(conn)?;
        let after = optional(address_after);
        let reset = *regional_after == Cell::Null
            || optional(expected_epoch) != epoch
            || gt(regional_after, &region_head)?
            || lt(&after, meta("retention_floor")?)?
            || gt(&after, &Cell::Int(address_head))?;
        let (regional_cursor, address_cursor) = (region_head.clone(), address_head);
        let (regions, addresses) = (Vec::new(), Vec::new());
        let mut page = ChangePage { regional_cursor, address_cursor, epoch, reset, regions, addresses };
        if reset {
            return Ok((page, false));
        }
        if lt(regional_after, &region_head)? {
            // A wake refetches the latest customer view. Coalesce disconnected periods to one
            // latest hint per source, using the source/head index.
            let sql = "SELECT source_id,id AS snapshot_id,fetched_at AS committed_at FROM snapshots
                    WHERE source_id=? AND id>? ORDER BY id DESC LIMIT 1";
            for source in sources {
                let rows = fetchall::<3>(conn, sql, (source, regional_after), sql_error)?;
                if let Some([source_id, id, committed_at]) = rows.into_iter().next() {
                    let snapshot_id = key(&id);
                    page.regions.push(RegionHint { source_id, snapshot_id, committed_at });
                }
            }
            page.regions.sort_by_key(|row| row.snapshot_id);
        }
        // INFALLIBLE: a missing address_after failed the `<` above.
        let after = address_after.unwrap_or(address_head);
        (page.addresses, page.address_cursor) = address_page(conn, client, sources, after, address_head)?;
        let more = page.address_cursor < address_head;
        Ok((page, more))
    })
}

/// `wait_for_changes` (telegram_changes.py:86): the long poll. Reads a page in a worker thread
/// (registered on the change signal first, so a commit cannot fall between the read and the
/// wait) until it has hints, resets, the deadline passes or the client leaves; between empty
/// pages it waits for a local commit, at most [`CROSS_PROCESS_RECHECK`].
#[expect(clippy::too_many_arguments, reason = "the original's parameters")]
pub async fn wait_for_changes<S, R>(
    request: &R,
    store: &Arc<S>,
    client: &str,
    token: &str,
    mut regional_after: Cell,
    mut address_after: Option<i64>,
    epoch: Option<i64>,
    wait_seconds: i64,
) -> Result<ChangePage>
where
    S: ChangeStore + Send + Sync + 'static,
    R: Disconnect + Sync,
{
    // `None`: a deadline past what the clock can count, never reached.
    let deadline =
        Instant::now().checked_add(Duration::from_secs(wait_seconds.max(0).unsigned_abs()));
    loop {
        // Register before taking the SQLite read snapshot so a concurrent commit cannot fall
        // between the read and the wait. No transaction stays open.
        let listener = store.change_signal().listen();
        let listener =
            listener.map_err(|_| PyError::new("RuntimeError", "no running event loop"))?;
        let mut wake = listener.event();
        let pool = store.blocking();
        let (store, client, token) = (Arc::clone(store), client.to_string(), token.to_string());
        let checkpoint = regional_after.clone();
        let task = move || change_page(&*store, &client, &token, &checkpoint, address_after, epoch);
        let joined = pool.run(task).await;
        let (page, more) = joined.map_err(|e| PyError::new("RuntimeError", e.to_string()))??;
        let expired = deadline.is_some_and(|at| Instant::now() >= at);
        if page.reset || !page.regions.is_empty() || !page.addresses.is_empty() || expired {
            return Ok(page);
        }
        (regional_after, address_after) = (page.regional_cursor.clone(), Some(page.address_cursor));
        if request.is_disconnected().await {
            return Ok(page);
        }
        if !more {
            let left = |at: Instant| at.saturating_duration_since(Instant::now());
            let wait = deadline.map_or(CROSS_PROCESS_RECHECK, |at| {
                left(at).min(CROSS_PROCESS_RECHECK)
            });
            // A timeout only ends this wait.
            let _ = tokio::time::timeout(wait, wake.wait()).await;
        }
    }
}
