//! The Rust API of `app/subscription_import.py`: the explicit, cache-only import of a Telegram
//! bot's personal addresses (GLOSSARY: personal subscription, subscription import).
//!
//! [`SubscriptionImporter`] is the original's class. It maps the bot's opaque external ids to
//! the owner's personal subscriptions on db-rs's [`Database`] through client-db-rs's
//! [`ClientStore`], without issuing credentials or fetching supplier data. The address manager
//! and the service authenticator it is given are the traits [`Manager`] and [`Authorize`] (their
//! modules, address_service.py and service_auth.py, are not ported yet). [`model`] holds the
//! pydantic request models and their validation errors. Errors are the original's Python
//! exceptions ([`PyError`]); `ImportConflict` is [`ImportError::Conflict`] with its report.

use client_db_rs::port::api::{ClientStore, DEFAULT_ADDRESS_LIMIT, Record, reconcile};
use db_rs::port::api::{self as db, Database};
use indexmap::IndexMap;
use notifications_rs::port::api::{Env, all, establish_import_baseline, int, one, run, s, scalar};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::Connection;
use sources_rs::port::api::Source;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

pub mod model;

pub use model::{ImportAddress, SubscriptionImport, ValidationError};

/// One shared address of the request after `_group`: the first item's fields, `enabled` if any
/// item is, and the external ids in first-seen order.
pub type Group = ImportAddress;

/// `IMPORT_SCOPE`: the service permission of ordinary imports.
pub const IMPORT_SCOPE: &str = "users:subscriptions-import";
/// The one scope that may grandfather quotas (`subscription_bootstrap.BOOTSTRAP_SCOPE`).
pub const BOOTSTRAP_SCOPE: &str = "users:subscriptions-bootstrap";
/// `MAX_ADDRESSES`, `MAX_EXTERNAL_IDS`: request bounds.
pub const MAX_ADDRESSES: usize = 1000;
pub const MAX_EXTERNAL_IDS: usize = 5000;
/// The class and message of `ImportConflict` (a `ValueError` subclass).
pub const IMPORT_CONFLICT: (&str, &str) =
    ("ImportConflict", "Імпорт потребує розв'язання конфліктів");
/// `SCHEMA`: the persisted mapping of external ids (byte for byte).
pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS integration_subscription_links (
    client_id TEXT NOT NULL REFERENCES integration_clients(id),
    external_id TEXT NOT NULL,
    telegram_id INTEGER NOT NULL,
    source_id TEXT NOT NULL, settlement TEXT NOT NULL, street TEXT NOT NULL, building TEXT NOT NULL,
    user_subscription_id INTEGER REFERENCES client_subscriptions(id) ON DELETE SET NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY(client_id,external_id)
)";
const LIMIT_CAP: i64 = 1000;
static NULL: PyValue = PyValue::Null;
const LOCATE: &str = "source_id=? AND settlement=? AND street=? AND building=?";

/// The address manager the importer reads (`manager.parent.sources`, `manager.supported`).
pub trait Manager: Send + Sync {
    /// `manager.parent.sources.get(source_id)`.
    fn source(&self, source_id: &str) -> Option<Source>;
    /// `manager.supported(source_id)`.
    fn supported(&self, source_id: &str) -> bool;
}

/// The service authenticator (`auth.authorize_mutation`).
pub trait Authorize: Send + Sync {
    /// Recheck the service identity inside the caller's write transaction.
    fn authorize_mutation(
        &self,
        conn: &Connection,
        client_id: &str,
        token: &str,
        scope: &str,
    ) -> Result<(), PyError>;
}

/// The exact provider keys of an address (`_key`).
pub type Key = [String; 4];

/// `_key(address)`.
pub fn key(a: &ImportAddress) -> Key {
    [&a.source_id, &a.settlement, &a.street, &a.building].map(String::clone)
}

/// One entry of `issues`.
#[derive(Clone, Debug, PartialEq)]
pub enum Issue {
    ExternalIdConflict(String),
    SourceNotAllowed(String),
    SourceUnavailable(String),
    UserDisabled,
    MappingConflict(String),
    SubscriptionDeleted(String),
    AdminCollectionPaused(Group),
    AddressLimitReached { address_limit: i64, resulting: i64 },
}

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn strs(items: &[String]) -> PyValue {
    PyValue::List(items.iter().map(|t| s(t)).collect())
}

impl Issue {
    /// The original's dict.
    #[rustfmt::skip]
    pub fn to_py(&self) -> PyValue {
        let code = |c: &str| ("code", s(c));
        match self {
            Issue::ExternalIdConflict(id) => dict([code("external_id_conflict"), ("external_id", s(id))]),
            Issue::SourceNotAllowed(id) => dict([code("source_not_allowed"), ("source_id", s(id))]),
            Issue::SourceUnavailable(id) => dict([code("source_unavailable"), ("source_id", s(id))]),
            Issue::UserDisabled => dict([code("user_disabled")]),
            Issue::MappingConflict(id) => dict([code("mapping_conflict"), ("external_id", s(id))]),
            Issue::SubscriptionDeleted(id) => dict([code("subscription_deleted"), ("external_id", s(id))]),
            Issue::AdminCollectionPaused(a) => dict([
                code("admin_collection_paused"), ("source_id", s(&a.source_id)), ("settlement", s(&a.settlement)),
                ("street", s(&a.street)), ("building", s(&a.building)), ("external_ids", strs(&a.external_ids)),
            ]),
            Issue::AddressLimitReached { address_limit, resulting } => dict([
                code("address_limit_reached"), ("address_limit", int(*address_limit)),
                ("resulting_address_count", int(*resulting)),
            ]),
        }
    }
}

/// `action` of an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Create,
    Link,
    Existing,
}

/// `catalog_presence.status`: whether the persisted catalogue lists the street.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    Unknown,
    Present,
    Missing,
}

/// One entry of `subscriptions`: the group with the owner's label and state, the ids and the
/// planned action. `label` and the ids are the database's values.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub group: Group,
    pub label: PyValue,
    pub enabled: bool,
    pub user_subscription_id: PyValue,
    pub address_id: PyValue,
    pub action: Action,
    pub presence: Presence,
}

impl Entry {
    /// The original's dict (`{**group, "label": ..., ...}`).
    pub fn to_py(&self) -> PyValue {
        let mut map = self.group.fields();
        let action = ["create", "link", "existing"][self.action as usize];
        let status = ["unknown", "present", "missing"][self.presence as usize];
        map.insert("label".to_string(), self.label.clone());
        map.insert("enabled".to_string(), PyValue::Bool(self.enabled));
        let ids = [
            ("user_subscription_id", &self.user_subscription_id),
            ("address_id", &self.address_id),
        ];
        map.extend(ids.map(|(k, v)| (k.to_string(), v.clone())));
        map.insert("action".to_string(), s(action));
        map.insert(
            "catalog_presence".to_string(),
            dict([("status", s(status))]),
        );
        PyValue::Dict(map)
    }
}

/// The import report (`run` result, `ImportConflict.report`).
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub telegram_id: i64,
    pub user_id: PyValue,
    pub dry_run: bool,
    pub can_apply: bool,
    pub address_limit: i64,
    pub existing_address_count: i64,
    pub resulting_address_count: i64,
    pub issues: Vec<Issue>,
    pub subscriptions: Vec<Entry>,
}

impl Report {
    /// The original's dict.
    #[rustfmt::skip]
    pub fn to_py(&self) -> PyValue {
        let issues = PyValue::List(self.issues.iter().map(Issue::to_py).collect());
        let entries = PyValue::List(self.subscriptions.iter().map(Entry::to_py).collect());
        dict([
            ("telegram_id", int(self.telegram_id)), ("user_id", self.user_id.clone()),
            ("dry_run", PyValue::Bool(self.dry_run)), ("can_apply", PyValue::Bool(self.can_apply)),
            ("address_limit", int(self.address_limit)), ("existing_address_count", int(self.existing_address_count)),
            ("resulting_address_count", int(self.resulting_address_count)), ("issues", issues), ("subscriptions", entries),
        ])
    }
}

/// Why `run` failed: `ImportConflict` (with its report) or another exception.
#[derive(Debug)]
pub enum ImportError {
    Conflict(Box<Report>),
    Py(PyError),
}

impl From<PyError> for ImportError {
    fn from(e: PyError) -> Self {
        ImportError::Py(e)
    }
}

/// The keyword arguments of `run_on_connection`.
#[derive(Clone, Copy, Debug)]
pub struct Caller<'a> {
    pub client_id: &'a str,
    pub token: &'a str,
    pub authorization_scope: &'a str,
    pub grandfather: bool,
}

/// A persisted catalogue: street names per settlement (`""` for a flat list).
pub type Catalog = IndexMap<String, BTreeSet<String>>;

fn same_key(row: &Record, key: &Key) -> bool {
    let names = ["source_id", "settlement", "street", "building"];
    names
        .iter()
        .zip(key)
        .all(|(n, k)| matches!(row.get(*n), Some(PyValue::Str(v)) if v == k))
}

fn truthy(row: &Record, name: &str) -> bool {
    row.get(name).is_some_and(PyValue::truthy)
}

fn cell(row: Option<&Record>, name: &str) -> PyValue {
    row.and_then(|r| r.get(name))
        .cloned()
        .unwrap_or(PyValue::Null)
}

/// A count or limit column (an int under the schema's CHECK constraints).
fn int_of(row: &Record, name: &str) -> Result<i64, PyError> {
    match row.get(name) {
        Some(PyValue::Int(PyInt::Small(i))) => Ok(*i),
        _ => Err(PyError::new("TypeError", format!("{name} is not an int"))),
    }
}

fn params(key: &Key, more: impl IntoIterator<Item = PyValue>) -> Vec<PyValue> {
    key.iter().map(|k| s(k)).chain(more).collect()
}

/// A list of str as a set (`set(names)`), `None` for anything else.
fn names(value: &PyValue) -> Option<BTreeSet<String>> {
    let PyValue::List(items) = value else {
        return None;
    };
    items
        .iter()
        .map(|i| {
            if let PyValue::Str(t) = i {
                Some(t.clone())
            } else {
                None
            }
        })
        .collect()
}

/// `set(json.loads(allowed_sources))`: the hashable items (str, numbers, None, bools).
fn allowed_sources(cell: &PyValue) -> Result<Vec<PyValue>, PyError> {
    let PyValue::Str(text) = cell else {
        let message = format!(
            "the JSON object must be str, bytes or bytearray, not {}",
            cell.type_name()
        );
        return Err(PyError::new("TypeError", message));
    };
    let items = db::loads(text)?.iter_items()?;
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

/// `_group(addresses)`: one group per exact key, and an `external_id_conflict` (sorted) for
/// each external id given for two keys.
pub fn group(addresses: &[ImportAddress]) -> (Vec<Group>, Vec<Issue>) {
    let mut groups: IndexMap<Key, Group> = IndexMap::new();
    let mut external: HashMap<&str, Key> = HashMap::new();
    let mut conflicts = BTreeSet::new();
    for item in addresses {
        let key = key(item);
        let empty = || ImportAddress {
            external_ids: Vec::new(),
            ..item.clone()
        };
        let group = groups.entry(key.clone()).or_insert_with(empty);
        group.enabled |= item.enabled;
        for id in &item.external_ids {
            if external.insert(id, key.clone()).is_some_and(|k| k != key) {
                conflicts.insert(id.clone());
            }
            if !group.external_ids.contains(id) {
                group.external_ids.push(id.clone());
            }
        }
    }
    let issues = conflicts
        .into_iter()
        .map(Issue::ExternalIdConflict)
        .collect();
    (groups.into_values().collect(), issues)
}

/// Run `f` in a write transaction (`write`) or on one snapshot: any error rolls it back, an
/// `ImportConflict` too, as the original's `with` block does.
pub fn atomic(
    db: &Database,
    write: bool,
    f: impl FnOnce(&Connection) -> Result<Report, ImportError>,
) -> Result<Report, ImportError> {
    let mut conflict = None;
    let on = |conn: &Connection| {
        f(conn).map_err(|e| match e {
            ImportError::Conflict(report) => {
                conflict = Some(report);
                PyError::new(IMPORT_CONFLICT.0, IMPORT_CONFLICT.1)
            }
            ImportError::Py(e) => e,
        })
    };
    let result = if write {
        db.transaction(on)
    } else {
        db.snapshot_read(on)
    };
    match conflict {
        Some(report) => Err(ImportError::Conflict(report)),
        None => result.map_err(ImportError::Py),
    }
}

/// `SubscriptionImporter` (`subscription_import.py:81`).
pub struct SubscriptionImporter<M, A> {
    pub manager: M,
    pub auth: A,
    pub store: ClientStore,
    pub db: Arc<Database>,
}

impl<M: Manager, A: Authorize> SubscriptionImporter<M, A> {
    /// `SubscriptionImporter(manager, auth)` on `manager.parent.db`: the client store, then
    /// `SCHEMA` in one transaction.
    pub fn new(manager: M, auth: A, db: Arc<Database>) -> Result<Self, PyError> {
        Self::with_env(manager, auth, db, Env::system())
    }

    /// The same with the clocks of `env` (`utcnow`).
    pub fn with_env(manager: M, auth: A, db: Arc<Database>, env: Env) -> Result<Self, PyError> {
        let store = ClientStore::with_env(Arc::clone(&db), env)?;
        db.transaction(|conn| run(conn, SCHEMA, vec![]))?;
        Ok(SubscriptionImporter {
            manager,
            auth,
            store,
            db,
        })
    }

    fn at(&self) -> PyValue {
        s(&db::iso((self.store.env.utcnow)()))
    }

    /// `_mappings(conn, client_id, external_ids)`: the persisted links of these ids, 400
    /// parameters a query, keyed by external id.
    pub fn mappings(
        &self,
        conn: &Connection,
        client_id: &str,
        ids: &[String],
    ) -> Result<IndexMap<String, Record>, PyError> {
        let mut result = IndexMap::new();
        for chunk in ids.chunks(400) {
            let marks = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT * FROM integration_subscription_links WHERE client_id=? AND external_id IN ({marks})"
            );
            let values = std::iter::once(client_id).chain(chunk.iter().map(String::as_str));
            for row in all(conn, &sql, values.map(s).collect())? {
                if let Some(PyValue::Str(id)) = row.get("external_id") {
                    result.insert(id.clone(), row);
                }
            }
        }
        Ok(result)
    }

    /// `_catalog(conn, source_id)`: the complete persisted catalogue, or `None` when there is
    /// none or its shape is not a list or dict of street names.
    pub fn catalog(&self, conn: &Connection, source_id: &str) -> Result<Option<Catalog>, PyError> {
        let mut prepared =
            py_sqlite::prepare(conn, "SELECT data FROM source_catalogs WHERE source_id=?")?;
        let mut cursor = prepared.execute(&PyValue::List(vec![s(source_id)]))?;
        let Some(data) = cursor.next_row()?.and_then(|row| row.into_iter().next()) else {
            return Ok(None);
        };
        let saved = db::unpack_json((&data).into())?;
        let PyValue::Dict(saved) = &saved else {
            return Ok(None);
        };
        let source = self.manager.source(source_id);
        let source = source.ok_or_else(|| PyError::new("KeyError", s(source_id).repr()))?;
        let native = match saved.get("address_catalog") {
            None if source.region == "kyiv" => saved.get("streets"),
            other => other,
        };
        Ok(match native {
            Some(list @ PyValue::List(_)) => {
                names(list).map(|set| IndexMap::from([(String::new(), set)]))
            }
            Some(PyValue::Dict(cities)) => cities
                .iter()
                .map(|(city, v)| Some((city.clone(), names(v)?)))
                .collect(),
            _ => None,
        })
    }

    /// `run(telegram_id, body, client_id=, token=)`: a preview on one snapshot, or the import in
    /// one write transaction.
    pub fn run(
        &self,
        telegram_id: &PyValue,
        body: &SubscriptionImport,
        client_id: &str,
        token: &str,
    ) -> Result<Report, ImportError> {
        let caller = Caller {
            client_id,
            token,
            authorization_scope: IMPORT_SCOPE,
            grandfather: false,
        };
        atomic(&self.db, !body.dry_run, |conn| {
            self.run_on_connection(conn, telegram_id, body, caller)
        })
    }

    /// `run_on_connection(conn, telegram_id, body, ...)`: the report, written on `conn` unless
    /// `body.dry_run`. `telegram_id` is the Python value: anything but an int in 1..2**52 is the
    /// original's `ValueError`.
    pub fn run_on_connection(
        &self,
        conn: &Connection,
        telegram_id: &PyValue,
        body: &SubscriptionImport,
        caller: Caller<'_>,
    ) -> Result<Report, ImportError> {
        let (client_id, scope, grandfather) = (
            caller.client_id,
            caller.authorization_scope,
            caller.grandfather,
        );
        if grandfather && scope != BOOTSTRAP_SCOPE {
            let message = "Grandfathering is restricted to one-time bootstrap";
            return Err(PyError::new("PermissionError", message).into());
        }
        let telegram_id = match telegram_id {
            PyValue::Int(PyInt::Small(i)) if 0 < *i && *i < 1 << 52 => *i,
            _ => return Err(PyError::new("ValueError", "Некоректний Telegram ID").into()),
        };
        let (groups, mut issues) = group(&body.addresses);
        self.auth
            .authorize_mutation(conn, client_id, caller.token, scope)?;
        let sql = "SELECT allowed_sources FROM integration_clients WHERE id=?";
        let allowed = allowed_sources(&scalar(conn, sql, vec![s(client_id)])?)?;
        let mut usable = BTreeSet::new();
        let requested: BTreeSet<&str> = groups.iter().map(|g| g.source_id.as_str()).collect();
        for source_id in requested {
            let source = self.manager.source(source_id);
            if !allowed
                .iter()
                .any(|v| matches!(v, PyValue::Str(t) if t == source_id))
            {
                issues.push(Issue::SourceNotAllowed(source_id.to_string()));
            } else if source.is_none_or(|x| !x.enabled || x.adapter != "dtek")
                || !self.manager.supported(source_id)
            {
                issues.push(Issue::SourceUnavailable(source_id.to_string()));
            } else {
                usable.insert(source_id);
            }
        }
        let sql = "SELECT id FROM client_users WHERE telegram_id=?";
        let first = |row: Record| row.into_values().next().unwrap_or(PyValue::Null);
        let user = one(conn, sql, vec![int(telegram_id)])?.map(first);
        let user = user.map(|id| ClientStore::user_in(conn, &id)).transpose()?;
        if user.as_ref().is_some_and(|u| !truthy(u, "enabled")) {
            issues.push(Issue::UserDisabled);
        }
        let user_id = user.as_ref().and_then(|u| u.get("id")).cloned();
        let existing = match &user_id {
            Some(id) => ClientStore::links_in(conn, id)?,
            None => Vec::new(),
        };
        // `{_key(link): link for link in links}`: the last link of a key wins.
        let existing_link = |key: &Key| existing.iter().rev().find(|l| same_key(l, key));
        // `list(dict.fromkeys(...))`: every external id once, in first-seen order.
        let mut seen = HashSet::new();
        let ids = groups.iter().flat_map(|g| &g.external_ids);
        let external_ids: Vec<String> = ids.filter(|id| seen.insert(*id)).cloned().collect();
        let mappings = self.mappings(conn, client_id, &external_ids)?;
        let blocked = user
            .as_ref()
            .is_some_and(|u| !matches!(u.get("telegram_blocked_at"), Some(PyValue::Null) | None));
        let mut catalogs = HashMap::new();
        for source_id in &usable {
            catalogs.insert(*source_id, self.catalog(conn, source_id)?);
        }
        let mut entries = Vec::new();
        for group in &groups {
            let key = key(group);
            let permitted = usable.contains(group.source_id.as_str());
            let link = existing_link(&key).filter(|_| permitted);
            for external_id in &group.external_ids {
                let Some(mapping) = mappings.get(external_id) else {
                    continue;
                };
                let subscription = mapping.get("user_subscription_id").unwrap_or(&NULL);
                let owner = mapping.get("telegram_id").unwrap_or(&NULL);
                issues.push(
                    if !py_ops::py_eq(owner, &int(telegram_id)) || !same_key(mapping, &key) {
                        Issue::MappingConflict(external_id.clone())
                    } else if matches!(subscription, PyValue::Null) {
                        Issue::SubscriptionDeleted(external_id.clone())
                    } else if link
                        .is_none_or(|l| !py_ops::py_eq(subscription, l.get("id").unwrap_or(&NULL)))
                    {
                        Issue::MappingConflict(external_id.clone())
                    } else {
                        continue;
                    },
                );
            }
            let find = |what: &str, table: &str| {
                let sql = format!("SELECT {what} FROM {table} WHERE {LOCATE}");
                if permitted {
                    one(conn, &sql, params(&key, []))
                } else {
                    Ok(None)
                }
            };
            let physical = find("id,admin_managed,enabled,archived", "address_subscriptions")?;
            let projection = find("address_id", "integration_addresses")?;
            let presence = match catalogs.get(group.source_id.as_str()) {
                Some(Some(catalog)) => match catalog.get(&group.settlement) {
                    Some(streets) if streets.contains(&group.street) => Presence::Present,
                    _ => Presence::Missing,
                },
                _ => Presence::Unknown,
            };
            let enabled = link.map_or(group.enabled && !blocked, |l| truthy(l, "enabled"));
            let paused = |p: &Record| {
                truthy(p, "admin_managed") && (!truthy(p, "enabled") || truthy(p, "archived"))
            };
            if link.is_none() && enabled && physical.as_ref().is_some_and(paused) {
                issues.push(Issue::AdminCollectionPaused(group.clone()));
            }
            let action = match (link, &physical) {
                (Some(_), _) => Action::Existing,
                (None, Some(_)) => Action::Link,
                (None, None) => Action::Create,
            };
            entries.push(Entry {
                group: group.clone(),
                label: link.map_or_else(|| s(&group.label), |l| cell(Some(l), "label")),
                enabled,
                user_subscription_id: cell(link, "id"),
                address_id: projection
                    .and_then(|p| p.into_values().next())
                    .unwrap_or(PyValue::Null),
                action,
                presence,
            });
        }
        let (user_limit, count) = match &user {
            Some(u) => (int_of(u, "address_limit")?, int_of(u, "address_count")?),
            None => (DEFAULT_ADDRESS_LIMIT, 0),
        };
        let mut limit = user_limit;
        let new = entries
            .iter()
            .filter(|e| existing_link(&key(&e.group)).is_none());
        let resulting = count + new.count() as i64;
        if grandfather && resulting > LIMIT_CAP {
            issues.push(Issue::AddressLimitReached {
                address_limit: LIMIT_CAP,
                resulting,
            });
        } else if grandfather {
            limit = limit.max(resulting);
        } else if resulting > limit && resulting > count {
            issues.push(Issue::AddressLimitReached {
                address_limit: limit,
                resulting,
            });
        }
        let mut report = Report {
            telegram_id,
            user_id: user_id.clone().unwrap_or(PyValue::Null),
            dry_run: body.dry_run,
            can_apply: issues.is_empty(),
            address_limit: limit,
            existing_address_count: count,
            resulting_address_count: resulting,
            issues,
            subscriptions: entries,
        };
        if body.dry_run {
            return Ok(report);
        }
        if !report.issues.is_empty() {
            return Err(ImportError::Conflict(Box::new(report)));
        }
        let raise_limit = "UPDATE client_users SET address_limit=?,updated_at=? WHERE id=?";
        if report.subscriptions.is_empty() {
            if let Some(id) = user_id.filter(|_| grandfather && limit > user_limit) {
                run(conn, raise_limit, vec![int(limit), self.at(), id])?;
            }
            return Ok(report);
        }
        let at = self.at();
        let owner = match user_id {
            None => {
                let sql = "INSERT INTO client_users (telegram_id,address_limit,created_at,updated_at,last_login_at) VALUES (?,?,?,?,'')";
                run(
                    conn,
                    sql,
                    vec![int(telegram_id), int(limit), at.clone(), at.clone()],
                )?;
                report.user_id = int(conn.last_insert_rowid());
                report.user_id.clone()
            }
            Some(id) => {
                if grandfather && limit > user_limit {
                    run(conn, raise_limit, vec![int(limit), at.clone(), id.clone()])?;
                }
                id
            }
        };
        for entry in &mut report.subscriptions {
            let key = key(&entry.group);
            if matches!(entry.user_subscription_id, PyValue::Null) {
                let sql = format!("SELECT id FROM address_subscriptions WHERE {LOCATE}");
                let physical_id = match one(conn, &sql, params(&key, []))? {
                    Some(row) => first(row),
                    None => {
                        let sql = "INSERT INTO address_subscriptions (source_id,settlement,street,building,admin_managed,created_at,updated_at) VALUES (?,?,?,?,0,?,?)";
                        run(conn, sql, params(&key, [at.clone(), at.clone()]))?;
                        int(conn.last_insert_rowid())
                    }
                };
                let sql = "INSERT INTO client_subscriptions (user_id,address_subscription_id,label,enabled,created_at,updated_at) VALUES (?,?,?,?,?,?)";
                let enabled = int(i64::from(entry.enabled));
                let values = vec![
                    owner.clone(),
                    physical_id.clone(),
                    entry.label.clone(),
                    enabled,
                    at.clone(),
                    at.clone(),
                ];
                run(conn, sql, values)?;
                let id = conn.last_insert_rowid();
                entry.user_subscription_id = int(id);
                reconcile(conn, &physical_id, &self.store.env.utcnow)?;
                let present = [None, Some(true), Some(false)][entry.presence as usize];
                establish_import_baseline(conn, id, present)?;
            }
            for external_id in &entry.group.external_ids {
                let sql = "INSERT INTO integration_subscription_links (client_id,external_id,telegram_id,source_id,settlement,street,building,user_subscription_id,created_at) VALUES (?,?,?,?,?,?,?,?,?) ON CONFLICT(client_id,external_id) DO NOTHING";
                let mut values = vec![s(client_id), s(external_id), int(telegram_id)];
                values.extend(params(
                    &key,
                    [entry.user_subscription_id.clone(), at.clone()],
                ));
                run(conn, sql, values)?;
            }
        }
        Ok(report)
    }
}
