//! The ServiceAuth of the harness export `script` (`src/port.rs`): the Rust twin of
//! `record-env/service_auth_twin.py`, which documents the step `["service_auth", name, db]` and
//! the methods. Test scaffolding, like `tests/`: it lives outside `src/` and is included with
//! `#[path]`. The other steps are notifications-rs's (`notifications_rs::port::harness`). It
//! also holds the bindings' argument conversion of the validators.

use super::api::{self, Request, RequireError, ServiceAuth, py};
use db_rs::port::api::Database;
use indexmap::IndexMap;
use notifications_rs::port::api::{Env, int, s};
use notifications_rs::port::harness::{Args, Extension, Kind::*, Methods, Store, enc, record};
use py_value::{PyError, PyInt, PyValue};
use sources_rs::port::api::Source;
use std::sync::Arc;

/// A validator's argument as the bindings pass it: a tuple becomes a list (the validators take
/// both), and a value `PyValue` cannot hold (a set, bytes, a dict with other keys) becomes
/// `None`, which every validator refuses as it refuses that value.
fn arg(value: &serde_json::Value) -> PyValue {
    match value {
        serde_json::Value::Object(map) if map.len() == 1 && map.contains_key("$tuple") => {
            match &map["$tuple"] {
                serde_json::Value::Array(items) => PyValue::List(items.iter().map(arg).collect()),
                _ => PyValue::Null,
            }
        }
        _ => py_value::bridge::from_bridge(value).unwrap_or(PyValue::Null),
    }
}

/// Run a validator on a binding argument.
pub fn validate(
    value: &serde_json::Value,
    check: impl FnOnce(&PyValue) -> Result<serde_json::Value, PyError>,
) -> Result<serde_json::Value, String> {
    check(&arg(value)).map_err(|e| e.to_string())
}

/// `AUTH_METHODS` of the twin.
#[rustfmt::skip]
const AUTH_METHODS: Methods = &[
    ("get", &[("client_id", Str, true)], false),
    ("list", &[("limit", Any, false), ("offset", Page, false)], false),
    ("count", &[], false),
    ("active_client_ids", &[], false),
    ("create", &[("name", Any, true), ("scopes", Any, true), ("allowed_sources", Any, true), ("max_watches", Any, false)], false),
    ("update", &[("client_id", Str, true)], true),
    ("rotate", &[("client_id", Str, true)], false),
    ("revoke", &[("client_id", Str, true)], false),
    ("authenticate", &[("token", Any, true)], false),
    ("authorize_mutation", &[("client_id", Str, true), ("token", Any, true), ("scope", Any, true)], false),
    ("require", &[("scope", Any, true), ("authorization", OptStr, false), ("host", OptStr, false)], false),
    ("flood", &[("count", Int, true), ("scope", Any, true), ("authorization", OptStr, false), ("hosts", Str, false)], false),
    ("apply_bot_oe_defaults", &[("sources", Any, true), ("supported", Any, false)], false),
    ("limiter", &[], false),
];

/// `padded(token, nbytes)`: the twin's token padded with `_` to a real token's length.
fn padded(env: &Env) -> Env {
    let tokens = Arc::clone(&env.tokens);
    Env {
        tokens: Arc::new(move |n| {
            let token = tokens(n)?;
            let width = (4 * n).div_ceil(3);
            let fill = width.saturating_sub(token.chars().count());
            Ok(format!("{token}{}", "_".repeat(fill)))
        }),
        ..env.clone()
    }
}

/// `["service_auth", name, db]`: `ServiceAuth(db, clock=..., limiter_clock=...)`.
pub struct Auths;

impl Extension for Auths {
    fn store(
        &self,
        op: &str,
        db: Arc<Database>,
        env: &Env,
    ) -> Option<Result<Arc<dyn Store>, PyError>> {
        (op == "service_auth").then(|| {
            let auth = ServiceAuth::with_env(db, padded(env), Arc::clone(&env.clock))?;
            Ok(Arc::new(AuthStore(auth)) as Arc<dyn Store>)
        })
    }
}

struct AuthStore(ServiceAuth);

fn type_error(message: &str) -> PyError {
    PyError::new("TypeError", message)
}

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// The twin's `request(authorization, host)`: the Authorization text must be latin-1.
fn request<'a>(
    authorization: Option<&'a str>,
    host: Option<&'a str>,
) -> Result<Request<'a>, PyError> {
    if authorization.is_some_and(|t| t.chars().any(|c| c as u32 > 255)) {
        return Err(type_error("authorization"));
    }
    Ok(Request {
        authorization,
        client_host: host,
    })
}

/// The `sources` and `supported` arguments of `apply_bot_oe_defaults`.
type Manager = (IndexMap<String, Source>, Option<Vec<String>>);

fn manager(sources: &PyValue, supported: &PyValue) -> Result<Manager, PyError> {
    let PyValue::List(items) = sources else {
        return Err(type_error("sources"));
    };
    let mut table = IndexMap::new();
    for item in items {
        let PyValue::List(fields) = item else {
            return Err(type_error("sources"));
        };
        let [
            PyValue::Str(id),
            PyValue::Str(adapter),
            PyValue::Bool(enabled),
        ] = fields.as_slice()
        else {
            return Err(type_error("sources"));
        };
        let source = Source {
            id: id.clone(),
            name: String::new(),
            provider: String::new(),
            region: String::new(),
            url: String::new(),
            adapter: adapter.clone(),
            enabled: *enabled,
            poll_interval: None,
            fetcher: None,
        };
        table.insert(id.clone(), source);
    }
    let supported = match supported {
        PyValue::Null => None,
        PyValue::List(ids) => Some(
            ids.iter()
                .map(|v| py::token(v).map(str::to_string))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| type_error("supported"))?,
        ),
        _ => return Err(type_error("supported")),
    };
    Ok((table, supported))
}

impl AuthStore {
    /// The twin's `_require`: the client, or the HTTPException as a dict.
    fn require(&self, scope: &PyValue, request: &Request<'_>) -> Result<PyValue, PyError> {
        let scope = py::scope(scope)?;
        match self.0.require(request, scope) {
            Ok(client) => Ok(dict([("client", record(client))])),
            Err(RequireError::Py(e)) => Err(e),
            Err(RequireError::Http(e)) => {
                let headers = e.headers.iter().map(|(k, v)| (k.clone(), s(v)));
                Ok(dict([
                    ("status", int(i64::from(e.status))),
                    ("detail", s(&e.detail)),
                    ("headers", PyValue::Dict(headers.collect())),
                ]))
            }
        }
    }

    fn flood(&self, a: &Args<'_>) -> Result<PyValue, PyError> {
        let count = a.int("count");
        if !(0..=5000).contains(&count) {
            return Err(type_error("count"));
        }
        let same = match a.opt_str("hosts").unwrap_or("same") {
            "same" => true,
            "distinct" => false,
            _ => return Err(type_error("hosts")),
        };
        let mut runs: Vec<(i64, i64)> = Vec::new();
        for number in 0..count {
            let host = if same {
                "testclient".to_string()
            } else {
                let [b, c, d] = [16, 8, 0].map(|shift| number >> shift & 255);
                format!("10.{b}.{c}.{d}")
            };
            let request = request(a.opt_str("authorization"), Some(&host))?;
            let outcome = self.require(a.any("scope"), &request)?;
            let status = match outcome.get("status") {
                Some(PyValue::Int(PyInt::Small(code))) => *code,
                _ => 200,
            };
            match runs.last_mut() {
                Some((last, n)) if *last == status => *n += 1,
                _ => runs.push((status, 1)),
            }
        }
        let runs = runs
            .into_iter()
            .map(|(status, n)| PyValue::List(vec![int(status), int(n)]));
        Ok(PyValue::List(runs.collect()))
    }
}

impl Store for AuthStore {
    fn methods(&self) -> Methods {
        AUTH_METHODS
    }

    fn call(&self, method: &str, a: &Args<'_>) -> Result<PyValue, PyError> {
        let auth = &self.0;
        let client_id = a.str("client_id");
        Ok(match method {
            "get" => record(auth.get(client_id)?),
            "list" => {
                let (hundred, zero) = (int(100), int(0));
                let rows = auth.list(a.or("limit", &hundred), a.or("offset", &zero))?;
                PyValue::List(rows.into_iter().map(record).collect())
            }
            "count" => auth.count()?,
            "active_client_ids" => {
                let ids = auth.active_client_ids()?;
                enc(&PyValue::List(ids.iter().map(|id| s(id)).collect()))
            }
            "create" => {
                let hundred = int(100);
                let max_watches = a.or("max_watches", &hundred);
                let [name, scopes, sources] =
                    ["name", "scopes", "allowed_sources"].map(|n| a.any(n));
                enc(&auth.create(name, scopes, sources, max_watches)?.to_py())
            }
            "update" => record(auth.update(client_id, &a.changes())?),
            "rotate" => enc(&auth.rotate(client_id)?.to_py()),
            "revoke" => record(auth.revoke(client_id)?),
            "authenticate" => match py::token(a.any("token")) {
                Some(token) => auth.authenticate(token)?.map_or(PyValue::Null, record),
                None => PyValue::Null,
            },
            "authorize_mutation" => {
                auth.db.transaction(|conn| {
                    let scope = py::scope(a.any("scope"))?;
                    let Some(token) = py::token(a.any("token")) else {
                        return Err(PyError::new("PermissionError", api::AUTHENTICATION_CHANGED));
                    };
                    api::authorize_mutation(conn, client_id, token, scope)
                })?;
                PyValue::Null
            }
            "require" => {
                let default = s("testclient");
                let host = match a.or("host", &default) {
                    PyValue::Str(host) => Some(host.clone()),
                    _ => None,
                };
                let request = request(a.opt_str("authorization"), host.as_deref())?;
                self.require(a.any("scope"), &request)?
            }
            "flood" => self.flood(a)?,
            "apply_bot_oe_defaults" => {
                let (sources, supported) = manager(a.any("sources"), a.any("supported"))?;
                let supported = |id: &str| {
                    supported
                        .as_ref()
                        .is_none_or(|ids| ids.iter().any(|i| i == id))
                };
                auth.apply_bot_oe_defaults(&sources, &supported)?;
                PyValue::Null
            }
            "limiter" => {
                let keys =
                    auth.limiter.snapshot().into_iter().map(|((kind, key), n)| {
                        PyValue::List(vec![s(&kind), s(&key), int(n as i64)])
                    });
                enc(&PyValue::List(keys.collect()))
            }
            _ => return Err(PyError::new("AttributeError", method.to_string())),
        })
    }
}
