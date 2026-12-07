//! Street watches of trusted services (GLOSSARY: `Interest`): a service's request to keep a
//! street polled, bounded by its allowance and never a personal quota.

use super::{
    IntegrationStore, WATCH_LIMIT_REACHED, dict, exec, first, iso, opt_str, rows, text,
    timedelta_us, value_error,
};
use py_value::{PyError, PyValue};
use rusqlite::types::Value;
use rusqlite::{Connection, params};
use std::collections::BTreeSet;

/// One street a service asks to keep polled (`{"source_id", "settlement", "street"}`).
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Interest {
    pub source_id: String,
    pub settlement: String,
    pub street: String,
}

/// A street of `watched_streets`.
pub type Street = Interest;

impl Interest {
    pub fn to_py(&self) -> PyValue {
        dict([
            ("source_id", PyValue::Str(self.source_id.clone())),
            ("settlement", PyValue::Str(self.settlement.clone())),
            ("street", PyValue::Str(self.street.clone())),
        ])
    }

    /// The original's checks of one watch item: `source_id`, `settlement` (may be empty),
    /// `street` (may be empty only with a settlement).
    pub fn checked(source_id: &str, settlement: &str, street: &str) -> Result<Interest, PyError> {
        let source_id = text(source_id, "source_id", false)?;
        let settlement = text(settlement, "settlement", true)?;
        let street = text(street, "street", !settlement.is_empty())?;
        Ok(Interest {
            source_id: source_id.into(),
            settlement: settlement.into(),
            street: street.into(),
        })
    }
}

/// `register_watches(authorize=...)`: runs first in the write transaction; its error aborts it.
pub type Authorize<'a> = &'a dyn Fn(&Connection) -> Result<(), PyError>;

/// A row of `integration_watches` as `watches` and `register_watches` return it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchRow {
    pub id: String,
    pub source_id: String,
    pub settlement: String,
    pub street: String,
    pub created_at: String,
    pub expires_at: Option<String>,
}

impl WatchRow {
    pub fn to_py(&self) -> PyValue {
        dict([
            ("id", PyValue::Str(self.id.clone())),
            ("source_id", PyValue::Str(self.source_id.clone())),
            ("settlement", PyValue::Str(self.settlement.clone())),
            ("street", PyValue::Str(self.street.clone())),
            ("created_at", PyValue::Str(self.created_at.clone())),
            ("expires_at", opt_str(self.expires_at.as_deref())),
        ])
    }

    fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(WatchRow {
            id: r.get(0)?,
            source_id: r.get(1)?,
            settlement: r.get(2)?,
            street: r.get(3)?,
            created_at: r.get(4)?,
            expires_at: r.get(5)?,
        })
    }
}

fn permission(message: &str) -> PyError {
    PyError::new("PermissionError", message)
}

fn loads(value: &Value) -> Result<PyValue, PyError> {
    match value {
        Value::Text(text) => db_rs::port::api::loads(text),
        _ => Err(PyError::new(
            "TypeError",
            "the JSON object must be str, bytes or bytearray",
        )),
    }
}

/// `needle in container` of a decoded JSON value.
fn contains(container: &PyValue, needle: &str) -> Result<bool, PyError> {
    Ok(match container {
        PyValue::List(items) => items
            .iter()
            .any(|i| matches!(i, PyValue::Str(s) if s == needle)),
        PyValue::Dict(map) => map.contains_key(needle),
        PyValue::Str(s) => s.contains(needle),
        other => {
            let message = format!("argument of type '{}' is not iterable", other.type_name());
            return Err(PyError::new("TypeError", message));
        }
    })
}

/// The str members of `set(container)` of a decoded JSON value, with its `TypeError`s.
fn members(container: &PyValue) -> Result<BTreeSet<String>, PyError> {
    Ok(match container {
        PyValue::List(items) => {
            let mut out = BTreeSet::new();
            for item in items {
                match item {
                    PyValue::List(_) | PyValue::Dict(_) => {
                        let message = format!("unhashable type: '{}'", item.type_name());
                        return Err(PyError::new("TypeError", message));
                    }
                    PyValue::Str(s) => {
                        out.insert(s.clone());
                    }
                    _ => {}
                }
            }
            out
        }
        PyValue::Dict(map) => map.keys().cloned().collect(),
        PyValue::Str(s) => s.chars().map(String::from).collect(),
        other => {
            let message = format!("'{}' object is not iterable", other.type_name());
            return Err(PyError::new("TypeError", message));
        }
    })
}

fn has_clients(conn: &Connection) -> Result<bool, PyError> {
    let text = "SELECT 1 FROM sqlite_master WHERE type='table' AND name='integration_clients'";
    Ok(first(conn, text, [], |_| Ok(()))?.is_some())
}

/// `_watch_principal(conn, client_id, sources)`: no watch mutation without an active,
/// explicitly scoped identity; its `max_watches`.
fn watch_principal(
    conn: &Connection,
    client_id: &str,
    sources: &BTreeSet<&str>,
) -> Result<i64, PyError> {
    if !has_clients(conn)? {
        return Err(permission("Service authentication is not initialized"));
    }
    let text = "SELECT * FROM integration_clients WHERE id=?";
    let row = first(conn, text, [client_id], |r| {
        Ok((
            r.get::<_, Value>("enabled")?,
            r.get::<_, Value>("token_hash")?,
            r.get::<_, Value>("scopes")?,
            r.get::<_, Value>("allowed_sources")?,
            r.get::<_, i64>("max_watches")?,
        ))
    })?;
    let truthy = |v: &Value| match v {
        Value::Null => false,
        Value::Integer(i) => *i != 0,
        Value::Real(x) => *x != 0.0,
        Value::Text(s) => !s.is_empty(),
        Value::Blob(b) => !b.is_empty(),
    };
    let Some((enabled, token_hash, scopes, allowed, max_watches)) = row else {
        return Err(permission("Service client is disabled or revoked"));
    };
    if !truthy(&enabled) || !truthy(&token_hash) {
        return Err(permission("Service client is disabled or revoked"));
    }
    let denied = || permission("Service client cannot watch this source");
    if !contains(&loads(&scopes)?, "watches:write")? {
        return Err(denied());
    }
    let allowed = members(&loads(&allowed)?)?;
    if !sources.iter().all(|s| allowed.contains(*s)) {
        return Err(denied());
    }
    Ok(max_watches)
}

/// Whether a client row may keep a watch of this source (`watched_streets`,
/// `watches_street`).
fn may_watch(scopes: &Value, allowed: &Value, source_id: &str) -> Result<bool, PyError> {
    Ok(contains(&loads(scopes)?, "watches:write")? && contains(&loads(allowed)?, source_id)?)
}

impl IntegrationStore {
    /// `register_watches(client_id, watches, max_watches, replace=..., ttl_seconds=...,
    /// authorize=...)`: the client's watches after an atomic update within its allowance.
    pub fn register_watches(
        &self,
        client_id: &str,
        watches: &[Interest],
        max_watches: i64,
        replace: bool,
        ttl_seconds: Option<i64>,
        authorize: Option<Authorize<'_>>,
    ) -> Result<Vec<WatchRow>, PyError> {
        let client_id = text(client_id, "client_id", false)?;
        if max_watches < 0 {
            return Err(value_error("Invalid watch allowance"));
        }
        if watches.len() > 100 {
            return Err(value_error("At most 100 watches per request"));
        }
        if ttl_seconds.is_some_and(|t| !(60..=3600).contains(&t)) {
            let message = "Temporary street demand must last between 60 and 3600 seconds";
            return Err(value_error(message));
        }
        let mut prepared = BTreeSet::new();
        for item in watches {
            prepared.insert(Interest::checked(
                &item.source_id,
                &item.settlement,
                &item.street,
            )?);
        }
        let observed = self.now();
        let now = iso(observed);
        let expires = match ttl_seconds {
            None => None,
            Some(ttl) => Some(iso(super::minus(observed, -timedelta_us(ttl as f64)?)?)),
        };
        self.db.transaction(|conn| {
            if let Some(authorize) = authorize {
                authorize(conn)?;
            }
            let sources: BTreeSet<&str> = prepared.iter().map(|k| k.source_id.as_str()).collect();
            let allowance = watch_principal(conn, client_id, &sources)?;
            let text = "DELETE FROM integration_watches WHERE client_id=? AND expires_at<=?";
            exec(conn, text, [client_id, &now])?;
            let max_watches = max_watches.min(allowance);
            let text = "SELECT source_id,settlement,street FROM integration_watches WHERE client_id=?";
            let existing: BTreeSet<Interest> = rows(conn, text, [client_id], |r| {
                Ok(Interest {
                    source_id: r.get(0)?,
                    settlement: r.get(1)?,
                    street: r.get(2)?,
                })
            })?
            .into_iter()
            .collect();
            let total = if replace {
                prepared.len()
            } else {
                existing.union(&prepared).count()
            };
            if i64::try_from(total).unwrap_or(i64::MAX) > max_watches {
                let message = "Service street watch allowance exceeded";
                return Err(PyError::new(WATCH_LIMIT_REACHED, message));
            }
            if replace {
                let text = "DELETE FROM integration_watches WHERE client_id=? AND source_id=? AND settlement=? AND street=?";
                for key in existing.difference(&prepared) {
                    let p = [client_id, &key.source_id, &key.settlement, &key.street];
                    exec(conn, text, p)?;
                }
            }
            let text = "INSERT INTO integration_watches(id,client_id,source_id,settlement,street,created_at,expires_at)
                    VALUES(?,?,?,?,?,?,?) ON CONFLICT(client_id,source_id,settlement,street) DO UPDATE SET
                    expires_at=CASE WHEN integration_watches.expires_at IS NULL OR excluded.expires_at IS NULL
                        THEN NULL ELSE MAX(integration_watches.expires_at,excluded.expires_at) END";
            for key in &prepared {
                let p = params![
                    self.token(),
                    client_id,
                    key.source_id,
                    key.settlement,
                    key.street,
                    now,
                    expires
                ];
                exec(conn, text, p)?;
            }
            let text = "SELECT id,source_id,settlement,street,created_at,expires_at FROM integration_watches WHERE client_id=? ORDER BY source_id,settlement,street";
            rows(conn, text, [client_id], WatchRow::read)
        })
    }

    /// `watches(client_id)`: the client's unexpired watches.
    pub fn watches(&self, client_id: &str) -> Result<Vec<WatchRow>, PyError> {
        let now = iso(self.now());
        self.db.read(|conn| {
            let text = "SELECT id,source_id,settlement,street,created_at,expires_at FROM integration_watches WHERE client_id=? AND (expires_at IS NULL OR expires_at>?) ORDER BY source_id,settlement,street";
            rows(conn, text, [client_id, &now], WatchRow::read)
        })
    }

    /// `delete_watch(client_id, watch_id)`: whether a watch of the client was deleted.
    pub fn delete_watch(&self, client_id: &str, watch_id: &str) -> Result<bool, PyError> {
        self.db.transaction(|conn| {
            watch_principal(conn, client_id, &BTreeSet::new())?;
            let text = "DELETE FROM integration_watches WHERE client_id=? AND id=?";
            Ok(exec(conn, text, [client_id, watch_id])? != 0)
        })
    }

    /// `watched_streets()`: the distinct streets of unexpired watches of enabled clients that
    /// may watch them, sorted.
    pub fn watched_streets(&self) -> Result<Vec<Street>, PyError> {
        let now = iso(self.now());
        self.db.read(|conn| {
            if !has_clients(conn)? {
                return Ok(Vec::new());
            }
            let text = "SELECT w.source_id,w.settlement,w.street,c.scopes,c.allowed_sources FROM integration_watches w
                    JOIN integration_clients c ON c.id=w.client_id
                    WHERE c.enabled=1 AND c.token_hash IS NOT NULL AND (w.expires_at IS NULL OR w.expires_at>?)
                    ORDER BY w.source_id,w.settlement,w.street";
            let found = rows(conn, text, [&now], |r| {
                let street = Interest {
                    source_id: r.get(0)?,
                    settlement: r.get(1)?,
                    street: r.get(2)?,
                };
                Ok((street, r.get::<_, Value>(3)?, r.get::<_, Value>(4)?))
            })?;
            let mut unique = BTreeSet::new();
            for (street, scopes, allowed) in found {
                if may_watch(&scopes, &allowed, &street.source_id)? {
                    unique.insert(street);
                }
            }
            Ok(unique.into_iter().collect())
        })
    }

    /// `watches_street(source_id, settlement, street)`: whether any enabled client keeps an
    /// unexpired watch of the street.
    pub fn watches_street(
        &self,
        source_id: &str,
        settlement: &str,
        street: &str,
    ) -> Result<bool, PyError> {
        let now = iso(self.now());
        self.db.read(|conn| {
            if !has_clients(conn)? {
                return Ok(false);
            }
            let text = "SELECT c.scopes,c.allowed_sources FROM integration_watches w
                JOIN integration_clients c ON c.id=w.client_id
                WHERE w.source_id=? AND w.settlement=? AND w.street=?
                    AND c.enabled=1 AND c.token_hash IS NOT NULL AND (w.expires_at IS NULL OR w.expires_at>?)";
            let found = rows(conn, text, [source_id, settlement, street, &now], |r| {
                Ok((r.get::<_, Value>(0)?, r.get::<_, Value>(1)?))
            })?;
            for (scopes, allowed) in &found {
                if may_watch(scopes, allowed, source_id)? {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }
}
