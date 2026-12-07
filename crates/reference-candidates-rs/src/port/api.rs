//! The Rust API of `reference_candidates.py`: the indexed selection of addresses whose
//! materialized reference may need refreshing (GLOSSARY: `AddressId`, `GroupOverride`, the Kyiv
//! group lookup cache). The SQL text is the original's, byte for byte.

use rusqlite::Connection;
use rusqlite::types::Value;
use std::sync::Mutex;

/// `REFERENCE_PAGE_SIZE` (reference_candidates.py:4).
pub const REFERENCE_PAGE_SIZE: i64 = 128;
/// `REFERENCE_HINT_TABLES` (reference_candidates.py:5).
pub const REFERENCE_HINT_TABLES: [&str; 2] =
    ["address_group_lookup_cache", "address_group_overrides"];
/// The table whose rows are keyed by `rowid` across all the given sources.
pub const FALLBACK_TABLE: &str = "integration_schedule_fallbacks";

/// `ValueError("Unknown reference table or scope")` (reference_candidates.py:23).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownReferenceTable;

impl std::fmt::Display for UnknownReferenceTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Unknown reference table or scope")
    }
}

/// `reference_candidate_page(table, sources, after, through, limit)` (reference_candidates.py:8):
/// the SQL of one bounded page driven from the hint/reference table, and its parameters
/// (`params`, then `through`, then `limit`). A hint table takes exactly one source.
pub fn reference_candidate_page<T: Clone>(
    table: &str,
    sources: &[T],
    after: Option<&[T]>,
    through: &[T],
    limit: T,
) -> Result<(String, Vec<T>), UnknownReferenceTable> {
    let (keys, join, scope) = if table == FALLBACK_TABLE {
        let join = format!(
            "a.address_id=h.address_id AND h.payload_json IS NOT NULL AND a.source_id IN ({})",
            marks(sources.len())
        );
        ("h.rowid", join, "")
    } else if REFERENCE_HINT_TABLES.contains(&table) && sources.len() == 1 {
        let join = "a.source_id=h.source_id AND a.settlement=h.settlement AND a.street=h.street
                  AND a.building=h.building AND h.group_code IS NOT NULL";
        (
            "h.settlement,h.street,h.building",
            join.to_string(),
            "h.source_id=? AND ",
        )
    } else {
        return Err(UnknownReferenceTable);
    };
    // `list(sources)`, or `[sources[0]]` for a hint table: the same items here.
    let mut params = sources.to_vec();
    let marks = marks(through.len());
    let mut lower = String::new();
    if let Some(after) = after {
        lower = format!("({keys})>({marks}) AND ");
        params.extend_from_slice(after);
    }
    let sql = format!(
        "SELECT {keys},a.address_id FROM {table} h LEFT JOIN integration_addresses a ON {join}
        WHERE {scope}{lower}({keys})<=({marks}) ORDER BY {keys} LIMIT ?"
    );
    params.extend_from_slice(through);
    params.push(limit);
    Ok((sql, params))
}

/// `",".join("?" for _ in items)` for `count` items.
fn marks(count: usize) -> String {
    vec!["?"; count].join(",")
}

/// How the original reads the shared database (app/db.py `Database`): `read` lends the
/// connection for one short read, holding it (a lock, for a shared connection) only for `f`.
pub trait ReadDb {
    fn read<R>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<R>) -> rusqlite::Result<R>;

    /// `snapshot_read`: related reads on one SQLite snapshot (`BEGIN` ... `COMMIT`, or
    /// `ROLLBACK` and the error of the reads, unless the `ROLLBACK` fails too).
    fn snapshot_read<R>(
        &self,
        f: impl FnOnce(&Connection) -> rusqlite::Result<R>,
    ) -> rusqlite::Result<R> {
        self.read(|conn| {
            conn.execute_batch("BEGIN")?;
            let out = f(conn);
            conn.execute_batch(if out.is_ok() { "COMMIT" } else { "ROLLBACK" })?;
            out
        })
    }
}

impl ReadDb for Connection {
    fn read<R>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<R>) -> rusqlite::Result<R> {
        f(self)
    }
}

/// A connection shared between threads (ADR-018), locked for each read as app/db.py does.
impl ReadDb for Mutex<Connection> {
    fn read<R>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<R>) -> rusqlite::Result<R> {
        f(&self
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner))
    }
}

/// `reference_candidates(database, sources)` (reference_candidates.py:34) with the page size
/// given (the original reads the module global `REFERENCE_PAGE_SIZE`): the sorted, distinct
/// address ids of houses that a schedule fallback of one of `sources`, or a lookup-cache or
/// override hint of one of them, refers to. The last key of each table is read on one snapshot;
/// the pages are then read one short `read` at a time, so the connection is not held for a full
/// table scan.
pub fn reference_candidates(
    db: &impl ReadDb,
    sources: &[&str],
    page_size: i64,
) -> rusqlite::Result<Vec<String>> {
    let scope = |sources: &[&str]| sources.iter().map(|s| Value::Text(s.to_string())).collect();
    let ranges = db.snapshot_read(|conn| {
        let mut ranges: Vec<(&str, Vec<Value>, Vec<Value>)> = Vec::new();
        let sql = "SELECT MAX(rowid) FROM integration_schedule_fallbacks";
        let last: Value = conn.query_row(sql, [], |r| r.get(0))?;
        if last != Value::Null {
            ranges.push((FALLBACK_TABLE, scope(sources), vec![last]));
        }
        for table in REFERENCE_HINT_TABLES {
            let exists = "SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?";
            if query(conn, exists, [table], |_| Ok(()))?.is_empty() {
                continue;
            }
            for source in sources {
                let sql = format!(
                    "SELECT settlement,street,building FROM {table} WHERE source_id=?
                    ORDER BY settlement DESC,street DESC,building DESC LIMIT 1"
                );
                if let Some(last) = query(conn, &sql, [source], |r| values(r, 3))?.pop() {
                    ranges.push((table, scope(&[source]), last));
                }
            }
        }
        Ok(ranges)
    })?;

    let mut candidates = std::collections::BTreeSet::new();
    for (table, scope, through) in ranges {
        let mut after: Option<Vec<Value>> = None;
        while !after
            .as_deref()
            .is_some_and(|after| py_eq_rows(after, &through))
        {
            let limit = Value::Integer(page_size);
            let (sql, params) =
                reference_candidate_page(table, &scope, after.as_deref(), &through, limit)
                    .map_err(|UnknownReferenceTable| rusqlite::Error::InvalidQuery)?; // constant tables
            // Rows of (keys, address_id): one key column per value of `through`.
            let keys = through.len();
            let rows = db.read(|conn| {
                query(conn, &sql, rusqlite::params_from_iter(&params), |r| {
                    Ok((values(r, keys)?, r.get::<_, Option<String>>(keys)?))
                })
            })?;
            candidates.extend(rows.iter().filter_map(|(_, id)| id.clone()));
            if i64::try_from(rows.len()).unwrap_or(i64::MAX) < page_size {
                break;
            }
            // `rows[-1][:-1]`: an empty page here means `page_size <= 0`, where the original
            // raises IndexError.
            let last = rows.into_iter().next_back();
            after = Some(last.ok_or(rusqlite::Error::QueryReturnedNoRows)?.0);
        }
    }
    Ok(candidates.into_iter().collect())
}

/// Every row of `sql`, each made by `row`.
fn query<T>(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
    row: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    conn.prepare(sql)?.query_map(params, row)?.collect()
}

/// The first `count` columns of a row.
fn values(row: &rusqlite::Row<'_>, count: usize) -> rusqlite::Result<Vec<Value>> {
    (0..count).map(|i| row.get(i)).collect()
}

/// `after != through` for rows of SQLite values as Python compares tuples: an integer equals a
/// real of the same value.
fn py_eq_rows(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|pair| match pair {
            (Value::Integer(i), Value::Real(r)) | (Value::Real(r), Value::Integer(i)) => {
                (*i as f64) == *r && (*r as i64) == *i
            }
            (x, y) => x == y,
        })
}
