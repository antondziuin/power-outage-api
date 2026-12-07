//! The door's own read-only connection to the original's database (ADR-013: the original stays
//! the only writer; WAL lets this reader see its commits), with the SQL of the `app/db.py` reads
//! the seven routes make: `latest_snapshot`, `snapshot`, `current_catalog`, `streets`,
//! `count_streets`, `changes` and `snapshots_between`.
//!
//! `sqlite3` decodes every TEXT of a row when it fetches it: a TEXT that is not UTF-8 makes the
//! read raise, the original's 500, so the reader returns [`Fallback`] for it, and for any SQLite
//! error. Every other value keeps its SQLite type ([`Cell`]), as `sqlite3.Row` hands it over.

use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use indexmap::IndexMap;
use public_data_rs::port::api::Fallback;
use rusqlite::types::{Value as Cell, ValueRef};
use rusqlite::{Connection, OpenFlags, Params};

/// `sqlite3.connect`'s default `timeout` (5 s): how long a read waits for a lock.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// One fetched row, by column name, in the table's column order.
pub type Row = IndexMap<String, Cell>;

/// One read-only connection, shared by every source as the original shares its own.
#[derive(Debug)]
pub struct Store {
    conn: Mutex<Connection>,
}

fn sqlite(_: rusqlite::Error) -> Fallback {
    Fallback("a SQLite error")
}

/// A column of a row in [`Row`]; a missing column is `sqlite3.Row`'s `IndexError`.
pub fn column<'a>(row: &'a Row, name: &str) -> Result<&'a Cell, Fallback> {
    row.get(name)
        .ok_or(Fallback("a column the table does not have"))
}

/// `str.split`-able text and Python truthiness of a cell: what `bool(r["changed"])` and
/// `(r["entity"] or "")` see.
pub fn truthy(cell: &Cell) -> bool {
    match cell {
        Cell::Null => false,
        Cell::Integer(i) => *i != 0,
        Cell::Real(x) => *x != 0.0,
        Cell::Text(t) => !t.is_empty(),
        Cell::Blob(b) => !b.is_empty(),
    }
}

fn fetch(row: &rusqlite::Row<'_>) -> Result<Row, Fallback> {
    let statement = row.as_ref();
    let mut out = Row::with_capacity(statement.column_count());
    for at in 0..statement.column_count() {
        let name = statement.column_name(at).map_err(sqlite)?.to_string();
        let cell = match row.get_ref(at).map_err(sqlite)? {
            ValueRef::Text(t) => match std::str::from_utf8(t) {
                Ok(text) => Cell::Text(text.to_string()),
                Err(_) => return Err(Fallback("TEXT that is not UTF-8")),
            },
            other => Cell::from(other),
        };
        out.insert(name, cell);
    }
    Ok(out)
}

impl Store {
    /// Opens `path` read-only. The original created the file and its schema at import, before
    /// the door opens it (ADR-025 start order).
    pub fn open(path: &Path) -> Result<Store, String> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags).map_err(|e| e.to_string())?;
        conn.busy_timeout(BUSY_TIMEOUT).map_err(|e| e.to_string())?;
        Ok(Store {
            conn: Mutex::new(conn),
        })
    }

    /// `list(conn.execute(sql, args))`: every row fetched, as `db.read()` does.
    fn rows(&self, sql: &str, args: impl Params) -> Result<Vec<Row>, Fallback> {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let mut statement = conn.prepare(sql).map_err(sqlite)?;
        let mut rows = statement.query(args).map_err(sqlite)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(sqlite)? {
            out.push(fetch(row)?);
        }
        Ok(out)
    }

    /// `.fetchone()` of a query that gives at most one row (a key or `LIMIT 1`).
    fn one(&self, sql: &str, args: impl Params) -> Result<Option<Row>, Fallback> {
        Ok(self.rows(sql, args)?.into_iter().next())
    }

    /// `latest_snapshot()`.
    pub fn latest_snapshot(&self, source_id: &str) -> Result<Option<Row>, Fallback> {
        self.one(
            "SELECT * FROM snapshots WHERE source_id = ? ORDER BY id DESC LIMIT 1",
            [source_id],
        )
    }

    /// `snapshot(snapshot_id)`.
    pub fn snapshot(&self, snapshot_id: i64, source_id: &str) -> Result<Option<Row>, Fallback> {
        self.one(
            "SELECT * FROM snapshots WHERE id = ? AND source_id = ?",
            rusqlite::params![snapshot_id, source_id],
        )
    }

    /// The row `current_catalog()` reads: `revision` and `data`.
    pub fn catalog(&self, source_id: &str) -> Result<Option<Row>, Fallback> {
        self.one(
            "SELECT revision,data FROM source_catalogs WHERE source_id=?",
            [source_id],
        )
    }

    /// `_streets_filter(q, active_only=True)`.
    fn streets_filter(source_id: &str, q: Option<&str>) -> (String, Vec<Cell>) {
        let mut sql = " FROM streets WHERE source_id = ? AND active = 1".to_string();
        let mut args = vec![Cell::Text(source_id.to_string())];
        if let Some(q) = q.filter(|q| !q.is_empty()) {
            sql.push_str(" AND name LIKE ? ESCAPE '\\'");
            args.push(Cell::Text(format!(
                "%{}%",
                db_rs::port::api::escape_like(q)
            )));
        }
        (sql, args)
    }

    /// `streets(q=q, limit=limit, offset=offset)`.
    pub fn streets(
        &self,
        source_id: &str,
        q: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Row>, Fallback> {
        let (filter, mut args) = Store::streets_filter(source_id, q);
        args.extend([Cell::Integer(limit), Cell::Integer(offset)]);
        self.rows(
            &format!("SELECT *{filter} ORDER BY name LIMIT ? OFFSET ?"),
            rusqlite::params_from_iter(args),
        )
    }

    /// `count_streets(q=q)`: `int(fetchone()[0])` of `COUNT(*)`.
    pub fn count_streets(&self, source_id: &str, q: Option<&str>) -> Result<i64, Fallback> {
        let (filter, args) = Store::streets_filter(source_id, q);
        let rows = self.rows(
            &format!("SELECT COUNT(*){filter}"),
            rusqlite::params_from_iter(args),
        )?;
        match rows.first().and_then(|row| row.get_index(0)) {
            Some((_, Cell::Integer(count))) => Ok(*count),
            _ => Err(Fallback("a count that is not an integer")),
        }
    }

    /// `changes(section=..., entity=..., entity_pattern=..., since=..., limit=...)`.
    pub fn changes(&self, source_id: &str, filter: &Changes<'_>) -> Result<Vec<Row>, Fallback> {
        let mut sql = "SELECT * FROM changes WHERE source_id = ?".to_string();
        let mut args = vec![Cell::Text(source_id.to_string())];
        if let Some(section) = filter.section.filter(|s| !s.is_empty()) {
            sql.push_str(" AND section = ?");
            args.push(Cell::Text(section.to_string()));
        }
        if let Some(pattern) = filter.entity_pattern.as_deref().filter(|p| !p.is_empty()) {
            sql.push_str(" AND entity LIKE ? ESCAPE '\\'");
            args.push(Cell::Text(pattern.to_string()));
        } else if let Some(entity) = filter.entity.filter(|e| !e.is_empty()) {
            sql.push_str(" AND entity LIKE ? ESCAPE '\\'");
            args.push(Cell::Text(format!(
                "%{}%",
                db_rs::port::api::escape_like(entity)
            )));
        }
        if let Some(since) = filter.since.as_deref().filter(|s| !s.is_empty()) {
            sql.push_str(" AND detected_at >= ?");
            args.push(Cell::Text(since.to_string()));
        }
        sql.push_str(" ORDER BY id DESC LIMIT ?");
        args.push(Cell::Integer(filter.limit));
        self.rows(&sql, rusqlite::params_from_iter(args))
    }

    /// `snapshots_between(since, limit=limit)`.
    pub fn snapshots_between(
        &self,
        source_id: &str,
        since: &str,
        limit: i64,
    ) -> Result<Vec<Row>, Fallback> {
        self.rows(
            "SELECT * FROM snapshots WHERE source_id = ? AND fetched_at >= ? ORDER BY id DESC LIMIT ?",
            rusqlite::params![source_id, since, limit],
        )
    }
}

/// The arguments of `Database.changes`.
#[derive(Debug, Default)]
pub struct Changes<'a> {
    pub section: Option<&'a str>,
    /// A substring of the entity (`/api/v1/changes`).
    pub entity: Option<&'a str>,
    /// An exact LIKE pattern (`entity_pattern`), which wins over `entity`.
    pub entity_pattern: Option<String>,
    pub since: Option<String>,
    pub limit: i64,
}
