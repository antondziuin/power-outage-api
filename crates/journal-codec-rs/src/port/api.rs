//! The journal codec (GLOSSARY: `JournalCodec`): the lossless storage codec of
//! `integration_events.payload_json`, as `app/journal_codec.py` defines it.
//!
//! A stored payload is the writer's canonical JSON text: either that TEXT (codec `text`) or one
//! zlib stream (RFC 1950) of its UTF-8 bytes (`zlib`), optionally against a per-source preset
//! dictionary whose Adler-32 is the stream's DICTID (`zdict`). Compressed bytes may differ from
//! CPython's zlib (ADR-012); decoded text is identical.

use py_json::{self as pyjson, JsonError, PyJson};
use rusqlite::{Connection, types::ValueRef};
use zlib_rs::{Deflate, DeflateConfig, DeflateFlush, Inflate, InflateError, InflateFlush, Status};

pub const LEVEL: i32 = 6;
pub const WBITS: u8 = 15;
pub const MEMLEVEL: i32 = 9;
/// The zlib window: a larger dictionary is useless.
pub const ZDICT_MAX: usize = 32 * 1024;
/// Decompression-bomb bound.
pub const MAX_TEXT_BYTES: usize = 16 * 1024 * 1024;
pub const MIN_EVENTS_FOR_DICTIONARY: i64 = 200;
pub const SAMPLE_EVENTS: i64 = 2000;
pub const DRIFT_EVENTS: i64 = 1000;
pub const DRIFT_ROWS: i64 = 500;
pub const DRIFT_RATIO: f64 = 1.25;
pub const MIN_IMPROVEMENT: f64 = 0.90;
pub const MIN_DICTIONARY_AGE_SECONDS: f64 = 3600.0;
/// `integration_codec_dicts.format`: the whole canonical payload (2 is reserved).
pub const FORMAT_PAYLOAD: i64 = 1;
pub const CODECS: [&str; 3] = ["text", "zlib", "zdict"];

/// `UndecodableValue` and its subclass `ValueTooLarge` (`journal_codec.py:30-35`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UndecodableValue {
    NotZlib,
    TruncatedHeader,
    NoDictionary,
    Unsupported,
    Damaged,
    /// `ValueTooLarge`: the decoded text would exceed the caller's bound.
    TooLarge,
    Truncated,
    NotUtf8,
}

impl UndecodableValue {
    /// The Python class the original raises.
    pub fn class(&self) -> &'static str {
        if *self == Self::TooLarge {
            "ValueTooLarge"
        } else {
            "UndecodableValue"
        }
    }
}

impl std::fmt::Display for UndecodableValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotZlib => "Value is not a zlib stream",
            Self::TruncatedHeader => "Truncated zlib header",
            Self::NoDictionary => "Journal dictionary is not available",
            Self::Unsupported => "Unsupported stored value",
            Self::Damaged => "Damaged zlib stream",
            Self::TooLarge => "Decoded value exceeds the size bound",
            Self::Truncated => "Truncated stream or trailing data",
            Self::NotUtf8 => "Decoded value is not UTF-8",
        })
    }
}

impl std::error::Error for UndecodableValue {}

/// `dictionary_id` (`journal_codec.py:47`): validates the RFC 1950 header (CM=8, CINFO<=7,
/// FCHECK); the DICTID when FDICT is set, else `None`.
pub fn dictionary_id(value: &[u8]) -> Result<Option<u32>, UndecodableValue> {
    let &[cmf, flg, ..] = value else {
        return Err(UndecodableValue::NotZlib);
    };
    if cmf & 0x0F != 8 || cmf >> 4 > 7 || ((u16::from(cmf) << 8) | u16::from(flg)) % 31 != 0 {
        return Err(UndecodableValue::NotZlib);
    }
    if flg & 0x20 == 0 {
        return Ok(None);
    }
    match value.get(2..6) {
        Some(&[a, b, c, d]) => Ok(Some(u32::from_be_bytes([a, b, c, d]))),
        _ => Err(UndecodableValue::TruncatedHeader),
    }
}

/// `encode` (`journal_codec.py:58`): one zlib stream of the UTF-8 text (level 6, window 15,
/// memLevel 9), against the preset dictionary when one is given and not empty.
pub fn encode(text: &str, zdict: Option<&[u8]>) -> Vec<u8> {
    let config = DeflateConfig {
        level: LEVEL,
        window_bits: i32::from(WBITS),
        mem_level: MEMLEVEL,
        ..DeflateConfig::default()
    };
    let mut deflate = Deflate::new_with_config(config);
    if let Some(zdict) = zdict.filter(|d| !d.is_empty()) {
        // INFALLIBLE: a dictionary is accepted before the first byte of a zlib stream.
        let _ = deflate.set_dictionary(zdict);
    }
    let input = text.as_bytes();
    let mut out = vec![0; zlib_rs::compress_bound(input.len()) + 6];
    // INFALLIBLE: `out` holds the compress bound, so one Finish call completes the stream.
    let _ = deflate.compress(input, &mut out, DeflateFlush::Finish);
    out.truncate(usize::try_from(deflate.total_out()).unwrap_or(out.len()));
    out
}

/// A stored `payload_json` value as SQLite returns it.
pub enum Stored<'a> {
    Null,
    Text(&'a str),
    Bytes(&'a [u8]),
    /// INTEGER or REAL: never written by the journal.
    Other,
}

impl<'a> From<ValueRef<'a>> for Stored<'a> {
    fn from(value: ValueRef<'a>) -> Self {
        match value {
            ValueRef::Null => Self::Null,
            ValueRef::Text(t) => std::str::from_utf8(t).map_or(Self::Other, Self::Text),
            ValueRef::Blob(b) => Self::Bytes(b),
            ValueRef::Integer(_) | ValueRef::Real(_) => Self::Other,
        }
    }
}

/// `decode` (`journal_codec.py:71`): TEXT and NULL come back unchanged; a stream must decode
/// completely and exactly, against `dictionary(DICTID)` when its header names one.
pub fn decode<'a>(
    value: Stored<'a>,
    dictionary: impl FnOnce(u32) -> Option<Vec<u8>>,
    max_bytes: usize,
) -> Result<Option<std::borrow::Cow<'a, str>>, UndecodableValue> {
    let value = match value {
        Stored::Null => return Ok(None),
        Stored::Text(text) => return Ok(Some(text.into())),
        Stored::Bytes(value) => value,
        Stored::Other => return Err(UndecodableValue::Unsupported),
    };
    let zdict = match dictionary_id(value)? {
        Some(key) => Some(
            dictionary(key)
                .filter(|d| !d.is_empty())
                .ok_or(UndecodableValue::NoDictionary)?,
        ),
        None => None,
    };
    let limit = max_bytes.saturating_add(1);
    let mut inflate = Inflate::new(true, WBITS);
    let mut raw = Vec::new();
    let mut chunk = vec![0; limit.min(64 * 1024)];
    let mut eof = false;
    // CPython's `decompress(value, max_bytes + 1)`: stop at the stream end, at the bound, or
    // when the input is used up.
    while raw.len() < limit {
        let consumed = usize::try_from(inflate.total_in()).unwrap_or(value.len());
        let room = (limit - raw.len()).min(chunk.len());
        let before = inflate.total_out();
        let status = inflate.decompress(
            &value[consumed..],
            &mut chunk[..room],
            InflateFlush::SyncFlush,
        );
        let produced = usize::try_from(inflate.total_out() - before).unwrap_or(0);
        raw.extend_from_slice(&chunk[..produced]);
        match status {
            Ok(Status::StreamEnd) => {
                eof = true;
                break;
            }
            Err(InflateError::NeedDict { .. }) => {
                let zdict = zdict.as_deref().unwrap_or_default();
                inflate
                    .set_dictionary(zdict)
                    .map_err(|_| UndecodableValue::Damaged)?;
            }
            Err(_) => return Err(UndecodableValue::Damaged),
            Ok(_) if produced == 0 && inflate.total_in() as usize == consumed => break,
            Ok(_) => {}
        }
    }
    if raw.len() > max_bytes {
        return Err(UndecodableValue::TooLarge);
    }
    if !eof || inflate.total_in() as usize != value.len() {
        return Err(UndecodableValue::Truncated);
    }
    String::from_utf8(raw)
        .map(|s| Some(s.into()))
        .map_err(|_| UndecodableValue::NotUtf8)
}

fn is_str(value: Option<&PyJson>) -> bool {
    matches!(value, Some(PyJson::Str(_)))
}

/// `blank_house_identity` (`journal_codec.py:102`): the canonical payload without the house:
/// id, building and time of day of the checks.
pub fn blank_house_identity(payload_text: &str) -> Result<String, JsonError> {
    let mut payload = pyjson::loads(payload_text)?;
    let PyJson::Dict(map) = &mut payload else {
        return Ok(pyjson::canonical(&payload));
    };
    if is_str(map.get("address_id")) {
        map.insert("address_id".into(), PyJson::Str("0".repeat(32)));
    }
    if is_str(map.get("building")) {
        map.insert("building".into(), PyJson::Str(String::new()));
    }
    if let Some(PyJson::Dict(state)) = map.get_mut("state")
        && let Some(PyJson::Dict(address)) = state.get_mut("address")
        && address.contains_key("building")
    {
        address.insert("building".into(), PyJson::Str(String::new()));
    }
    for name in ["last_checked_at", "updated_at"] {
        if let Some(PyJson::Str(value)) = map.get_mut(name) {
            // Python indexes code points.
            let chars: Vec<char> = value.chars().collect();
            if chars.len() >= 19 && chars[10] == 'T' {
                let head: String = chars[..11].iter().collect();
                let tail: String = chars[19..].iter().collect();
                *value = format!("{head}00:00:00{tail}");
            }
        }
    }
    Ok(pyjson::canonical(&payload))
}

/// `build_dictionary` (`journal_codec.py:121`): one blanked payload per template (the house
/// state without its address), the most frequent last, only the last `budget` bytes kept.
///
/// `budget` follows Python's slice `[-budget:]`: 0 keeps everything, a negative budget drops
/// that many leading bytes. Templates are keyed by their canonical text (the original keys
/// by its SHA-256, which is the same partition).
pub fn build_dictionary<S: AsRef<str>>(
    payload_texts: &[S],
    budget: i64,
) -> Result<Vec<u8>, JsonError> {
    let mut order: Vec<(String, usize, usize)> = Vec::new(); // template, count, latest text
    let mut index = std::collections::HashMap::new();
    for (i, text) in payload_texts.iter().enumerate() {
        let payload = match pyjson::loads(text.as_ref()) {
            Ok(payload) => payload,
            Err(e) if matches!(e.class, "JSONDecodeError" | "ValueError") => continue,
            Err(e) => return Err(e),
        };
        let Ok(mut map) = payload.into_dict() else {
            continue;
        };
        let template = match map.remove("state").map(PyJson::into_dict) {
            Some(Ok(mut state)) => {
                state.remove("address");
                PyJson::Dict(state)
            }
            Some(Err(other)) => other,
            None => PyJson::Null,
        };
        let key = pyjson::canonical(&template);
        let slot = *index.entry(key.clone()).or_insert_with(|| {
            order.push((key, 0, i));
            order.len() - 1
        });
        order[slot].1 += 1;
        order[slot].2 = i;
    }
    // Counter.most_common(): count descending, ties in first-seen order (a stable sort).
    order.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let mut pieces: Vec<Vec<u8>> = Vec::new();
    let mut size: i128 = 0;
    for (_, _, latest) in &order {
        let piece = blank_house_identity(payload_texts[*latest].as_ref())?.into_bytes();
        size += piece.len() as i128;
        pieces.push(piece);
        if size >= i128::from(budget) {
            break;
        }
    }
    let joined: Vec<u8> = pieces.into_iter().rev().flatten().collect();
    let len = joined.len() as i128;
    let start = match -i128::from(budget) {
        s if s < 0 => (s + len).max(0),
        s => s.min(len),
    };
    Ok(joined[usize::try_from(start).unwrap_or(0)..].to_vec())
}

/// `mean_encoded_size` (`journal_codec.py:152`).
pub fn mean_encoded_size<S: AsRef<str>>(payload_texts: &[S], zdict: Option<&[u8]>) -> f64 {
    if payload_texts.is_empty() {
        return 0.0;
    }
    let total: usize = payload_texts
        .iter()
        .map(|t| encode(t.as_ref(), zdict).len())
        .sum();
    total as f64 / payload_texts.len() as f64
}

/// `rebuild_due` (`journal_codec.py:158`): bootstrap after enough events; replace only an aged
/// dictionary whose rows have grown.
pub fn rebuild_due(
    has_dictionary: bool,
    events: i64,
    recent_mean: Option<f64>,
    sample_bytes: f64,
    age_seconds: f64,
) -> bool {
    if !has_dictionary {
        return events >= MIN_EVENTS_FOR_DICTIONARY;
    }
    events >= DRIFT_EVENTS
        && age_seconds >= MIN_DICTIONARY_AGE_SECONDS
        && recent_mean.is_some_and(|mean| mean > DRIFT_RATIO * sample_bytes)
}

/// One source in [`codec_status`], with the keys in the original's order.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct SourceCodecStatus {
    pub source_id: String,
    pub text_rows: i64,
    pub text_bytes: i64,
    pub zlib_rows: i64,
    pub zlib_bytes: i64,
    pub zdict_rows: i64,
    pub zdict_bytes: i64,
    pub dictionaries: i64,
    pub dictionary_bytes: i64,
}

/// [`codec_status`]: sources sorted by id, and the verify-on-write fallback count.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct CodecStatus {
    pub sources: Vec<SourceCodecStatus>,
    pub text_fallbacks: i64,
}

fn entry(
    sources: &mut std::collections::BTreeMap<String, SourceCodecStatus>,
    id: String,
) -> &mut SourceCodecStatus {
    sources
        .entry(id.clone())
        .or_insert_with(|| SourceCodecStatus {
            source_id: id,
            ..Default::default()
        })
}

fn has_table(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.prepare("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1")?
        .exists([name])
}

/// `codec_status` (`journal_codec.py:171`): rows and bytes per representation and dictionaries
/// per source. Aggregates only: payloads are never read; FDICT is bit 5 of the second byte.
pub fn codec_status(conn: &Connection) -> rusqlite::Result<CodecStatus> {
    let mut sources = std::collections::BTreeMap::<String, SourceCodecStatus>::new();
    if has_table(conn, "integration_events")? {
        let mut stmt = conn.prepare(
            "SELECT source_id, kind, COUNT(*), COALESCE(SUM(size), 0) FROM (
                SELECT source_id,
                    CASE WHEN typeof(payload_json)<>'blob' THEN 'text'
                         WHEN substr(hex(substr(payload_json,2,1)),1,1) IN ('2','3','6','7','A','B','E','F')
                            THEN 'zdict' ELSE 'zlib' END AS kind,
                    CASE WHEN typeof(payload_json)='blob' THEN length(payload_json)
                         ELSE octet_length(payload_json) END AS size
                FROM integration_events)
            GROUP BY source_id, kind",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let item = entry(&mut sources, row.get(0)?);
            let (count, size): (i64, i64) = (row.get(2)?, row.get(3)?);
            match row.get::<_, String>(1)?.as_str() {
                "text" => (item.text_rows, item.text_bytes) = (count, size),
                "zdict" => (item.zdict_rows, item.zdict_bytes) = (count, size),
                _ => (item.zlib_rows, item.zlib_bytes) = (count, size),
            }
        }
    }
    if has_table(conn, "integration_codec_dicts")? {
        let mut stmt = conn.prepare("SELECT source_id,COUNT(*),SUM(length(zdict)) FROM integration_codec_dicts GROUP BY source_id")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let item = entry(&mut sources, row.get(0)?);
            (item.dictionaries, item.dictionary_bytes) = (row.get(1)?, row.get(2)?);
        }
    }
    let mut text_fallbacks = 0;
    if has_table(conn, "integration_meta")? {
        let mut stmt = conn
            .prepare("SELECT value FROM integration_meta WHERE name='journal_codec_fallbacks'")?;
        if let Some(row) = stmt.query([])?.next()? {
            text_fallbacks = row.get(0)?;
        }
    }
    Ok(CodecStatus {
        sources: sources.into_values().collect(),
        text_fallbacks,
    })
}
