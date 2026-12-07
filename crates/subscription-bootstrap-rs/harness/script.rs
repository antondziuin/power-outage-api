//! The bootstrap of the harness export `script` (`src/port.rs`): the Rust twin of
//! `record-env/subscription_bootstrap_twin.py`, which documents the step
//! `["bootstrap", name, db]` and the bootstrap's methods. Test scaffolding, like `tests/`: it
//! lives outside `src/` and is included with `#[path]`. The other steps are client-db-rs's and
//! notifications-rs's. The twin's manager and authenticator are those of subscription-import-rs's
//! harness (`configure`), repeated here because that harness is private to its crate.

use super::api::{
    self, Authorize, BOOTSTRAP_CONFLICT, BootstrapError, Manager, SubscriptionBootstrap,
};
use client_db_rs::port::harness::Clients;
use db_rs::port::api::Database;
use indexmap::IndexMap;
use notifications_rs::port::api::{Env, NotificationStore};
use notifications_rs::port::harness::{Args, Extension, Kind::*, Methods, Store, enc};
use py_value::{PyError, PyValue};
use rusqlite::Connection;
use sources_rs::port::api::Source;
use std::sync::{Arc, Mutex, PoisonError};
use subscription_import_rs::port::api::{IMPORT_CONFLICT, ImportError, model::validate_import};

/// `BOOTSTRAP_METHODS` of the twin.
#[rustfmt::skip]
const BOOTSTRAP_METHODS: Methods = &[
    ("configure", &[("sources", Any, false), ("supported", Any, false), ("auth", Any, false)], false),
    ("validate", &[("body", Any, true)], false),
    ("normalized", &[("body", Any, true)], false),
    ("status", &[("client_id", Str, true), ("token", Str, true)], false),
    ("apply", &[("body", Any, true), ("client_id", Str, true), ("token", Str, true)], false),
    ("import_run", &[("telegram_id", Any, true), ("body", Any, true), ("client_id", Str, true), ("token", Str, true)], false),
    ("auth_calls", &[], false),
];

/// `["bootstrap", name, db]`, and client-db-rs's steps.
pub struct Bootstraps;

impl Extension for Bootstraps {
    fn store(
        &self,
        op: &str,
        db: Arc<Database>,
        env: &Env,
    ) -> Option<Result<Arc<dyn Store>, PyError>> {
        if op != "bootstrap" {
            return Clients.store(op, db, env);
        }
        let twin = Twin::default();
        let made = SubscriptionBootstrap::with_env(twin.clone(), twin.clone(), db, env.clone());
        Some(made.map(|bootstrap| Arc::new(BootstrapStore { twin, bootstrap }) as Arc<dyn Store>))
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

struct BootstrapStore {
    twin: Twin,
    bootstrap: SubscriptionBootstrap<Twin, Twin>,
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

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

impl BootstrapStore {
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

    fn body(&self, a: &Args<'_>) -> Result<api::BootstrapRequest, PyError> {
        api::validate_request(a.any("body")).map_err(|e| e.to_error())
    }
}

impl Store for BootstrapStore {
    fn methods(&self) -> Methods {
        BOOTSTRAP_METHODS
    }

    fn notices(&self) -> Option<Arc<NotificationStore>> {
        None
    }

    fn call(&self, method: &str, a: &Args<'_>) -> Result<PyValue, PyError> {
        let boot = &self.bootstrap;
        let value = match method {
            "configure" => self.configure(a)?,
            "validate" => self.body(a)?.model_dump(),
            "normalized" => api::normalized(&self.body(a)?),
            "status" => boot.status(a.str("client_id"), a.str("token"))?,
            "apply" => {
                let body = self.body(a)?;
                match boot.apply(&body, a.str("client_id"), a.str("token")) {
                    Ok(receipt) => receipt,
                    Err(BootstrapError::Conflict(detail)) => {
                        let conflict = PyValue::Str(BOOTSTRAP_CONFLICT.1.to_string());
                        dict([("conflict", conflict), ("detail", detail)])
                    }
                    Err(BootstrapError::Py(e)) => return Err(e),
                }
            }
            "import_run" => {
                let body = validate_import(a.any("body")).map_err(|e| e.to_error())?;
                let (tid, client, token) =
                    (a.any("telegram_id"), a.str("client_id"), a.str("token"));
                match boot.importer.run(tid, &body, client, token) {
                    Ok(report) => report.to_py(),
                    Err(ImportError::Conflict(report)) => {
                        let conflict = PyValue::Str(IMPORT_CONFLICT.1.to_string());
                        dict([("conflict", conflict), ("report", report.to_py())])
                    }
                    Err(ImportError::Py(e)) => return Err(e),
                }
            }
            "auth_calls" => PyValue::List(self.twin.lock().calls.clone()),
            _ => return Err(PyError::new("AttributeError", method.to_string())),
        };
        Ok(enc(&value))
    }
}
