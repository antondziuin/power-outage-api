//! The importer of the harness export `script` (`src/port.rs`): the Rust twin of
//! `record-env/subscription_import_twin.py`, which documents the step `["importer", name, db]`
//! and the importer's methods. Test scaffolding, like `tests/`: it lives outside `src/` and is
//! included with `#[path]`. The other steps are client-db-rs's and notifications-rs's.

use super::api::{
    self, Authorize, IMPORT_SCOPE, ImportError, Manager, Report, SubscriptionImporter, model,
};
use client_db_rs::port::harness::Clients;
use db_rs::port::api::Database;
use indexmap::IndexMap;
use notifications_rs::port::api::{Env, NotificationStore};
use notifications_rs::port::harness::{Args, Extension, Kind::*, Methods, Store, enc, record};
use py_value::{PyError, PyValue};
use rusqlite::Connection;
use sources_rs::port::api::Source;
use std::sync::{Arc, Mutex, PoisonError};

/// `IMPORTER_METHODS` of the twin.
#[rustfmt::skip]
const IMPORTER_METHODS: Methods = &[
    ("configure", &[("sources", Any, false), ("supported", Any, false), ("auth", Any, false)], false),
    ("validate", &[("body", Any, true)], false),
    ("validate_address", &[("address", Any, true)], false),
    ("group", &[("body", Any, true)], false),
    ("catalog", &[("source_id", Str, true)], false),
    ("mappings", &[("client_id", Str, true), ("external_ids", Any, true)], false),
    ("auth_calls", &[], false),
    ("run", &[("telegram_id", Any, true), ("body", Any, true), ("client_id", Str, true), ("token", Str, true)], false),
    ("run_on_connection", &[("telegram_id", Any, true), ("body", Any, true), ("client_id", Str, true), ("token", Str, true), ("authorization_scope", Str, false), ("grandfather", Any, false)], false),
];

/// `["importer", name, db]`, and client-db-rs's steps.
pub struct Importers;

impl Extension for Importers {
    fn store(
        &self,
        op: &str,
        db: Arc<Database>,
        env: &Env,
    ) -> Option<Result<Arc<dyn Store>, PyError>> {
        if op != "importer" {
            return Clients.store(op, db, env);
        }
        let twin = Twin::default();
        let made = SubscriptionImporter::with_env(twin.clone(), twin.clone(), db, env.clone());
        Some(made.map(|importer| Arc::new(ImporterStore { twin, importer }) as Arc<dyn Store>))
    }
}

/// The twin's address manager and authenticator (`configure`).
#[derive(Default)]
struct Config {
    sources: IndexMap<String, Source>,
    supported: Vec<String>,
    auth: IndexMap<String, PyValue>,
    calls: Vec<PyValue>,
}

#[derive(Clone, Default)]
struct Twin(Arc<Mutex<Config>>);

impl Twin {
    fn lock(&self) -> std::sync::MutexGuard<'_, Config> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Manager for Twin {
    fn source(&self, source_id: &str) -> Option<Source> {
        self.lock().sources.get(source_id).cloned()
    }

    fn supported(&self, source_id: &str) -> bool {
        self.lock().supported.iter().any(|s| s == source_id)
    }
}

impl Authorize for Twin {
    fn authorize_mutation(
        &self,
        conn: &Connection,
        client_id: &str,
        token: &str,
        scope: &str,
    ) -> Result<(), PyError> {
        let mut config = self.lock();
        let call = [client_id, token, scope].map(|t| PyValue::Str(t.to_string()));
        config.calls.push(PyValue::List(call.into()));
        if let Some(PyValue::List(scopes)) = config.auth.get("scopes")
            && !scopes
                .iter()
                .any(|s| matches!(s, PyValue::Str(t) if t == scope))
        {
            return Err(PyError::new(
                "PermissionError",
                "Service permissions changed",
            ));
        }
        if let Some(PyValue::Str(message)) = config.auth.get("raise") {
            return Err(PyError::new("PermissionError", message.clone()));
        }
        if let Some(PyValue::Str(statement)) = config.auth.get("exec") {
            let mut prepared = py_sqlite::prepare(conn, statement)?;
            prepared.execute(&PyValue::List(Vec::new()))?;
        }
        Ok(())
    }
}

struct ImporterStore {
    twin: Twin,
    importer: SubscriptionImporter<Twin, Twin>,
}

fn strings(value: &PyValue) -> Option<Vec<String>> {
    let PyValue::List(items) = value else {
        return None;
    };
    let text = |v: &PyValue| match v {
        PyValue::Str(s) => Some(s.clone()),
        _ => None,
    };
    items.iter().map(text).collect()
}

/// `{"conflict": str(exc), "report": exc.report}` or the report.
fn outcome(result: Result<Report, ImportError>) -> Result<PyValue, PyError> {
    match result {
        Ok(report) => Ok(enc(&report.to_py())),
        Err(ImportError::Conflict(report)) => {
            let conflict = PyValue::Str(api::IMPORT_CONFLICT.1.to_string());
            let items = [("conflict", conflict), ("report", report.to_py())];
            let map = items.into_iter().map(|(k, v)| (k.to_string(), v));
            Ok(enc(&PyValue::Dict(map.collect())))
        }
        Err(ImportError::Py(e)) => Err(e),
    }
}

impl ImporterStore {
    fn configure(&self, a: &Args<'_>) -> Result<PyValue, PyError> {
        let empty = PyValue::List(Vec::new());
        let or_empty = |name| match a.any(name) {
            PyValue::Null => &empty,
            other => other,
        };
        let malformed = || PyError::new("TypeError", "configure");
        let PyValue::List(sources) = or_empty("sources") else {
            return Err(malformed());
        };
        let supported = strings(or_empty("supported")).ok_or_else(malformed)?;
        let auth = match a.any("auth") {
            PyValue::Null => IndexMap::new(),
            PyValue::Dict(map) => map.clone(),
            _ => return Err(malformed()),
        };
        let fields: Vec<_> = sources
            .iter()
            .map(|s| match s {
                PyValue::Dict(map) => Some(map.clone()),
                _ => None,
            })
            .collect::<Option<_>>()
            .ok_or_else(malformed)?;
        let valid = |(key, value): (&String, &PyValue)| match key.as_str() {
            "scopes" => strings(value).is_some(),
            "raise" | "exec" => matches!(value, PyValue::Str(_)),
            _ => false,
        };
        if !auth.iter().all(valid) {
            return Err(malformed());
        }
        let made = fields
            .into_iter()
            .map(Source::new)
            .collect::<Result<Vec<_>, _>>()?;
        let mut config = self.twin.lock();
        config.sources = made.into_iter().map(|s| (s.id.clone(), s)).collect();
        config.supported = supported;
        config.auth = auth;
        Ok(PyValue::Null)
    }

    fn body(&self, a: &Args<'_>) -> Result<model::SubscriptionImport, PyError> {
        model::validate_import(a.any("body")).map_err(|e| e.to_error())
    }
}

impl Store for ImporterStore {
    fn methods(&self) -> Methods {
        IMPORTER_METHODS
    }

    fn notices(&self) -> Option<Arc<NotificationStore>> {
        None
    }

    fn call(&self, method: &str, a: &Args<'_>) -> Result<PyValue, PyError> {
        let imp = &self.importer;
        Ok(match method {
            "configure" => self.configure(a)?,
            "validate" => enc(&self.body(a)?.model_dump()),
            "validate_address" => {
                let address =
                    model::validate_address(a.any("address")).map_err(|e| e.to_error())?;
                enc(&address.model_dump())
            }
            "group" => {
                let (groups, issues) = api::group(&self.body(a)?.addresses);
                let groups = groups.iter().map(api::ImportAddress::model_dump).collect();
                let issues = issues.iter().map(api::Issue::to_py).collect();
                enc(&PyValue::List(vec![
                    PyValue::List(groups),
                    PyValue::List(issues),
                ]))
            }
            "catalog" => match imp.db.read(|conn| imp.catalog(conn, a.str("source_id")))? {
                None => PyValue::Null,
                Some(catalog) => {
                    let streets = |set: &std::collections::BTreeSet<String>| {
                        PyValue::List(set.iter().cloned().map(PyValue::Str).collect())
                    };
                    let map = catalog.iter().map(|(k, v)| (k.clone(), streets(v)));
                    enc(&PyValue::Dict(map.collect()))
                }
            },
            "mappings" => {
                let message = "external_ids must be a list of str";
                let ids = strings(a.any("external_ids"))
                    .ok_or_else(|| PyError::new("TypeError", message))?;
                let found = imp
                    .db
                    .read(|conn| imp.mappings(conn, a.str("client_id"), &ids))?;
                let map = found.into_iter().map(|(k, v)| (k, record(v)));
                PyValue::Dict(map.collect())
            }
            "auth_calls" => PyValue::List(self.twin.lock().calls.clone()),
            "run" => {
                let body = self.body(a)?;
                let (tid, client, token) =
                    (a.any("telegram_id"), a.str("client_id"), a.str("token"));
                outcome(imp.run(tid, &body, client, token))?
            }
            "run_on_connection" => {
                let body = self.body(a)?;
                let caller = api::Caller {
                    client_id: a.str("client_id"),
                    token: a.str("token"),
                    authorization_scope: a.opt_str("authorization_scope").unwrap_or(IMPORT_SCOPE),
                    grandfather: a.any("grandfather").truthy(),
                };
                let tid = a.any("telegram_id");
                outcome(api::atomic(&imp.db, true, |conn| {
                    imp.run_on_connection(conn, tid, &body, caller)
                }))?
            }
            _ => return Err(PyError::new("AttributeError", method.to_string())),
        })
    }
}
