//! The state feed (GLOSSARY: `StatesFeed`, `HighWater`, `FeedEpoch`): rows numbered by the
//! touch counter, read in one snapshot, with the stored state and reference texts spliced into
//! the encoded body verbatim; and `/status`.

use super::{
    FEED_CURSOR_AHEAD, FEED_MAX_BYTES, FEED_MAX_LIMIT, FEED_PENDING, FEED_SCAN_WINDOW,
    IntegrationStore, cursor, dict, int, limit, meta_value, placeholders, rows, scalar, sources,
    state_text, texts, value_error, watermark,
};
use py_value::{PyError, PyValue};
use rusqlite::types::Value;
use rusqlite::{Connection, Row, params_from_iter};

/// `_feed_state`: readiness and counters, from persisted values only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeedState {
    pub ready: bool,
    pub high_water: i64,
    pub epoch: i64,
    pub cursor: i64,
    pub retention_floor: i64,
}

/// One source of `/status`: houses and stale houses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceCount {
    pub source_id: String,
    pub addresses: i64,
    pub stale_addresses: Option<i64>,
}

/// `status(source_ids)` (also `stats`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub sources: Vec<SourceCount>,
    pub feed: FeedState,
}

impl Status {
    pub fn to_py(&self) -> PyValue {
        let sources = self.sources.iter().map(|s| {
            let stale = s.stale_addresses.map_or(PyValue::Null, int);
            dict([
                ("source_id", PyValue::Str(s.source_id.clone())),
                ("addresses", int(s.addresses)),
                ("stale_addresses", stale),
            ])
        });
        let feed = &self.feed;
        let features = if feed.ready {
            vec![PyValue::Str("state_feed_v1".into())]
        } else {
            Vec::new()
        };
        dict([
            ("sources", PyValue::List(sources.collect())),
            ("cursor", int(feed.cursor)),
            ("retention_floor", int(feed.retention_floor)),
            ("features", PyValue::List(features)),
            (
                "state_feed",
                dict([
                    ("version", int(1)),
                    ("ready", PyValue::Bool(feed.ready)),
                    ("high_water", int(feed.high_water)),
                    ("epoch", int(feed.epoch)),
                    ("max_limit", int(FEED_MAX_LIMIT)),
                ]),
            ),
        ])
    }
}

/// A row of the feed query (`_FEED_COLUMNS`).
struct FeedRow {
    address_id: String,
    source_id: String,
    settlement: String,
    street: String,
    building: String,
    revision: i64,
    is_stale: i64,
    availability: String,
    last_checked_at: Option<String>,
    updated_at: String,
    touch_seq: i64,
    content_seq: i64,
    state_missing: bool,
    state_json: Value,
    has_reference: bool,
    fallback_json: Value,
    fallback_revision: Option<i64>,
}

impl FeedRow {
    fn read(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(FeedRow {
            address_id: r.get("address_id")?,
            source_id: r.get("source_id")?,
            settlement: r.get("settlement")?,
            street: r.get("street")?,
            building: r.get("building")?,
            revision: r.get("revision")?,
            is_stale: r.get("is_stale")?,
            availability: r.get("availability")?,
            last_checked_at: r.get("last_checked_at")?,
            updated_at: r.get("updated_at")?,
            touch_seq: r.get("touch_seq")?,
            content_seq: r.get("content_seq")?,
            state_missing: r.get("state_missing")?,
            state_json: r.get("state_json")?,
            has_reference: r.get("has_reference")?,
            fallback_json: r.get("fallback_json")?,
            fallback_revision: r.get("fallback_revision")?,
        })
    }
}

/// A `str` as `json.dumps(..., ensure_ascii=False)` writes it.
fn json_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `json.dumps(object, ensure_ascii=False, separators=(",", ":"))` of flat values, keys in
/// the given order.
fn compact(items: &[(&str, PyValue)]) -> String {
    let mut out = String::from("{");
    for (i, (key, value)) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        json_str(key, &mut out);
        out.push(':');
        match value {
            PyValue::Str(s) => json_str(s, &mut out),
            PyValue::Null => out.push_str("null"),
            PyValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            other => out.push_str(&other.py_str()),
        }
    }
    out.push('}');
    out
}

fn opt(value: &Option<String>) -> PyValue {
    value
        .as_ref()
        .map_or(PyValue::Null, |s| PyValue::Str(s.clone()))
}

/// `_feed_items(rows, since)`: encoded items within `FEED_MAX_BYTES` (at least one); true when
/// the page was cut.
fn feed_items(rows: &[FeedRow], since: i64) -> Result<(Vec<Vec<u8>>, bool), PyError> {
    let (mut items, mut size) = (Vec::new(), 0usize);
    for row in rows {
        let missing = row.state_missing;
        let included = row.content_seq > since;
        let s = |v: &String| PyValue::Str(v.clone());
        let availability = if missing {
            "pending".to_string()
        } else {
            row.availability.clone()
        };
        let mut text = compact(&[
            ("address_id", s(&row.address_id)),
            ("source_id", s(&row.source_id)),
            ("settlement", s(&row.settlement)),
            ("street", s(&row.street)),
            ("building", s(&row.building)),
            ("revision", int(row.revision)),
            ("is_stale", PyValue::Bool(missing || row.is_stale != 0)),
            ("availability", PyValue::Str(availability)),
            ("last_checked_at", opt(&row.last_checked_at)),
            ("updated_at", s(&row.updated_at)),
            ("touch_seq", int(row.touch_seq)),
            ("content_seq", int(row.content_seq)),
            ("content_included", PyValue::Bool(included)),
        ]);
        if included {
            text.pop();
            text.push_str(",\"state\":");
            let state = state_text(&row.state_json)?.filter(|t| !t.is_empty());
            text.push_str(state.as_deref().unwrap_or("null"));
            match &row.fallback_json {
                Value::Null => {}
                Value::Text(fallback) => {
                    text.push_str(",\"schedule_fallback\":");
                    text.push_str(fallback);
                }
                _ => {
                    let message = "sequence item 4: expected str instance, bytes found";
                    return Err(PyError::new("TypeError", message));
                }
            }
            if row.has_reference {
                text.push_str(",\"fallback_revision\":");
                text.push_str(
                    &row.fallback_revision
                        .map_or("None".to_string(), |r| r.to_string()),
                );
            }
            text.push('}');
        }
        let encoded = text.into_bytes();
        size += encoded.len() + 1;
        if !items.is_empty() && size > FEED_MAX_BYTES {
            return Ok((items, true));
        }
        items.push(encoded);
    }
    Ok((items, false))
}

/// `_feed_body(page, header, items)`.
fn feed_body(page: &[(&str, PyValue)], header: &FeedState, items: &[Vec<u8>]) -> Vec<u8> {
    let mut head: Vec<(&str, PyValue)> = page.to_vec();
    head.extend([
        ("high_water", int(header.high_water)),
        ("epoch", int(header.epoch)),
        ("cursor", int(header.cursor)),
        ("retention_floor", int(header.retention_floor)),
        ("reads_use_cache", PyValue::Bool(true)),
    ]);
    let mut text = compact(&head);
    text.pop();
    let mut out = text.into_bytes();
    out.extend_from_slice(b",\"states\":[");
    out.extend_from_slice(&items.join(&b","[..]));
    out.extend_from_slice(b"]}");
    out
}

fn feed_state(conn: &Connection) -> Result<FeedState, PyError> {
    let text = "SELECT EXISTS(SELECT 1 FROM integration_addresses
            WHERE touch_seq IS NULL OR content_seq IS NULL)";
    let untracked: i64 = scalar(conn, text, [])?;
    Ok(FeedState {
        ready: meta_value(conn, "fallbacks_materialized")? != 0 && untracked == 0,
        high_water: meta_value(conn, "touch_seq")?,
        epoch: meta_value(conn, "feed_epoch")?,
        cursor: cursor(conn)?,
        retention_floor: meta_value(conn, "retention_floor")?,
    })
}

/// `_feed_header`: the feed state, or `FeedPending` while the feed is being prepared.
fn feed_header(conn: &Connection) -> Result<FeedState, PyError> {
    let feed = feed_state(conn)?;
    if !feed.ready {
        return Err(PyError::new(FEED_PENDING, "State feed is being prepared"));
    }
    Ok(feed)
}

impl IntegrationStore {
    /// `status(source_ids)`: houses and stale houses per source, and the feed's state.
    pub fn status(&self, source_ids: &[String]) -> Result<Status, PyError> {
        let sources = sources(source_ids)?;
        self.db.snapshot_read(|conn| {
            let mut found = Vec::new();
            if !sources.is_empty() {
                let text = format!(
                    "SELECT source_id,COUNT(*) AS addresses,SUM(is_stale) AS stale_addresses FROM integration_addresses WHERE source_id IN ({}) GROUP BY source_id",
                    placeholders(sources.len())
                );
                found = rows(conn, &text, params_from_iter(texts(&sources)), |r| {
                    Ok(SourceCount {
                        source_id: r.get(0)?,
                        addresses: r.get(1)?,
                        stale_addresses: r.get(2)?,
                    })
                })?;
            }
            Ok(Status {
                sources: found,
                feed: feed_state(conn)?,
            })
        })
    }

    /// `feed(after, source_ids, since=..., limit=...)`: rows with `touch_seq > after` in one
    /// snapshot, content iff `content_seq > since`; the encoded body.
    pub fn feed(
        &self,
        after: i64,
        source_ids: &[String],
        since: i64,
        page_limit: i64,
    ) -> Result<Vec<u8>, PyError> {
        let sources = sources(source_ids)?;
        limit(page_limit, FEED_MAX_LIMIT)?;
        let (after, since) = (watermark(after, "after")?, watermark(since, "since")?);
        if since > after {
            return Err(value_error("since cannot exceed after"));
        }
        let (header, upper, found) = self.db.snapshot_read(|conn| {
            let header = feed_header(conn)?;
            if after > header.high_water {
                let message = "Feed watermark is ahead of the server";
                return Err(PyError::new(FEED_CURSOR_AHEAD, message));
            }
            let text = "SELECT touch_seq FROM integration_addresses WHERE touch_seq>?
                ORDER BY touch_seq LIMIT 1 OFFSET ?";
            let bound = super::first(conn, text, [after, FEED_SCAN_WINDOW - 1], |r| {
                r.get::<_, i64>(0)
            })?;
            let upper = bound.unwrap_or(header.high_water);
            let mut found = Vec::new();
            if !sources.is_empty() {
                let text = format!(
                    "SELECT {} WHERE a.touch_seq>? AND a.touch_seq<=?
                AND +a.source_id IN ({}) ORDER BY a.touch_seq LIMIT ?",
                    super::sql::FEED_COLUMNS,
                    placeholders(sources.len())
                );
                let mut values = vec![Value::Integer(since), Value::Integer(since)];
                values.extend([Value::Integer(after), Value::Integer(upper)]);
                values.extend(texts(&sources));
                values.push(Value::Integer(page_limit + 1));
                found = rows(conn, &text, params_from_iter(&values), FeedRow::read)?;
            }
            Ok((header, upper, found))
        })?;
        let n = usize::try_from(page_limit).unwrap_or(0);
        let more = found.len() > n;
        let found = &found[..found.len().min(n)];
        let mut next_after = match found.last() {
            Some(last) if more => last.touch_seq,
            _ => upper,
        };
        let (items, cut) = feed_items(found, since)?;
        if cut {
            next_after = found[items.len() - 1].touch_seq;
        }
        let page = [
            ("order", PyValue::Str("touch".into())),
            ("next_after", int(next_after)),
            (
                "has_more",
                PyValue::Bool(more || cut || next_after < header.high_water),
            ),
        ];
        Ok(feed_body(&page, &header, &items))
    }

    /// `feed_by_address(after_id, source_ids, limit=...)`: every numbered row in address_id
    /// order, always with content (the daily safety pass).
    pub fn feed_by_address(
        &self,
        after_id: &str,
        source_ids: &[String],
        page_limit: i64,
    ) -> Result<Vec<u8>, PyError> {
        let sources = sources(source_ids)?;
        limit(page_limit, FEED_MAX_LIMIT)?;
        if after_id.chars().count() > 128 || after_id.chars().any(|c| u32::from(c) < 32) {
            return Err(value_error("Invalid after_id"));
        }
        let (header, upper, found) = self.db.snapshot_read(|conn| {
            let header = feed_header(conn)?;
            let text = "SELECT address_id FROM integration_addresses WHERE address_id>?
                ORDER BY address_id LIMIT 2 OFFSET ?";
            let window = rows(
                conn,
                text,
                rusqlite::params![after_id, FEED_SCAN_WINDOW - 1],
                |r| r.get::<_, String>(0),
            )?;
            let upper = (window.len() == 2).then(|| window[0].clone());
            let bound = if upper.is_some() {
                "AND a.address_id<=?"
            } else {
                ""
            };
            let mut found = Vec::new();
            if !sources.is_empty() {
                let text = format!(
                    "SELECT {} WHERE a.address_id>? {bound} AND a.touch_seq IS NOT NULL
                AND +a.source_id IN ({}) ORDER BY a.address_id LIMIT ?",
                    super::sql::FEED_COLUMNS,
                    placeholders(sources.len())
                );
                let mut values = vec![Value::Integer(0), Value::Integer(0)];
                values.push(Value::Text(after_id.to_string()));
                values.extend(upper.iter().map(|u| Value::Text(u.clone())));
                values.extend(texts(&sources));
                values.push(Value::Integer(page_limit + 1));
                found = rows(conn, &text, params_from_iter(&values), FeedRow::read)?;
            }
            Ok((header, upper, found))
        })?;
        let n = usize::try_from(page_limit).unwrap_or(0);
        let more = found.len() > n;
        let found = &found[..found.len().min(n)];
        let mut next_after = match found.last() {
            Some(last) if more => Some(last.address_id.clone()),
            _ => upper,
        };
        let (items, cut) = feed_items(found, 0)?;
        if cut {
            next_after = Some(found[items.len() - 1].address_id.clone());
        }
        let has_more = next_after.is_some();
        let page = [
            ("order", PyValue::Str("address".into())),
            ("next_after_id", super::opt_str(next_after.as_deref())),
            ("has_more", PyValue::Bool(has_more)),
        ];
        Ok(feed_body(&page, &header, &items))
    }
}
