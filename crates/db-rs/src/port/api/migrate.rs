//! The startup migrations of `init_schema`: `_migrate_sources` (an old database belongs to
//! Kyiv) and `_migrate_catalog` (keep each source's current catalogue, drop the archive, keep
//! every graph id), with the legacy delta chains `_legacy_catalog_at` reads.

use super::{Catalog, RowMap, column, error, exec, first, row_map, sql, sqlite_error};
use super::{all, content_hash, pack_json, stored_parts, unpack_json};
use indexmap::IndexMap;
use py_ops::py_eq_item;
use py_value::{PyError, PyValue};
use rusqlite::types::Value;
use rusqlite::{Connection, params, params_from_iter};
use std::collections::{BTreeSet, HashSet};

/// The exceptions `_migrate_catalog` treats as an unreadable legacy catalogue (with
/// ValueError's subclasses).
const SKIPPED: [&str; 7] = [
    "ValueError",
    "JSONDecodeError",
    "UnicodeDecodeError",
    "TypeError",
    "KeyError",
    "AttributeError",
    "error",
];
const MIGRATION: &str = "current_catalog_only_v1";

/// Runs `body` in the open transaction: `ROLLBACK` and its error when it fails (the error of
/// the `ROLLBACK` instead, when that fails too).
fn guarded(conn: &Connection, body: impl FnOnce() -> Result<(), PyError>) -> Result<(), PyError> {
    body().or_else(|e| {
        exec(conn, "ROLLBACK", [])?;
        Err(e)
    })
}

fn columns(conn: &Connection, table: &str) -> Result<HashSet<String>, PyError> {
    let sql = format!("PRAGMA table_info({table})");
    Ok(all(conn, &sql, [], |r| r.get("name"))?
        .into_iter()
        .collect())
}

/// `_migrate_sources`: the old single-source tables get `source_id` (`dtek-kyiv`); ids and
/// history stay.
pub(super) fn sources(conn: &Connection) -> Result<(), PyError> {
    exec(conn, "BEGIN IMMEDIATE", [])?;
    guarded(conn, || {
        for table in ["snapshots", "changes", "poll_runs"] {
            if !columns(conn, table)?.contains("source_id") {
                let sql = format!(
                    "ALTER TABLE {table} ADD COLUMN source_id TEXT NOT NULL DEFAULT 'dtek-kyiv'"
                );
                exec(conn, &sql, [])?;
            }
        }
        if !columns(conn, "streets")?.contains("source_id") {
            exec(conn, "ALTER TABLE streets RENAME TO streets_legacy", [])?;
            exec(conn, sql::STREETS_SOURCED, [])?;
            exec(conn, sql::STREETS_COPY, [])?;
            exec(conn, "DROP TABLE streets_legacy", [])?;
            exec(
                conn,
                "CREATE INDEX idx_streets_active ON streets(active, name)",
                [],
            )?;
        }
        exec(conn, "COMMIT", []).map(drop)
    })
}

/// `PRAGMA foreign_key_check` as a set of rows.
fn violations(conn: &Connection) -> Result<BTreeSet<String>, PyError> {
    let rows = all(conn, "PRAGMA foreign_key_check", [], |r| {
        (0..4)
            .map(|i| r.get::<_, Value>(i))
            .collect::<Result<Vec<_>, _>>()
    })?;
    Ok(rows.into_iter().map(|row| format!("{row:?}")).collect())
}

/// `_migrate_catalog`; whether it ran (the caller then drops its catalogue cache).
pub(super) fn catalog(conn: &Connection) -> Result<bool, PyError> {
    let sql = "SELECT 1 FROM db_migrations WHERE name='current_catalog_only_v1'";
    if first(conn, sql, [], |_| Ok(()))?.is_some() {
        return Ok(false);
    }
    exec(conn, "PRAGMA foreign_keys=OFF", [])?;
    exec(conn, "BEGIN IMMEDIATE", [])?;
    // As the original's `try`/`finally` after BEGIN: foreign keys are on again either way.
    let result = guarded(conn, || rebuild(conn));
    exec(conn, "PRAGMA foreign_keys=ON", [])?;
    result.map(|()| true)
}

fn skipped(e: PyError) -> Result<(), PyError> {
    match SKIPPED.contains(&e.class) {
        true => Ok(()),
        false => Err(e),
    }
}

/// `datetime.fromisoformat` of a stored time.
fn moment(value: &Value) -> Result<(i64, Option<i64>), PyError> {
    let Value::Text(text) = value else {
        return Err(error("TypeError", "fromisoformat: argument must be str"));
    };
    let (local, offset) =
        py_datetime::fromisoformat_checked(text).map_err(|e| error("ValueError", e))?;
    Ok((local.0, offset))
}

/// `fromisoformat(a) > fromisoformat(b)`.
fn later(a: &Value, b: &Value) -> Result<bool, PyError> {
    match (moment(a)?, moment(b)?) {
        ((x, None), (y, None)) => Ok(x > y),
        ((x, Some(p)), (y, Some(q))) => {
            Ok(i128::from(x) - i128::from(p) > i128::from(y) - i128::from(q))
        }
        _ => {
            let message = "can't compare offset-naive and offset-aware datetimes";
            Err(error("TypeError", message))
        }
    }
}

/// The newest readable catalogue of a source: from the archive, or from an embedded snapshot
/// that is newer.
fn current_of(
    conn: &Connection,
    source_id: &str,
    archive: bool,
) -> Result<Option<(Catalog, Value)>, PyError> {
    let mut found: Option<(Catalog, Value)> = None;
    if archive {
        let sql = "SELECT id,observed_at FROM catalog_versions WHERE source_id=? ORDER BY id DESC";
        let versions = all(conn, sql, [source_id], |r| {
            Ok((r.get::<_, Value>(0)?, r.get::<_, Value>(1)?))
        })?;
        for (id, observed) in versions {
            match legacy_catalog_at(conn, &id, source_id).and_then(|c| Catalog::normalize(&c)) {
                Ok(catalog) => {
                    found = Some((catalog, observed));
                    break;
                }
                Err(e) => {
                    skipped(e)?;
                    log::warn!("[{source_id}] Legacy catalogue {id:?} cannot be read");
                }
            }
        }
    }
    let sql = "SELECT * FROM snapshots WHERE source_id=? ORDER BY id DESC";
    let mut statement = conn.prepare_cached(sql).map_err(sqlite_error)?;
    let mut rows = statement.query([source_id]).map_err(sqlite_error)?;
    while let Some(row) = rows.next().map_err(sqlite_error)? {
        let row = row_map(row).map_err(sqlite_error)?;
        if !truthy(column(&row, "streets_json")?) {
            continue;
        }
        let candidate = match legacy_embedded(&row) {
            Ok(candidate) => candidate,
            Err(e) => {
                skipped(e)?;
                continue;
            }
        };
        let fetched = column(&row, "fetched_at")?;
        let newer = match &found {
            None => true,
            Some((_, observed)) => later(fetched, observed)?,
        };
        if newer {
            found = Some((candidate, fetched.clone()));
        }
        break;
    }
    Ok(found)
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Integer(i) => *i != 0,
        Value::Real(x) => *x != 0.0,
        Value::Text(s) => !s.is_empty(),
        Value::Blob(b) => !b.is_empty(),
    }
}

/// `_legacy_catalog`: the catalogue an old row stored inside the snapshot.
fn legacy_embedded(row: &RowMap) -> Result<Catalog, PyError> {
    let json = ["preset_json", "fact_json", "messages_json", "flags_json"]
        .map(|name| column(row, name))
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?;
    let parts = [json[0], json[1], json[2], json[3]];
    let (week, update) = (
        column(row, "week_day_index")?,
        column(row, "source_update")?,
    );
    let (_, embedded) = stored_parts(parts, week, update)?;
    let mut catalog = IndexMap::from([(
        "streets".to_string(),
        unpack_json(column(row, "streets_json")?.into())?,
    )]);
    if let Some(embedded) = embedded {
        catalog.insert("address_catalog".to_string(), embedded);
    }
    Catalog::normalize(&PyValue::Dict(catalog))
}

/// The body of `_migrate_catalog` between `BEGIN IMMEDIATE` and `COMMIT`.
fn rebuild(conn: &Connection) -> Result<(), PyError> {
    let existing = violations(conn)?;
    let sql = "SELECT 1 FROM sqlite_master WHERE type='table' AND name='catalog_versions'";
    let archive = first(conn, sql, [], |_| Ok(()))?.is_some();
    let distinct = |sql: &str| all(conn, sql, [], |r| r.get::<_, String>(0));
    let mut sources: BTreeSet<String> = distinct("SELECT DISTINCT source_id FROM snapshots")?
        .into_iter()
        .collect();
    if archive {
        sources.extend(distinct("SELECT DISTINCT source_id FROM catalog_versions")?);
    }
    let max = |sql: &str| Ok::<i64, PyError>(first(conn, sql, [], |r| r.get(0))?.unwrap_or(0));
    let mut revision = max("SELECT COALESCE(MAX(revision),0) FROM source_catalogs")?;
    if archive {
        revision = revision.max(max("SELECT COALESCE(MAX(id),0) FROM catalog_versions")?);
    }
    for source_id in &sources {
        let sql = "SELECT 1 FROM source_catalogs WHERE source_id=?";
        if first(conn, sql, [source_id], |_| Ok(()))?.is_some() {
            continue;
        }
        if let Some((catalog, observed)) = current_of(conn, source_id, archive)? {
            revision += 1;
            let value = catalog.to_py();
            let sql = "INSERT INTO source_catalogs(source_id,revision,observed_at,content_hash,data) VALUES(?,?,?,?,?)";
            let values = params![
                source_id,
                revision,
                observed,
                content_hash(&value),
                pack_json(&value)
            ];
            exec(conn, sql, values)?;
        }
    }

    // Do not rename the old table: ALTER RENAME would rewrite child FKs.
    let definition = sql::SCHEMA
        .split_once("CREATE TABLE IF NOT EXISTS snapshots (")
        .and_then(|(_, rest)| rest.split_once(");"))
        .map_or("", |(definition, _)| definition);
    exec(
        conn,
        &format!("CREATE TABLE snapshots_current ({definition})"),
        [],
    )?;
    let names: Vec<String> = all(conn, "PRAGMA table_info(snapshots_current)", [], |r| {
        r.get("name")
    })?;
    let marks = vec!["?"; names.len()].join(",");
    let insert = format!(
        "INSERT INTO snapshots_current({}) VALUES({marks})",
        names.join(",")
    );
    let sql = "SELECT seq FROM sqlite_sequence WHERE name='snapshots'";
    let old_sequence: Option<Value> = first(conn, sql, [], |r| r.get(0))?;
    let sql = "SELECT sql FROM sqlite_master WHERE type='index' AND tbl_name='snapshots' AND sql IS NOT NULL";
    let indexes: Vec<String> = all(conn, sql, [], |r| r.get(0))?;
    {
        let mut statement = conn
            .prepare_cached("SELECT * FROM snapshots ORDER BY id")
            .map_err(sqlite_error)?;
        let mut rows = statement.query([]).map_err(sqlite_error)?;
        while let Some(row) = rows.next().map_err(sqlite_error)? {
            let mut row = row_map(row).map_err(sqlite_error)?;
            if let Ok(mut preset) = unpack_json(column(&row, "preset_json")?.into())?.into_dict()
                && preset.shift_remove("address_catalog").is_some()
            {
                row.insert(
                    "preset_json".into(),
                    Value::Blob(pack_json(&PyValue::Dict(preset))),
                );
            }
            row.insert("streets_json".into(), Value::Text(String::new()));
            row.insert("catalog_version_id".into(), Value::Null);
            let values = names
                .iter()
                .map(|name| row.get(name).cloned().unwrap_or(Value::Null));
            exec(conn, &insert, params_from_iter(values))?;
        }
    }
    exec(conn, "DROP TABLE snapshots", [])?;
    exec(
        conn,
        "ALTER TABLE snapshots_current RENAME TO snapshots",
        [],
    )?;
    if let Some(sequence) = old_sequence {
        let sql = "UPDATE sqlite_sequence SET seq=MAX(seq,?) WHERE name='snapshots'";
        if exec(conn, sql, [&sequence])? == 0 {
            let sql = "INSERT INTO sqlite_sequence(name,seq) VALUES('snapshots',?)";
            exec(conn, sql, [&sequence])?;
        }
    }
    for statement in &indexes {
        exec(conn, statement, [])?;
    }
    if archive {
        exec(conn, "DROP TABLE catalog_versions", [])?;
    }
    let sql = "SELECT DISTINCT snapshot_id FROM changes WHERE section='streets'";
    let affected: Vec<Value> = all(conn, sql, [], |r| r.get(0))?;
    exec(conn, "DELETE FROM changes WHERE section='streets'", [])?;
    for id in affected {
        let sql = "UPDATE snapshots SET changed=EXISTS(SELECT 1 FROM changes WHERE snapshot_id=snapshots.id) WHERE id=?";
        exec(conn, sql, [id])?;
    }
    exec(conn, "DROP TABLE streets", [])?;
    exec(conn, sql::STREETS_CURRENT, [])?;
    let sql = "SELECT source_id,observed_at,data FROM source_catalogs";
    let rows = all(conn, sql, [], |r| {
        Ok((
            r.get::<_, Value>(0)?,
            r.get::<_, Value>(1)?,
            r.get::<_, Value>(2)?,
        ))
    })?;
    for (source_id, observed, data) in rows {
        let catalog = Catalog::normalize(&unpack_json((&data).into())?)?;
        for name in &catalog.streets {
            let sql = "INSERT INTO streets(source_id,name,first_seen_at,last_seen_at,active) VALUES(?,?,?,?,1)";
            exec(conn, sql, params![source_id, name, observed, observed])?;
        }
    }
    if !violations(conn)?.is_subset(&existing) {
        let message = "Catalogue migration would leave invalid foreign keys";
        return Err(error("RuntimeError", message));
    }
    let sql = format!("INSERT INTO db_migrations(name) VALUES('{MIGRATION}')");
    exec(conn, &sql, [])?;
    exec(conn, "COMMIT", []).map(drop)
}

/// A legacy catalogue part with its lists as sets (`_catalog_sets`).
enum Part {
    Set(Vec<PyValue>),
    Dict(IndexMap<String, Part>),
    Other(PyValue),
}

/// The failures of the legacy chain are all caught by the migration, so one class is enough.
fn unreadable() -> PyError {
    error("TypeError", "legacy catalogue delta does not apply")
}

/// `set(value)`: the distinct items `for x in value` visits.
fn to_set(value: &PyValue) -> Result<Vec<PyValue>, PyError> {
    let items = match value {
        PyValue::List(items) => items.clone(),
        PyValue::Dict(map) => map.keys().cloned().map(PyValue::Str).collect(),
        PyValue::Str(s) => s.chars().map(|c| PyValue::Str(c.to_string())).collect(),
        _ => return Err(unreadable()),
    };
    let mut out: Vec<PyValue> = Vec::new();
    for item in items {
        if matches!(item, PyValue::List(_) | PyValue::Dict(_)) {
            return Err(unreadable());
        }
        if !out.iter().any(|seen| py_eq_item(seen, &item)) {
            out.push(item);
        }
    }
    Ok(out)
}

fn part_of(value: &PyValue) -> Result<Part, PyError> {
    Ok(match value {
        PyValue::List(_) => Part::Set(to_set(value)?),
        PyValue::Dict(map) => Part::Dict(
            map.iter()
                .map(|(key, item)| {
                    let item = match item {
                        PyValue::List(_) => Part::Set(to_set(item)?),
                        other => Part::Other(other.clone()),
                    };
                    Ok((key.clone(), item))
                })
                .collect::<Result<_, PyError>>()?,
        ),
        other => Part::Other(other.clone()),
    })
}

/// `change.get(key, default)` of a delta part.
fn option<'a>(change: &'a IndexMap<String, PyValue>, key: &str) -> Option<&'a PyValue> {
    change.get(key)
}

/// `target |= set(items)` or `target -= set(items)`.
fn update(target: &mut Part, items: &PyValue, add: bool) -> Result<(), PyError> {
    let Part::Set(set) = target else {
        return Err(unreadable());
    };
    let items = to_set(items)?;
    if add {
        for item in items {
            if !set.iter().any(|seen| py_eq_item(seen, &item)) {
                set.push(item);
            }
        }
    } else {
        set.retain(|seen| !items.iter().any(|item| py_eq_item(seen, item)));
    }
    Ok(())
}

/// `_apply_delta_sets`.
fn apply(state: &mut IndexMap<String, Part>, delta: &PyValue) -> Result<(), PyError> {
    let PyValue::Dict(delta) = delta else {
        return Err(unreadable());
    };
    let empty = PyValue::Dict(IndexMap::new());
    for (part, change) in delta {
        let PyValue::Dict(change) = change else {
            return Err(unreadable());
        };
        if option(change, "drop").is_some_and(PyValue::truthy) {
            state.shift_remove(part);
        } else if let Some(value) = change.get("value") {
            state.insert(part.clone(), part_of(value)?);
        } else {
            let target = state.get_mut(part).ok_or_else(unreadable)?;
            if let Part::Dict(target) = target {
                for key in to_set(option(change, "del").unwrap_or(&PyValue::List(vec![])))? {
                    if let PyValue::Str(key) = &key {
                        target.shift_remove(key);
                    }
                }
                let PyValue::Dict(set) = option(change, "set").unwrap_or(&empty) else {
                    return Err(unreadable());
                };
                for (key, value) in set {
                    let item = match value {
                        PyValue::List(_) => Part::Set(to_set(value)?),
                        other => Part::Other(other.clone()),
                    };
                    target.insert(key.clone(), item);
                }
                for (name, add) in [("add", true), ("remove", false)] {
                    let PyValue::Dict(items) = option(change, name).unwrap_or(&empty) else {
                        return Err(unreadable());
                    };
                    for (key, names) in items {
                        update(target.get_mut(key).ok_or_else(unreadable)?, names, add)?;
                    }
                }
            } else {
                let none = PyValue::List(vec![]);
                update(target, option(change, "add").unwrap_or(&none), true)?;
                update(target, option(change, "remove").unwrap_or(&none), false)?;
            }
        }
    }
    Ok(())
}

/// `sorted(set)`: strings or numbers; anything else that needs comparing fails.
fn sorted_set(set: Vec<PyValue>) -> Result<PyValue, PyError> {
    if set.len() > 1 && !set.iter().all(|v| matches!(v, PyValue::Str(_))) {
        let numeric = set
            .iter()
            .all(|v| matches!(v, PyValue::Int(_) | PyValue::Float(_) | PyValue::Bool(_)));
        // Numbers sort, but no legacy part that holds them survives normalisation.
        return if numeric {
            Ok(PyValue::List(set))
        } else {
            Err(unreadable())
        };
    }
    let mut set = set;
    set.sort_by(|a, b| match (a, b) {
        (PyValue::Str(x), PyValue::Str(y)) => x.cmp(y),
        _ => std::cmp::Ordering::Equal,
    });
    Ok(PyValue::List(set))
}

/// `_catalog_lists`.
fn to_lists(state: IndexMap<String, Part>) -> Result<PyValue, PyError> {
    let mut out = IndexMap::new();
    for (name, part) in state {
        let value = match part {
            Part::Set(set) => sorted_set(set)?,
            Part::Other(value) => value,
            Part::Dict(map) => {
                let mut items: Vec<_> = map.into_iter().collect();
                items.sort_by(|a, b| a.0.cmp(&b.0));
                let mut dict = IndexMap::new();
                for (key, item) in items {
                    let item = match item {
                        Part::Set(set) => sorted_set(set)?,
                        Part::Other(value) => value,
                        Part::Dict(_) => return Err(unreadable()),
                    };
                    dict.insert(key, item);
                }
                PyValue::Dict(dict)
            }
        };
        out.insert(name, value);
    }
    Ok(PyValue::Dict(out))
}

/// `_legacy_catalog_at`: a catalogue of the old archive, its delta chain applied.
fn legacy_catalog_at(
    conn: &Connection,
    version_id: &Value,
    source_id: &str,
) -> Result<PyValue, PyError> {
    let (mut deltas, mut visited) = (Vec::new(), BTreeSet::new());
    let mut current = version_id.clone();
    let base = loop {
        if !visited.insert(format!("{current:?}")) {
            return Err(error(
                "ValueError",
                "Legacy catalogue chain contains a cycle",
            ));
        }
        let sql = "SELECT base_id,data FROM catalog_versions WHERE id=? AND source_id=?";
        let row = first(conn, sql, params![current, source_id], |r| {
            Ok((r.get::<_, Value>(0)?, r.get::<_, Value>(1)?))
        })?;
        let Some((base_id, data)) = row else {
            return Err(error("KeyError", format!("{version_id:?}")));
        };
        if base_id == Value::Null {
            break unpack_json((&data).into())?;
        }
        deltas.push(unpack_json((&data).into())?);
        current = base_id;
    };
    let PyValue::Dict(base) = &base else {
        return Err(unreadable());
    };
    let mut state = base
        .iter()
        .map(|(name, value)| Ok((name.clone(), part_of(value)?)))
        .collect::<Result<IndexMap<_, _>, PyError>>()?;
    for delta in deltas.iter().rev() {
        apply(&mut state, delta)?;
    }
    to_lists(state)
}
