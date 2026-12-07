//! The v2 routes of app/grouped_integration_api.py (`create_grouped_integration_router`): the
//! grouped regional schedules and the individual address changes of a source after a
//! three-part cursor, and the initial snapshot of its stored houses page by page after an
//! address cursor (`_address_cursor`: URL-safe base64 of the JSON list `[source, settlement,
//! street, building]`, no padding). The SQL texts are the original's (`original.rs`,
//! make_sql.py).

use address_service_rs::port::api::{AddressService, Dict};
use fastapi_compat::json::{Dumps, MODULE_LEVELS, dumps};
use grouped_schedules_rs::port::api::{GroupVersion, current_groups, group_changes};
use integration_db_rs::port::api::{IntegrationStore, cursor};
use notifications_rs::port::api::Record;
use py_value::{PyError, PyValue};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, params_from_iter};

use super::original::{
    ADDRESS_EVENTS, ADDRESSES_HEAD, ADDRESSES_TAIL, BOUNDARY, FEED_META, LATEST_SNAPSHOT, PREDICATE,
};
use super::{
    Answer, NO_SOURCE, Refusal, Written, dict, field, http, int, integration_error, s, unhandled,
};

/// The 422 of `changes` when only some of the cursor's three fields are given.
pub const CURSOR_FIELDS: &str = "Потрібні всі три поля курсора";
/// `ADDRESS_SCAN_WINDOW`: journal rows one page of address changes looks at, at most.
pub const ADDRESS_SCAN_WINDOW: i64 = 2048;
/// Containers `json.loads` decodes in `_decode_address_cursor`: the `def` endpoint runs in a
/// worker thread, where CPython 3.13 decodes 2994 nested containers on this call path (and a
/// `NaN` or `Infinity` one level less), measured from the original's function (the twin's
/// recorded cases around the boundary).
pub const CURSOR_JSON_DEPTH: usize = 2994;
const INVALID_CURSOR: &str = "Invalid address cursor";

/// `check_source(principal, manager, source_id)`: an allowed, enabled DTEK source the manager
/// supports, else the 404.
pub fn check_source(
    principal: &Record,
    manager: &AddressService,
    source_id: &str,
) -> Result<(), Refusal> {
    let allowed = field(principal, "allowed_sources")?;
    let listed = service_auth_rs::port::api::contains(allowed, source_id).map_err(unhandled)?;
    let source = manager.parent.sources().get(source_id).cloned();
    let usable = match source {
        Some(source) if listed && source.enabled && source.adapter == "dtek" => {
            manager.supported(source_id).map_err(unhandled)?
        }
        _ => false,
    };
    match usable {
        true => Ok(()),
        false => Err(http(404, NO_SOURCE)),
    }
}

/// A column value as `sqlite3` gives it; a BLOB is `bytes`, which no route here can write.
fn cell(value: Value) -> Result<PyValue, PyError> {
    Ok(match value {
        Value::Null => PyValue::Null,
        Value::Integer(i) => int(i),
        Value::Real(x) => PyValue::Float(x),
        Value::Text(text) => PyValue::Str(text),
        Value::Blob(_) => {
            let message = "Object of type bytes is not JSON serializable";
            return Err(PyError::new("TypeError", message));
        }
    })
}

fn sql_error(e: rusqlite::Error) -> PyError {
    db_rs::port::api::sqlite_error(e)
}

/// Python's `a op b` of an int and a stored value (`TypeError` for another type).
fn compare(op: &str, a: i64, b: &PyValue) -> Result<bool, PyError> {
    let a = int(a);
    let order = py_ops::cmp_numbers(&a, b).ok_or_else(|| py_ops::not_supported(op, &a, b))?;
    Ok(match op {
        "<" => order.is_lt(),
        _ => order.is_gt(),
    })
}

/// `_feed_meta(conn)`: `retention_floor` and `feed_epoch` of `integration_meta`.
fn feed_meta(conn: &Connection) -> Result<Dict, PyError> {
    let mut statement = conn.prepare(FEED_META).map_err(sql_error)?;
    let mut rows = statement.query([]).map_err(sql_error)?;
    let mut meta = Dict::new();
    while let Some(row) = rows.next().map_err(sql_error)? {
        let name = cell(row.get(0).map_err(sql_error)?)?;
        let value = cell(row.get(1).map_err(sql_error)?)?;
        meta.insert(name.py_str(), value);
    }
    Ok(meta)
}

fn meta_value<'a>(meta: &'a Dict, name: &str) -> Result<&'a PyValue, PyError> {
    meta.get(name)
        .ok_or_else(|| PyError::new("KeyError", py_text::repr(name)))
}

/// `_address_changes(conn, store, source_id, after, head, limit)`: the cursor, whether more
/// follow, and the individual address events of one window of the journal.
fn address_changes(
    conn: &Connection,
    store: &IntegrationStore,
    source_id: &str,
    after: i64,
    head: i64,
    limit: i64,
) -> Result<(i64, bool, Vec<PyValue>), PyError> {
    if after == head {
        return Ok((head, false, Vec::new()));
    }
    let params = (source_id, after, head, ADDRESS_SCAN_WINDOW - 1);
    let boundary = conn.query_row(BOUNDARY, params, |r| r.get(0)).optional();
    let end = boundary.map_err(sql_error)?.unwrap_or(head);
    let mut statement = conn.prepare(ADDRESS_EVENTS).map_err(sql_error)?;
    let mut rows = statement
        .query((source_id, after, end, limit + 1))
        .map_err(sql_error)?;
    let mut found = Vec::new();
    while let Some(row) = rows.next().map_err(sql_error)? {
        let values: Vec<Value> = (0..8)
            .map(|i| row.get(i))
            .collect::<Result<_, _>>()
            .map_err(sql_error)?;
        found.push(values);
    }
    let more = found.len() as i64 > limit;
    let mut reader = store.journal_reader(conn);
    let mut page = Vec::new();
    let mut last = None;
    for values in found.into_iter().take(usize::try_from(limit).unwrap_or(0)) {
        let mut values = values.into_iter();
        let mut next = || values.next().unwrap_or(Value::Null);
        let (row_cursor, event_id, address_id, kind) = (next(), next(), next(), next());
        let (revision, occurred_at, payload, shared) = (next(), next(), next(), next());
        let number = match &row_cursor {
            Value::Integer(i) => *i,
            _ => 0,
        };
        let decoded = reader.payload(number, &payload)?;
        let mut item = match decoded.into_dict() {
            Ok(item) => item,
            Err(other) => {
                let kind = other.type_name();
                let message = format!("'{kind}' object is not a mapping");
                return Err(PyError::new("TypeError", message));
            }
        };
        item.insert("cursor".into(), cell(row_cursor)?);
        item.insert("event_id".into(), cell(event_id)?);
        item.insert("source_id".into(), s(source_id));
        item.insert("address_id".into(), cell(address_id)?);
        item.insert("kind".into(), cell(kind)?);
        item.insert("revision".into(), cell(revision)?);
        item.insert("occurred_at".into(), cell(occurred_at)?);
        item.insert("shared_schedule".into(), cell(shared)?);
        last = Some(number);
        page.push(PyValue::Dict(item));
    }
    let cursor = match (more, last) {
        (true, Some(last)) => last,
        _ => end,
    };
    Ok((cursor, cursor < head, page))
}

fn groups(items: Vec<GroupVersion>) -> PyValue {
    PyValue::List(items.iter().map(GroupVersion::to_py).collect())
}

/// The three-part cursor of `GET /api/integrations/v2/changes`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Cursor {
    pub group_after: Option<i64>,
    pub address_after: Option<i64>,
    pub epoch: Option<i64>,
}

/// `_changes(store, source_id, group_after, address_after, epoch, limit)` in one snapshot.
fn grouped_changes(
    manager: &AddressService,
    source_id: &str,
    at: Cursor,
    limit: i64,
) -> Result<PyValue, PyError> {
    let store = &manager.integration_store;
    let now = manager.now();
    store.db.snapshot_read(|conn| {
        let meta = feed_meta(conn)?;
        let current_epoch = meta_value(&meta, "feed_epoch")?.clone();
        let address_head = cursor(conn)?;
        let snapshot = conn.query_row(LATEST_SNAPSHOT, [source_id], |r| r.get(0));
        let group_head = snapshot.optional().map_err(sql_error)?.unwrap_or(0);
        let reset = match (at.group_after, at.address_after) {
            (Some(group_after), Some(address_after)) => {
                let epoch = at.epoch.map_or(PyValue::Null, int);
                !py_ops::py_eq(&epoch, &current_epoch)
                    || group_after > group_head
                    || compare("<", address_after, meta_value(&meta, "retention_floor")?)?
                    || address_after > address_head
            }
            _ => true,
        };
        if reset {
            let (group_cursor, items) = current_groups(conn, source_id, now)?;
            return Ok(dict([
                ("source_id", s(source_id)),
                ("epoch", current_epoch),
                ("reset", PyValue::Bool(true)),
                ("group_cursor", int(group_cursor)),
                ("address_cursor", int(address_head)),
                ("has_more", PyValue::Bool(false)),
                ("groups", groups(items)),
                ("addresses", PyValue::List(Vec::new())),
            ]));
        }
        let (group_after, address_after) =
            (at.group_after.unwrap_or(0), at.address_after.unwrap_or(0));
        let (group_cursor, more_groups, items) = if group_after < group_head {
            group_changes(conn, source_id, group_after, limit, now)?
        } else {
            (group_head, false, Vec::new())
        };
        let (address_cursor, more_addresses, addresses) =
            address_changes(conn, store, source_id, address_after, address_head, limit)?;
        Ok(dict([
            ("source_id", s(source_id)),
            ("epoch", current_epoch),
            ("reset", PyValue::Bool(false)),
            ("group_cursor", int(group_cursor)),
            ("address_cursor", int(address_cursor)),
            ("has_more", PyValue::Bool(more_groups || more_addresses)),
            ("groups", groups(items)),
            ("addresses", PyValue::List(addresses)),
        ]))
    })
}

/// `GET /api/integrations/v2/changes`: the grouped journal after the three-part cursor, or a
/// reset with the current groups; written as app/fast_json.py's `json_response` writes it.
pub fn changes(
    principal: &Record,
    manager: &AddressService,
    source_id: &str,
    at: Cursor,
    limit: i64,
) -> Answer {
    check_source(principal, manager, source_id)?;
    let missing = [at.group_after, at.address_after, at.epoch]
        .iter()
        .filter(|v| v.is_none())
        .count();
    if missing != 0 && missing != 3 {
        return Err(http(422, CURSOR_FIELDS));
    }
    let result = grouped_changes(manager, source_id, at, limit).map_err(integration_error)?;
    Ok(Written::Json(result))
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// `base64.urlsafe_b64encode(data)` without its `=` padding.
fn urlsafe(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk.iter().fold(0u32, |n, b| (n << 8) | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..=chunk.len() {
            let index = ((n >> (18 - 6 * i)) & 63) as usize;
            out.push(match ALPHABET[index] {
                b'+' => '-',
                b'/' => '_',
                c => char::from(c),
            });
        }
    }
    out
}

/// `_address_cursor(source_id, row)`.
pub fn address_cursor(
    source_id: &str,
    settlement: &PyValue,
    street: &PyValue,
    building: &PyValue,
) -> Result<String, PyError> {
    let key = PyValue::List(vec![
        s(source_id),
        settlement.clone(),
        street.clone(),
        building.clone(),
    ]);
    let options = Dumps {
        ensure_ascii: false,
        allow_nan: true,
        item_separator: ", ",
        key_separator: ": ",
    };
    let text =
        dumps(&key, &options, MODULE_LEVELS).map_err(|e| PyError::new(e.class(), e.message()))?;
    Ok(urlsafe(text.as_bytes()))
}

/// `binascii.a2b_base64(data, strict_mode=True)` (CPython 3.13), any failure being its
/// `binascii.Error` (a `ValueError`).
pub fn a2b_base64_strict(data: &[u8]) -> Option<Vec<u8>> {
    if data.first() == Some(&b'=') {
        return None;
    }
    let mut out = Vec::with_capacity(data.len() / 4 * 3);
    let (mut quad, mut left, mut pads, mut padding) = (0u8, 0u32, 0u8, false);
    for (i, &c) in data.iter().enumerate() {
        if c == b'=' {
            padding = true;
            if quad == 0 {
                return None;
            }
            pads += 1;
            if quad >= 2 && quad + pads >= 4 {
                return (i + 1 == data.len()).then_some(out);
            }
            continue;
        }
        let value = ALPHABET.iter().position(|&a| a == c)? as u32;
        if padding {
            return None;
        }
        pads = 0;
        match quad {
            0 => {
                quad = 1;
                left = value;
            }
            1 => {
                quad = 2;
                out.push(((left << 2) | (value >> 4)) as u8);
                left = value & 0x0f;
            }
            2 => {
                quad = 3;
                out.push((((left << 4) | (value >> 2)) & 0xff) as u8);
                left = value & 0x03;
            }
            _ => {
                quad = 0;
                out.push((((left << 6) | value) & 0xff) as u8);
                left = 0;
            }
        }
    }
    (quad == 0).then_some(out)
}

/// `_decode_address_cursor(source_id, after)`: the settlement, street and building after which
/// the page starts. Any malformed cursor is `ValueError("Invalid address cursor")`; nested past
/// [`CURSOR_JSON_DEPTH`] it is CPython's `RecursionError`, which the route does not catch.
pub fn decode_address_cursor(source_id: &str, after: &str) -> Result<[String; 3], PyError> {
    let invalid = || PyError::new("ValueError", INVALID_CURSOR);
    if !after.is_ascii() {
        return Err(invalid());
    }
    let padding = (4 - after.len() % 4) % 4;
    let translated: Vec<u8> = after
        .bytes()
        .chain(std::iter::repeat_n(b'=', padding))
        .map(|b| match b {
            b'-' => b'+',
            b'_' => b'/',
            b => b,
        })
        .collect();
    let data = a2b_base64_strict(&translated).ok_or_else(invalid)?;
    let text = String::from_utf8(data).map_err(|_| invalid())?;
    let key = match py_value::loads_within(&text, CURSOR_JSON_DEPTH) {
        Ok(key) => key,
        Err(py_value::DecodeError::Other(e)) if e.class == "RecursionError" => return Err(e),
        Err(_) => return Err(invalid()),
    };
    match key.into_list() {
        Ok(parts) if parts.len() == 4 => match &parts[..] {
            [
                PyValue::Str(first),
                PyValue::Str(a),
                PyValue::Str(b),
                PyValue::Str(c),
            ] if first == source_id => Ok([a.clone(), b.clone(), c.clone()]),
            _ => Err(invalid()),
        },
        _ => Err(invalid()),
    }
}

/// `json.loads` of a stored reference schedule (`str` or `bytes`).
fn stored_json(value: Value) -> Result<PyValue, PyError> {
    let decode_error = |e: py_value::DecodeError| match e {
        py_value::DecodeError::Json(message) => PyError::new("JSONDecodeError", message),
        py_value::DecodeError::Other(e) => e,
    };
    match value {
        Value::Null => Ok(PyValue::Null),
        Value::Text(text) => py_value::loads_within(&text, CURSOR_JSON_DEPTH).map_err(decode_error),
        Value::Blob(bytes) => py_codecs::json::loads_bytes(&bytes),
        other => {
            let kind = ["int", "float"][usize::from(matches!(other, Value::Real(_)))];
            let message = format!("the JSON object must be str, bytes or bytearray, not {kind}");
            Err(PyError::new("TypeError", message))
        }
    }
}

/// One house of `_addresses`, from the query's 14 columns.
fn house(values: Vec<Value>) -> Result<PyValue, PyError> {
    const NAMES: &str = "address_id source_id settlement street building revision state_json         is_stale availability last_checked_at updated_at shared_schedule fallback_revision fallback_json";
    let mut item = Dict::new();
    let mut state_json = Value::Null;
    let mut fallback_json = Value::Null;
    for (name, value) in NAMES.split_whitespace().zip(values) {
        match name {
            "state_json" => state_json = value,
            "fallback_json" => fallback_json = value,
            _ => {
                item.insert(name.to_string(), cell(value)?);
            }
        }
    }
    let state = address_state_codec_rs::port::api::state(
        rusqlite::types::ValueRef::from(&state_json).into(),
    )?;
    let is_stale = item.get("is_stale").is_some_and(PyValue::truthy);
    item.insert("state".into(), state.unwrap_or(PyValue::Null));
    item.insert("is_stale".into(), PyValue::Bool(is_stale));
    if matches!(item.get("fallback_revision"), Some(PyValue::Null) | None) {
        item.shift_remove("fallback_revision");
    } else {
        let fallback = stored_json(fallback_json)?;
        item.insert("schedule_fallback".into(), fallback);
    }
    Ok(PyValue::Dict(item))
}

/// `_addresses(store, source_id, after, limit)` in one snapshot.
fn stored_addresses(
    store: &IntegrationStore,
    source_id: &str,
    after: Option<&str>,
    limit: i64,
) -> Result<PyValue, PyError> {
    let key = after
        .map(|a| decode_address_cursor(source_id, a))
        .transpose()?;
    let predicate = if key.is_some() { PREDICATE } else { "" };
    let sql = format!("{ADDRESSES_HEAD}{predicate}{ADDRESSES_TAIL}");
    let mut params = vec![Value::Text(source_id.to_string())];
    for part in key.iter().flatten() {
        params.push(Value::Text(part.clone()));
    }
    params.push(Value::Integer(limit + 1));
    let (meta, head, rows) = store.db.snapshot_read(|conn| {
        let meta = feed_meta(conn)?;
        let head = cursor(conn)?;
        let mut statement = conn.prepare(&sql).map_err(sql_error)?;
        let mut found = statement
            .query(params_from_iter(&params))
            .map_err(sql_error)?;
        let mut rows = Vec::new();
        while let Some(row) = found.next().map_err(sql_error)? {
            let values: Vec<Value> = (0..14)
                .map(|i| row.get(i))
                .collect::<Result<_, _>>()
                .map_err(sql_error)?;
            rows.push(values);
        }
        Ok((meta, head, rows))
    })?;
    let more = rows.len() as i64 > limit;
    let keep = usize::try_from(limit).unwrap_or(0);
    let last = match more {
        true => rows.get(keep.wrapping_sub(1)).cloned(),
        false => None,
    };
    let mut items = Vec::new();
    for values in rows.into_iter().take(keep) {
        items.push(house(values)?);
    }
    let epoch = meta_value(&meta, "feed_epoch")?.clone();
    let next_after = match last {
        Some(row) => {
            let part = |i: usize| cell(row.get(i).cloned().unwrap_or(Value::Null));
            s(&address_cursor(source_id, &part(2)?, &part(3)?, &part(4)?)?)
        }
        None => PyValue::Null,
    };
    Ok(dict([
        ("source_id", s(source_id)),
        ("epoch", epoch),
        ("address_cursor", int(head)),
        ("addresses", PyValue::List(items)),
        ("has_more", PyValue::Bool(more)),
        ("next_after", next_after),
    ]))
}

/// `GET /api/integrations/v2/addresses`: one page of the source's stored houses, with their
/// states and reference schedules, after the address cursor.
pub fn addresses(
    principal: &Record,
    manager: &AddressService,
    source_id: &str,
    after: Option<&str>,
    limit: i64,
) -> Answer {
    check_source(principal, manager, source_id)?;
    let result = stored_addresses(&manager.integration_store, source_id, after, limit)
        .map_err(integration_error)?;
    Ok(Written::Json(result))
}
