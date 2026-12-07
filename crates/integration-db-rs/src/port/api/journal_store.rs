//! The journal (GLOSSARY: `Journal`): replay by cursor, retention, and the per-source preset
//! dictionaries of the zdict codec.

use super::{
    CURSOR_EXPIRED, GROUPED_JOURNAL_REQUIRED, INVALID_CURSOR, IntegrationStore, PROBE_TEXT,
    PROVENANCE_EVENT, adler32, cursor, dict, exec, first, int, iso, limit, meta_value, minus,
    placeholders, rows, scalar, sources, stored, texts, timedelta_us, value_error,
};
use indexmap::IndexMap;
use journal_codec_rs::port::api::{self as journal, CodecStatus, UndecodableValue};
use py_value::{PyError, PyValue};
use rusqlite::types::Value;
use rusqlite::{Connection, params, params_from_iter};
use std::collections::{BTreeSet, HashMap};

/// One page of `changes` (the legacy journal).
#[derive(Clone, Debug, PartialEq)]
pub struct JournalPage {
    pub events: Vec<PyValue>,
    pub next_cursor: i64,
    pub has_more: bool,
    pub cursor: i64,
    pub retention_floor: i64,
    pub epoch: i64,
}

impl JournalPage {
    pub fn to_py(&self) -> PyValue {
        dict([
            ("events", PyValue::List(self.events.clone())),
            ("next_cursor", int(self.next_cursor)),
            ("has_more", PyValue::Bool(self.has_more)),
            ("cursor", int(self.cursor)),
            ("retention_floor", int(self.retention_floor)),
            ("epoch", int(self.epoch)),
        ])
    }
}

/// Why `changes` raised: `GroupedJournalRequired` (with its sorted `sources`) or another
/// exception of the original.
#[derive(Clone, Debug, PartialEq)]
pub enum JournalError {
    GroupedJournalRequired(Vec<String>),
    Py(PyError),
}

impl From<PyError> for JournalError {
    fn from(e: PyError) -> Self {
        JournalError::Py(e)
    }
}

impl JournalError {
    /// The exception as `Class: message`.
    pub fn to_py_error(&self) -> PyError {
        match self {
            JournalError::GroupedJournalRequired(_) => PyError::new(
                GROUPED_JOURNAL_REQUIRED,
                "Use the grouped journal for these sources",
            ),
            JournalError::Py(e) => e.clone(),
        }
    }
}

/// The counts of `maintain_journal_codec`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MaintainReport {
    pub sources: i64,
    pub due: i64,
    pub installed: i64,
    pub rejected: i64,
}

fn journal_error(e: UndecodableValue) -> PyError {
    PyError::new(e.class(), e.to_string())
}

fn age_seconds(now: py_datetime::Naive, created_at: &str) -> Result<f64, PyError> {
    let (local, offset) = py_datetime::fromisoformat_checked(created_at).map_err(value_error)?;
    let Some(offset) = offset else {
        let message = "can't subtract offset-naive and offset-aware datetimes";
        return Err(PyError::new("TypeError", message));
    };
    Ok((now.0 - (local.0 - offset)) as f64 / 1e6)
}

impl IntegrationStore {
    /// `changes(after, source_ids, limit=...)`: journal events after a cursor, in cursor
    /// order, without provenance events.
    pub fn changes(
        &self,
        after: i64,
        source_ids: &[String],
        page_limit: i64,
    ) -> Result<JournalPage, JournalError> {
        let sources = sources(source_ids)?;
        limit(page_limit, 100)?;
        if after < 0 {
            return Err(value_error("Invalid event cursor").into());
        }
        let mut grouped = None;
        let page = self.db.snapshot_read(|conn| {
            let wanted: BTreeSet<&String> = sources.iter().collect();
            let found: Vec<String> = self
                .grouped_sources_in(conn)?
                .into_iter()
                .filter(|s| wanted.contains(s))
                .collect();
            if !found.is_empty() {
                grouped = Some(found);
                let class = GROUPED_JOURNAL_REQUIRED;
                return Err(PyError::new(class, "Use the grouped journal for these sources"));
            }
            let cursor = cursor(conn)?;
            let floor: i64 = scalar(
                conn,
                "SELECT value FROM integration_meta WHERE name='retention_floor'",
                [],
            )?;
            if after < floor {
                let message = "Event cursor expired; retrieve a fresh snapshot";
                return Err(PyError::new(CURSOR_EXPIRED, message));
            }
            if after > cursor {
                let message = "Event cursor is ahead of the server";
                return Err(PyError::new(INVALID_CURSOR, message));
            }
            let mut found = Vec::new();
            if !sources.is_empty() {
                let text = format!(
                    "SELECT * FROM integration_events WHERE cursor>? AND kind<>? AND source_id IN ({}) ORDER BY cursor LIMIT ?",
                    placeholders(sources.len())
                );
                let mut values = vec![Value::Integer(after), Value::Text(PROVENANCE_EVENT.into())];
                values.extend(texts(&sources));
                values.push(Value::Integer(page_limit + 1));
                found = rows(conn, &text, params_from_iter(&values), |r| {
                    Ok((
                        r.get::<_, i64>("cursor")?,
                        r.get::<_, String>("event_id")?,
                        r.get::<_, String>("kind")?,
                        r.get::<_, String>("occurred_at")?,
                        r.get::<_, Value>("payload_json")?,
                    ))
                })?;
            }
            let has_more = found.len() > usize::try_from(page_limit).unwrap_or(0);
            found.truncate(usize::try_from(page_limit).unwrap_or(0));
            let mut reader = self.journal_reader(conn);
            let mut events = Vec::new();
            for (cursor, event_id, kind, occurred_at, payload) in &found {
                let mut event = IndexMap::from([
                    ("cursor".to_string(), int(*cursor)),
                    ("event_id".to_string(), PyValue::Str(event_id.clone())),
                    ("kind".to_string(), PyValue::Str(kind.clone())),
                    ("occurred_at".to_string(), PyValue::Str(occurred_at.clone())),
                ]);
                match reader.payload(*cursor, payload)?.into_dict() {
                    Ok(map) => event.extend(map),
                    Err(other) => {
                        let message = format!("'{}' object is not a mapping", other.type_name());
                        return Err(PyError::new("TypeError", message));
                    }
                }
                events.push(PyValue::Dict(event));
            }
            Ok(JournalPage {
                events,
                next_cursor: match found.last() {
                    Some(last) if has_more => last.0,
                    _ => cursor,
                },
                has_more,
                cursor,
                retention_floor: floor,
                epoch: meta_value(conn, "feed_epoch")?,
            })
        });
        match (page, grouped) {
            (Err(_), Some(sources)) => Err(JournalError::GroupedJournalRequired(sources)),
            (page, _) => Ok(page?),
        }
    }

    /// `prune_events(retention_days=...)`: delete a contiguous prefix of the journal older than
    /// the retention, raise the retention floor, and collect unreferenced dictionaries.
    pub fn prune_events(&self, retention_days: i64) -> Result<i64, PyError> {
        if retention_days < 1 {
            return Err(value_error("Retention must be at least one day"));
        }
        let days = timedelta_us(retention_days as f64 * 86_400.0)?;
        let cutoff = iso(minus(self.now(), days)?);
        self.db.transaction(|conn| {
            let text = "SELECT MIN(cursor) FROM integration_events WHERE occurred_at>=?";
            let first_recent: Option<i64> = scalar(conn, text, [&cutoff])?;
            let floor = match first_recent {
                Some(first) => first - 1,
                None => cursor(conn)?,
            };
            let removed = exec(
                conn,
                "DELETE FROM integration_events WHERE cursor<=?",
                [floor],
            )?;
            let text =
                "UPDATE integration_meta SET value=MAX(value,?) WHERE name='retention_floor'";
            exec(conn, text, [floor])?;
            self.collect_dictionaries(conn)?;
            Ok(i64::try_from(removed).unwrap_or(i64::MAX))
        })
    }

    /// `_collect_dictionaries`: delete dictionaries no retained row can reference; the two
    /// newest of a source always stay.
    fn collect_dictionaries(&self, conn: &Connection) -> Result<i64, PyError> {
        let mut deleted = Vec::new();
        let text = "SELECT DISTINCT source_id FROM integration_codec_dicts";
        for source_id in rows(conn, text, [], |r| r.get::<_, String>(0))? {
            let text =
                "SELECT id,first_cursor FROM integration_codec_dicts WHERE source_id=? ORDER BY id";
            let found = rows(conn, text, [&source_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })?;
            let text = "SELECT MIN(cursor) FROM integration_events WHERE source_id=?";
            let low: Option<i64> = scalar(conn, text, [&source_id])?;
            let n = found.len();
            if n >= 2 {
                for (current, successor) in found[..n - 2].iter().zip(&found[1..n - 1]) {
                    if low.is_some_and(|low| successor.1 >= low) {
                        break;
                    }
                    exec(
                        conn,
                        "DELETE FROM integration_codec_dicts WHERE id=?",
                        [current.0],
                    )?;
                    deleted.push(current.0);
                }
            }
        }
        let mut inner = super::lock(&self.inner);
        for id in &deleted {
            inner.dictionaries.remove(id);
        }
        Ok(i64::try_from(deleted.len()).unwrap_or(i64::MAX))
    }

    /// `install_journal_dictionary(source_id, zdict, expected_newest=..., sample_events=...,
    /// sample_bytes=..., probe=...)`: a new newest dictionary of a source, verified before
    /// commit; `None` if another writer installed one first.
    pub fn install_journal_dictionary(
        &self,
        source_id: &str,
        zdict: &[u8],
        expected_newest: Option<i64>,
        sample_events: i64,
        sample_bytes: f64,
        probe: Option<&str>,
    ) -> Result<Option<i64>, PyError> {
        let source_id = super::text(source_id, "source_id", false)?;
        if zdict.is_empty() || zdict.len() > journal::ZDICT_MAX {
            return Err(value_error("Invalid journal dictionary"));
        }
        self.db.transaction(|conn| {
            let text = "SELECT MAX(id) FROM integration_codec_dicts WHERE source_id=?";
            let newest: Option<i64> = scalar(conn, text, [source_id])?;
            if newest != expected_newest {
                return Ok(None);
            }
            let mut candidate = zdict.to_vec();
            let mut attempt = 0usize;
            let taken = "SELECT 1 FROM integration_codec_dicts WHERE adler32=?";
            while first(conn, taken, [adler32(&candidate)], |_| Ok(()))?.is_some() {
                attempt += 1;
                if attempt > 1024 {
                    let message = "No unique journal dictionary key";
                    return Err(PyError::new("RuntimeError", message));
                }
                // Leading zero bytes change the key; the most valuable end is kept.
                let start = (zdict.len() + attempt).saturating_sub(journal::ZDICT_MAX);
                candidate = vec![0; attempt];
                candidate.extend_from_slice(&zdict[start.min(zdict.len())..]);
            }
            let key = adler32(&candidate);
            let text = "INSERT INTO integration_codec_dicts
                (source_id,adler32,format,created_at,first_cursor,sample_events,sample_bytes,zdict)
                VALUES(?,?,?,?,?,?,?,?)";
            let p = params![
                source_id,
                key,
                journal::FORMAT_PAYLOAD,
                iso(self.now()),
                cursor(conn)?,
                sample_events,
                sample_bytes,
                candidate
            ];
            exec(conn, text, p)?;
            let dictionary_id = conn.last_insert_rowid();
            let text = probe.unwrap_or(PROBE_TEXT);
            let encoded = journal::encode(text, Some(&candidate));
            let lookup = |wanted: u32| (i64::from(wanted) == key).then(|| candidate.clone());
            let back = journal::decode(
                journal::Stored::Bytes(&encoded),
                lookup,
                journal::MAX_TEXT_BYTES,
            )
            .map_err(journal_error)?;
            if back.as_deref() != Some(text) {
                let message = "Journal dictionary failed verification";
                return Err(PyError::new("RuntimeError", message));
            }
            Ok(Some(dictionary_id))
        })
    }

    /// `maintain_journal_codec(source_ids)`: build or replace per-source dictionaries
    /// (zdict codec only). Counts only.
    pub fn maintain_journal_codec(&self, source_ids: &[String]) -> Result<MaintainReport, PyError> {
        let mut report = MaintainReport::default();
        if self.journal_codec != super::Codec::Zdict {
            return Ok(report);
        }
        for source_id in sources(source_ids)? {
            report.sources += 1;
            let (newest, events, recent) = self.db.snapshot_read(|conn| {
                let text = "SELECT id,adler32,created_at,first_cursor,sample_bytes FROM integration_codec_dicts
                    WHERE source_id=? ORDER BY id DESC LIMIT 1";
                let newest = first(conn, text, [&source_id], |r| {
                    Ok(Newest {
                        id: r.get(0)?,
                        adler32: r.get(1)?,
                        created_at: r.get(2)?,
                        first_cursor: r.get(3)?,
                        sample_bytes: r.get(4)?,
                    })
                })?;
                let first_cursor = newest.as_ref().map_or(0, |n| n.first_cursor);
                let text = "SELECT COUNT(*) FROM (SELECT 1 FROM integration_events
                    WHERE source_id=? AND cursor>? LIMIT ?)";
                let p = params![source_id, first_cursor, journal::SAMPLE_EVENTS];
                let events: i64 = scalar(conn, text, p)?;
                let text = "SELECT AVG(size) FROM (SELECT length(payload_json) AS size FROM (
                        SELECT payload_json FROM integration_events WHERE source_id=? AND cursor>?
                        ORDER BY cursor DESC LIMIT ?) WHERE typeof(payload_json)='blob' LIMIT ?)";
                let p = params![source_id, first_cursor, journal::SAMPLE_EVENTS, journal::DRIFT_ROWS];
                let recent: Option<f64> = scalar(conn, text, p)?;
                Ok((newest, events, recent))
            })?;
            let age = match &newest {
                Some(n) => age_seconds(self.now(), &n.created_at)?,
                None => 0.0,
            };
            let sample = newest.as_ref().map_or(0.0, |n| n.sample_bytes);
            if !journal::rebuild_due(newest.is_some(), events, recent, sample, age) {
                continue;
            }
            report.due += 1;
            let (values, used, current) = self.db.snapshot_read(|conn| {
                let text = "SELECT payload_json FROM integration_events
                    WHERE source_id=? ORDER BY cursor DESC LIMIT ?";
                let mut values = rows(
                    conn,
                    text,
                    params![source_id, journal::SAMPLE_EVENTS],
                    |r| r.get::<_, Value>(0),
                )?;
                values.reverse();
                let mut keys = BTreeSet::new();
                for value in &values {
                    if let Value::Blob(bytes) = value
                        && let Ok(Some(key)) = journal::dictionary_id(bytes)
                    {
                        keys.insert(key);
                    }
                }
                let mut used = HashMap::new();
                for key in keys {
                    if let Some(zdict) = self.dictionary_for(conn, key)? {
                        used.insert(key, zdict);
                    }
                }
                let current = match &newest {
                    Some(n) => self.dictionary_bytes(conn, n.id, n.adler32)?,
                    None => None,
                };
                Ok((values, used, current))
            })?;
            let mut texts = Vec::new();
            for value in &values {
                let found = journal::decode(
                    stored(value),
                    |key| used.get(&key).cloned(),
                    journal::MAX_TEXT_BYTES,
                );
                if let Ok(Some(text)) = found {
                    texts.push(text.into_owned());
                }
            }
            let budget = i64::try_from(journal::ZDICT_MAX).unwrap_or(i64::MAX);
            let candidate = journal::build_dictionary(&texts, budget)
                .map_err(|e| PyError::new(e.class, e.message))?;
            let size = if candidate.is_empty() {
                0.0
            } else {
                journal::mean_encoded_size(&texts, Some(&candidate))
            };
            let worse = match (&newest, &current) {
                (Some(_), Some(current)) => {
                    size > journal::MIN_IMPROVEMENT
                        * journal::mean_encoded_size(&texts, Some(current))
                }
                _ => false,
            };
            if candidate.is_empty() || worse {
                report.rejected += 1;
                continue;
            }
            let probe = texts.last().map(String::as_str);
            let count = i64::try_from(texts.len()).unwrap_or(i64::MAX);
            let expected = newest.as_ref().map(|n| n.id);
            if self
                .install_journal_dictionary(&source_id, &candidate, expected, count, size, probe)?
                .is_some()
            {
                report.installed += 1;
            }
        }
        Ok(report)
    }

    /// `journal_codec_status()`: the codec of new rows, and rows and bytes per stored
    /// representation and dictionaries per source.
    pub fn journal_codec_status(&self) -> Result<(&'static str, CodecStatus), PyError> {
        let status = self
            .db
            .snapshot_read(|conn| journal::codec_status(conn).map_err(super::sql))?;
        Ok((self.journal_codec.name(), status))
    }
}

/// The newest dictionary of a source, as `maintain_journal_codec` reads it.
struct Newest {
    id: i64,
    adler32: i64,
    created_at: String,
    first_cursor: i64,
    sample_bytes: f64,
}

/// `_journal_reader(conn)`: the payload of rows of the caller's snapshot, dictionaries looked
/// up once per key. Made by [`IntegrationStore::journal_reader`].
pub struct JournalReader<'a> {
    store: &'a IntegrationStore,
    conn: &'a Connection,
    found: HashMap<u32, Option<Vec<u8>>>,
}

impl IntegrationStore {
    /// `_journal_reader(conn)` over a connection of the caller's snapshot (`snapshot_read`).
    pub fn journal_reader<'a>(&'a self, conn: &'a Connection) -> JournalReader<'a> {
        JournalReader {
            store: self,
            conn,
            found: HashMap::new(),
        }
    }
}

impl JournalReader<'_> {
    /// `payload(row)`: `json.loads` of the stored `payload_json` of the row with this `cursor`
    /// (the stored text, never re-serialized); `UndecodableValue` "journal row N undecodable",
    /// logged at ERROR, when it does not decode.
    pub fn payload(&mut self, cursor: i64, value: &Value) -> Result<PyValue, PyError> {
        let key = match value {
            Value::Blob(bytes) => journal::dictionary_id(bytes).ok().flatten(),
            _ => None,
        };
        if let Some(key) = key
            && !self.found.contains_key(&key)
        {
            let zdict = self.store.dictionary_for(self.conn, key)?;
            self.found.insert(key, zdict);
        }
        let zdict = key.and_then(|k| self.found.get(&k).cloned().flatten());
        let decoded = journal::decode(stored(value), |_| zdict, journal::MAX_TEXT_BYTES);
        let parsed = match decoded {
            Ok(Some(text)) => match py_value::loads(&text) {
                Ok(value) => Ok(value),
                Err(py_value::DecodeError::Json(_)) => Err(()),
                Err(py_value::DecodeError::Other(e)) if e.class == "ValueError" => Err(()),
                Err(py_value::DecodeError::Other(e)) => return Err(e),
            },
            Ok(None) => {
                let message = "the JSON object must be str, bytes or bytearray, not NoneType";
                return Err(PyError::new("TypeError", message));
            }
            Err(_) => Err(()),
        };
        parsed.map_err(|()| {
            let text = format!("journal row {cursor} undecodable");
            (self.store.env.log)(log::Level::Error, &text);
            PyError::new("UndecodableValue", text)
        })
    }
}
