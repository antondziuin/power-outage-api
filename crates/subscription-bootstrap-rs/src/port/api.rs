//! The Rust API of `app/subscription_bootstrap.py`: the atomic one-time adoption of a trusted
//! bot's current personal addresses (GLOSSARY: subscription bootstrap).
//!
//! [`SubscriptionBootstrap`] is the original's class. Only the first successful batch of one
//! service integration may grandfather quotas: it runs subscription-import-rs's
//! [`SubscriptionImporter::run_on_connection`] for every owner on one write transaction, rolls
//! all of them back when any owner conflicts, and stores a receipt that a replay of the same
//! snapshot returns unchanged. The address manager and the service authenticator are
//! subscription-import-rs's traits [`Manager`] and [`Authorize`]. [`model`] holds the pydantic
//! request models. Errors are the original's Python exceptions ([`PyError`]);
//! `BootstrapConflict` is [`BootstrapError::Conflict`] with its detail.

use db_rs::port::api::{self as db, Database};
use notifications_rs::port::api::{Env, Record, field, int, one, run, s, scalar};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use subscription_import_rs::port::api::{
    Caller, ImportError, Report, SubscriptionImport, SubscriptionImporter, group, key,
};

pub mod model;

pub use model::{BootstrapOwner, BootstrapRequest, ValidationError, validate_request};
pub use subscription_import_rs::port::api::{Authorize, BOOTSTRAP_SCOPE, Manager};

/// `MAX_BOOTSTRAP_BYTES`: the route's body bound (32 MiB; ADR-016 keeps the effective 1 MiB of
/// the body limit middleware in front of it).
pub const MAX_BOOTSTRAP_BYTES: usize = 32 * 1024 * 1024;
/// `MAX_OWNERS`, `MAX_TOTAL_ADDRESSES`, `MAX_TOTAL_EXTERNAL_IDS`: batch bounds.
pub const MAX_OWNERS: usize = 5000;
pub const MAX_TOTAL_ADDRESSES: usize = 10000;
pub const MAX_TOTAL_EXTERNAL_IDS: usize = 20000;
/// The class and message of `BootstrapConflict` (a `ValueError` subclass).
pub const BOOTSTRAP_CONFLICT: (&str, &str) = ("BootstrapConflict", "Bootstrap cannot be applied");
/// The scope of `status` (`users:read`).
pub const READ_SCOPE: &str = "users:read";
/// `SCHEMA`: one receipt per service integration (byte for byte).
pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS integration_subscription_bootstraps (
    client_id TEXT PRIMARY KEY REFERENCES integration_clients(id),
    bootstrap_id TEXT NOT NULL, bot_id INTEGER NOT NULL,
    snapshot_digest TEXT NOT NULL, source_ids_json TEXT NOT NULL,
    result_json TEXT NOT NULL, completed_at TEXT NOT NULL
)";
const SELECT_RECEIPT: &str = "SELECT * FROM integration_subscription_bootstraps WHERE client_id=?";
const INSERT_RECEIPT: &str = "INSERT INTO integration_subscription_bootstraps
                (client_id,bootstrap_id,bot_id,snapshot_digest,source_ids_json,result_json,completed_at)
                VALUES (?,?,?,?,?,?,?)";
const ACCESS_CHANGED: &str = "Bootstrap source access changed";
/// `previous[0] if previous else 3`: the default quota of an owner without an account.
const DEFAULT_LIMIT: i64 = 3;

/// Why `apply` failed: `BootstrapConflict` (with its detail) or another exception.
#[derive(Debug)]
pub enum BootstrapError {
    Conflict(PyValue),
    Py(PyError),
}

impl From<PyError> for BootstrapError {
    fn from(e: PyError) -> Self {
        BootstrapError::Py(e)
    }
}

impl BootstrapError {
    /// The router's `errors()`: `PermissionError` is 403 `{"code": "service_access_changed"}`,
    /// `BootstrapConflict` 409 with its detail, `UnicodeEncodeError` (a lone surrogate in an
    /// external id) the import route's 422; anything else propagates (`None`).
    pub fn http(&self) -> Option<(u16, PyValue)> {
        match self {
            BootstrapError::Conflict(detail) => Some((409, detail.clone())),
            BootstrapError::Py(e) if e.class == "PermissionError" => {
                Some((403, dict([("code", s("service_access_changed"))])))
            }
            BootstrapError::Py(e) if e.class == "UnicodeEncodeError" => {
                Some((422, s("Некоректні параметри інтеграції")))
            }
            BootstrapError::Py(_) => None,
        }
    }
}

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn count(n: usize) -> PyValue {
    int(i64::try_from(n).unwrap_or(i64::MAX))
}

/// `set(json.loads(cell))` as a list of its hashable items (str, numbers, None, bools).
fn json_set(cell: &PyValue) -> Result<Vec<PyValue>, PyError> {
    let items = json_cell(cell)?.iter_items()?;
    match items
        .iter()
        .find(|v| matches!(v, PyValue::List(_) | PyValue::Dict(_)))
    {
        Some(bad) => Err(PyError::new(
            "TypeError",
            format!("unhashable type: '{}'", bad.type_name()),
        )),
        None => Ok(items),
    }
}

/// `json.loads(cell)` of a text cell.
fn json_cell(cell: &PyValue) -> Result<PyValue, PyError> {
    match cell {
        PyValue::Str(text) => db::loads(text),
        other => Err(PyError::new(
            "TypeError",
            format!(
                "the JSON object must be str, bytes or bytearray, not {}",
                other.type_name()
            ),
        )),
    }
}

/// `_pending()`.
pub fn pending() -> PyValue {
    let null = || PyValue::Null;
    dict([
        ("completed", PyValue::Bool(false)),
        ("bot_id", null()),
        ("bootstrap_id", null()),
        ("result", null()),
    ])
}

/// `_response(row)`: the stored receipt.
fn response(row: &Record) -> Result<PyValue, PyError> {
    let (bot_id, bootstrap_id) = (field(row, "bot_id")?, field(row, "bootstrap_id")?);
    let result = json_cell(field(row, "result_json")?)?;
    Ok(dict([
        ("completed", PyValue::Bool(true)),
        ("bot_id", bot_id.clone()),
        ("bootstrap_id", bootstrap_id.clone()),
        ("result", result),
    ]))
}

/// `_normalized(body)`: owners by telegram id, each owner's addresses grouped by exact key
/// (subscription-import-rs's `group`), external ids sorted and groups in key order.
pub fn normalized(body: &BootstrapRequest) -> PyValue {
    let mut owners: Vec<&BootstrapOwner> = body.owners.iter().collect();
    owners.sort_by_key(|o| o.telegram_id);
    let owners = owners.into_iter().map(|owner| {
        let (mut groups, _) = group(&owner.addresses);
        for address in &mut groups {
            address.external_ids.sort();
        }
        groups.sort_by_key(key);
        let groups = groups.iter().map(|g| g.model_dump()).collect();
        dict([
            ("telegram_id", int(owner.telegram_id)),
            ("addresses", PyValue::List(groups)),
        ])
    });
    dict([
        ("bot_id", int(body.bot_id)),
        ("owners", PyValue::List(owners.collect())),
    ])
}

/// The snapshot digest: SHA-256 of the canonical JSON of [`normalized`], in hex.
pub fn digest(body: &BootstrapRequest) -> String {
    let text = db::dumps(&normalized(body));
    let hash = Sha256::digest(text.as_bytes());
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

/// `json.dumps(requested_sources)`: the sorted source ids (ASCII by the model's pattern) with
/// the default separators.
fn source_ids_json(body: &BootstrapRequest) -> String {
    let ids: std::collections::BTreeSet<&str> = body
        .owners
        .iter()
        .flat_map(|o| &o.addresses)
        .map(|a| a.source_id.as_str())
        .collect();
    let quoted: Vec<String> = ids.iter().map(|id| format!("\"{id}\"")).collect();
    format!("[{}]", quoted.join(", "))
}

/// `report["address_limit"] > previous_limit`.
fn raised(limit: i64, previous: &PyValue) -> Result<bool, PyError> {
    match previous {
        PyValue::Int(PyInt::Small(p)) => Ok(limit > *p),
        PyValue::Int(PyInt::Big(text)) => Ok(text.starts_with('-')),
        PyValue::Bool(b) => Ok(limit > i64::from(*b)),
        PyValue::Float(x) => Ok((limit as f64) > *x),
        other => Err(PyError::new(
            "TypeError",
            format!(
                "'>' not supported between instances of 'int' and '{}'",
                other.type_name()
            ),
        )),
    }
}

/// `SubscriptionBootstrap` (`subscription_bootstrap.py:97`).
pub struct SubscriptionBootstrap<M, A> {
    pub importer: SubscriptionImporter<M, A>,
}

impl<M: Manager, A: Authorize> SubscriptionBootstrap<M, A> {
    /// `SubscriptionBootstrap(manager, auth)` on `manager.parent.db`: the importer (the client
    /// store and its schema), then `SCHEMA` in one transaction.
    pub fn new(manager: M, auth: A, db: Arc<Database>) -> Result<Self, PyError> {
        Self::with_env(manager, auth, db, Env::system())
    }

    /// The same with the clocks of `env` (`utcnow`).
    pub fn with_env(manager: M, auth: A, db: Arc<Database>, env: Env) -> Result<Self, PyError> {
        let importer = SubscriptionImporter::with_env(manager, auth, db, env)?;
        importer.db.transaction(|conn| run(conn, SCHEMA, vec![]))?;
        Ok(SubscriptionBootstrap { importer })
    }

    /// `self.db`.
    pub fn db(&self) -> &Arc<Database> {
        &self.importer.db
    }

    /// `_authorize`: the authenticator's recheck, then the integration's allowed sources.
    fn authorize(
        &self,
        conn: &Connection,
        client_id: &str,
        token: &str,
        scope: &str,
    ) -> Result<Vec<PyValue>, PyError> {
        self.importer
            .auth
            .authorize_mutation(conn, client_id, token, scope)?;
        let sql = "SELECT allowed_sources FROM integration_clients WHERE id=?";
        json_set(&scalar(conn, sql, vec![s(client_id)])?)
    }

    /// `_stored_access`: every stored source still allowed, enabled, DTEK and supported. Only a
    /// str can be a key of `manager.parent.sources`, so any other item refuses.
    fn stored_access(&self, row: &Record, allowed: &[PyValue]) -> Result<(), PyError> {
        let sources = json_set(field(row, "source_ids_json")?)?;
        let manager = &self.importer.manager;
        let usable = |item: &PyValue| match item {
            PyValue::Str(id) => {
                allowed
                    .iter()
                    .any(|a| matches!(a, PyValue::Str(t) if t == id))
                    && manager
                        .source(id)
                        .is_some_and(|x| x.enabled && x.adapter == "dtek")
                    && manager.supported(id)
            }
            _ => false,
        };
        if sources.iter().all(usable) {
            Ok(())
        } else {
            Err(PyError::new("PermissionError", ACCESS_CHANGED))
        }
    }

    /// `status(client_id=, token=)`: the stored receipt, or `_pending()`, on one snapshot.
    pub fn status(&self, client_id: &str, token: &str) -> Result<PyValue, PyError> {
        self.db().snapshot_read(|conn| {
            let allowed = self.authorize(conn, client_id, token, READ_SCOPE)?;
            match one(conn, SELECT_RECEIPT, vec![s(client_id)])? {
                None => Ok(pending()),
                Some(row) => {
                    self.stored_access(&row, &allowed)?;
                    response(&row)
                }
            }
        })
    }

    /// `apply(body, client_id=, token=)`: the receipt of the first batch, written with every
    /// owner's import in one write transaction, or the stored receipt of the same snapshot.
    pub fn apply(
        &self,
        body: &BootstrapRequest,
        client_id: &str,
        token: &str,
    ) -> Result<PyValue, BootstrapError> {
        let digest = digest(body);
        let mut conflict = None;
        let result = self.db().transaction(|conn| {
            let mut refuse = |detail: PyValue| {
                conflict = Some(detail);
                Err(PyError::new(BOOTSTRAP_CONFLICT.0, BOOTSTRAP_CONFLICT.1))
            };
            let allowed = self.authorize(conn, client_id, token, BOOTSTRAP_SCOPE)?;
            if let Some(row) = one(conn, SELECT_RECEIPT, vec![s(client_id)])? {
                self.stored_access(&row, &allowed)?;
                let same = |name: &str, value: PyValue| {
                    field(&row, name).map(|stored| py_ops::py_eq(stored, &value))
                };
                if !same("bootstrap_id", s(&body.bootstrap_id))?
                    || !same("bot_id", int(body.bot_id))?
                    || !same("snapshot_digest", s(&digest))?
                {
                    return refuse(dict([("code", s("bootstrap_conflict"))]));
                }
                // Replay is a receipt, not a resynchronization (the original's comment).
                return response(&row);
            }
            let (mut reports, mut failed, mut increased) = (Vec::<Report>::new(), Vec::new(), 0);
            for owner in &body.owners {
                let sql = "SELECT address_limit FROM client_users WHERE telegram_id=?";
                let previous = one(conn, sql, vec![int(owner.telegram_id)])?;
                let first = previous.and_then(|row| row.into_values().next());
                let previous_limit = first.unwrap_or(int(DEFAULT_LIMIT));
                let import = SubscriptionImport {
                    dry_run: false,
                    addresses: owner.addresses.clone(),
                };
                let caller = Caller {
                    client_id,
                    token,
                    authorization_scope: BOOTSTRAP_SCOPE,
                    grandfather: true,
                };
                let telegram_id = int(owner.telegram_id);
                match self
                    .importer
                    .run_on_connection(conn, &telegram_id, &import, caller)
                {
                    Err(ImportError::Conflict(report)) => failed.push(report.to_py()),
                    Err(ImportError::Py(e)) => return Err(e),
                    Ok(report) => {
                        increased += i64::from(raised(report.address_limit, &previous_limit)?);
                        reports.push(report);
                    }
                }
            }
            if !failed.is_empty() {
                // Earlier owners were provisional on this write lock: all roll back.
                let code = s("bootstrap_validation_failed");
                return refuse(dict([("code", code), ("owners", PyValue::List(failed))]));
            }
            let entries = reports.iter().flat_map(|r| &r.subscriptions);
            let bindings = entries.map(|e| e.group.external_ids.len()).sum::<usize>();
            let addresses = reports.iter().map(|r| r.subscriptions.len()).sum::<usize>();
            let result = dict([
                (
                    "owners",
                    PyValue::List(reports.iter().map(Report::to_py).collect()),
                ),
                ("owners_count", count(reports.len())),
                ("personal_addresses_count", count(addresses)),
                ("legacy_bindings_count", count(bindings)),
                ("limits_increased_count", int(increased)),
            ]);
            // `json.dumps(result, ensure_ascii=False, separators=(",", ":"))`; no float can
            // reach a report, so `allow_nan` makes no difference.
            let encoded = String::from_utf8_lossy(&py_httpx::encode_json(&result)?).into_owned();
            let at = db::iso((self.importer.store.env.utcnow)());
            let values = vec![
                s(client_id),
                s(&body.bootstrap_id),
                int(body.bot_id),
                s(&digest),
                s(&source_ids_json(body)),
                s(&encoded),
                s(&at),
            ];
            run(conn, INSERT_RECEIPT, values)?;
            Ok(dict([
                ("completed", PyValue::Bool(true)),
                ("bot_id", int(body.bot_id)),
                ("bootstrap_id", s(&body.bootstrap_id)),
                ("result", result),
            ]))
        });
        match conflict {
            Some(detail) => Err(BootstrapError::Conflict(detail)),
            None => result.map_err(BootstrapError::Py),
        }
    }
}
