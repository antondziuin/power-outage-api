//! The address state codec (GLOSSARY: address state, `address_state_codec`): lossless storage of
//! `integration_addresses.state_json`, as `app/address_state_codec.py` defines it. A stored state
//! is its JSON TEXT or, in compressed mode, one zlib stream of it (level 3, no dictionary),
//! decoded with the journal codec. Compressed bytes may differ from CPython's zlib (ADR-012).

pub use journal::{Stored, UndecodableValue};
use journal_codec_rs::port::api as journal;
use py_value::{DecodeError, PyError, PyValue};
use rusqlite::types::{ToSqlOutput, Value as Sql, ValueRef};
use rusqlite::{Connection, OptionalExtension};
use std::borrow::Cow;

/// The `integration_meta` row that switches compressed writes on (value 1).
pub const MODE_KEY: &str = "address_state_compression";
/// Compare-and-swap of one row's representation; it cannot change a revision or timestamp.
pub const REPLACE_SQL: &str = "UPDATE integration_addresses SET state_json=? WHERE rowid=? AND address_id=? AND state_json IS ?";
/// `zlib.compress(raw, 3)`; values under 128 bytes stay TEXT.
pub const LEVEL: i32 = 3;
/// The `ValueError` text of `replace_equivalent`.
pub const NOT_EQUIVALENT: &str = "Address state failed lossless verification";

/// `enabled` (`address_state_codec.py:16`): whether the mode row holds 1 (`row[0] == 1`, so 1.0
/// too).
pub fn enabled(conn: &Connection) -> rusqlite::Result<bool> {
    let sql = "SELECT value FROM integration_meta WHERE name=?";
    let value = conn
        .query_row(sql, [MODE_KEY], |row| row.get::<_, Sql>(0))
        .optional()?;
    Ok(matches!(value, Some(Sql::Integer(1))) || matches!(value, Some(Sql::Real(x)) if x == 1.0))
}

/// What `pack` stores: the text itself or a zlib BLOB.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Packed<'a> {
    Text(&'a str),
    Blob(Vec<u8>),
}

/// `pack` (`address_state_codec.py:21`): small, incompressible or oversized values stay TEXT.
pub fn pack(text: &str) -> Packed<'_> {
    let raw = text.as_bytes();
    if raw.len() < 128 || raw.len() > journal::MAX_TEXT_BYTES {
        return Packed::Text(text);
    }
    let mut out = vec![0; zlib_rs::compress_bound(raw.len())];
    let (blob, _) = zlib_rs::compress_slice(&mut out, raw, zlib_rs::DeflateConfig::new(LEVEL));
    if blob.len() < raw.len() {
        Packed::Blob(blob.to_vec())
    } else {
        Packed::Text(text)
    }
}

/// `text` (`address_state_codec.py:30`): `journal_codec.decode` without a dictionary.
pub fn text(value: Stored<'_>) -> Result<Option<Cow<'_, str>>, UndecodableValue> {
    journal::decode(value, |_| None, journal::MAX_TEXT_BYTES)
}

/// `state` (`address_state_codec.py:34`): the decoded state; `None` for NULL and for an empty
/// TEXT, which legacy readers treated as an absent observation. The error is the original's
/// exception (`UndecodableValue`, `ValueTooLarge`, `JSONDecodeError`, `ValueError`,
/// `RecursionError`).
pub fn state(value: Stored<'_>) -> Result<Option<PyValue>, PyError> {
    match text(value).map_err(|e| PyError::new(e.class(), e.to_string()))? {
        Some(raw) if !raw.is_empty() => py_value::loads(&raw).map(Some).map_err(|e| match e {
            DecodeError::Json(message) => PyError::new("JSONDecodeError", message),
            DecodeError::Other(e) => e,
        }),
        _ => Ok(None),
    }
}

/// Why `replace_equivalent` raised.
#[derive(Debug)]
pub enum ReplaceError {
    Undecodable(UndecodableValue),
    /// `ValueError(NOT_EQUIVALENT)`: the two representations decode to different texts.
    NotEquivalent,
    Sqlite(rusqlite::Error),
}

/// `replace_equivalent` (`address_state_codec.py:40`): stores `new` in place of `old` when both
/// decode to the same text and the row still holds `old`; the number of rows changed (0 or 1).
/// The statement runs on `conn` as is: a caller that needs the transaction Python's `sqlite3`
/// opens implicitly before an UPDATE wraps the call in one.
pub fn replace_equivalent(
    conn: &Connection,
    rowid: i64,
    address_id: &str,
    old: ValueRef<'_>,
    new: ValueRef<'_>,
) -> Result<usize, ReplaceError> {
    let old_text = text(old.into()).map_err(ReplaceError::Undecodable)?;
    if old_text != text(new.into()).map_err(ReplaceError::Undecodable)? {
        return Err(ReplaceError::NotEquivalent);
    }
    let (new, old) = (ToSqlOutput::Borrowed(new), ToSqlOutput::Borrowed(old));
    conn.execute(REPLACE_SQL, rusqlite::params![new, rowid, address_id, old])
        .map_err(ReplaceError::Sqlite)
}
