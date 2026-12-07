//! The ClientStore of the harness export `script` (`src/port.rs`): the Rust twin of
//! `record-env/client_db_twin.py`. Test scaffolding, like `tests/`: it lives outside `src/` and
//! is included with `#[path]`. The steps and the rest of the script are notifications-rs's
//! (`notifications_rs::port::harness`), which calls [`Clients`] for `["clients", name, db]`.

use super::api::{ClientStore, py};
use db_rs::port::api::Database;
use notifications_rs::port::api::{Env, NotificationStore, int};
use notifications_rs::port::harness::{
    Args, Extension, Kind::*, Methods, Store, enc, record, records,
};
use py_value::{PyError, PyValue};
use std::sync::Arc;

/// `CLIENT_METHODS` of the twin.
#[rustfmt::skip]
const CLIENT_METHODS: Methods = &[
    ("user", &[("user_id", Int, true)], false),
    ("login", &[("telegram_user", Dict, true)], false),
    ("authenticate", &[("token", Any, true), ("session_only", Any, false)], false),
    ("issue_token", &[("user_id", Int, true)], false),
    ("revoke_token", &[("user_id", Int, true)], false),
    ("subscriptions", &[("user_id", Int, true)], false),
    ("subscription", &[("user_id", Int, true), ("link_id", Int, true)], false),
    ("check_quota", &[("user_id", Int, true), ("source", Str, true), ("settlement", Str, true), ("street", Str, true), ("building", Str, true)], false),
    ("link_address", &[("user_id", Int, true), ("source", Str, true), ("settlement", Str, true), ("street", Str, true), ("building", Str, true), ("label", Str, false)], false),
    ("update_subscription", &[("user_id", Int, true), ("link_id", Int, true)], true),
    ("delete_subscription", &[("user_id", Int, true), ("link_id", Int, true)], false),
    ("users", &[("limit", Int, false), ("offset", Int, false), ("q", Any, false), ("status", Any, false), ("subscriptions", Any, false), ("token", Any, false), ("sort", Any, false), ("direction", Any, false)], false),
    ("update_user", &[("user_id", Int, true)], true),
];

/// `["clients", name, db]`: `ClientStore(db, clock=...)`.
pub struct Clients;

impl Extension for Clients {
    fn store(
        &self,
        op: &str,
        db: Arc<Database>,
        env: &Env,
    ) -> Option<Result<Arc<dyn Store>, PyError>> {
        (op == "clients").then(|| {
            let store = ClientStore::with_env(db, env.clone())?;
            Ok(Arc::new(ClientsStore(Arc::new(store))) as Arc<dyn Store>)
        })
    }
}

struct ClientsStore(Arc<ClientStore>);

impl Store for ClientsStore {
    fn methods(&self) -> Methods {
        CLIENT_METHODS
    }

    fn notices(&self) -> Option<Arc<NotificationStore>> {
        Some(Arc::clone(&self.0.notifications))
    }

    fn call(&self, method: &str, a: &Args<'_>) -> Result<PyValue, PyError> {
        let c = &self.0;
        let (user_id, link_id) = (a.int("user_id"), a.int("link_id"));
        let place = [
            a.str("source"),
            a.str("settlement"),
            a.str("street"),
            a.str("building"),
        ];
        Ok(match method {
            "user" => record(c.user(user_id)?),
            "login" => {
                let PyValue::Dict(user) = a.any("telegram_user") else {
                    return Err(PyError::new("TypeError", "telegram_user"));
                };
                let (token, user) = c.login(user)?;
                PyValue::List(vec![enc(&PyValue::Str(token)), record(user)])
            }
            "authenticate" => {
                let Some(token) = py::token(a.any("token")) else {
                    return Ok(PyValue::Null);
                };
                let session_only = a.any("session_only").truthy();
                c.authenticate(token, session_only)?
                    .map_or(PyValue::Null, record)
            }
            "issue_token" => enc(&PyValue::Str(c.issue_token(user_id)?)),
            "revoke_token" => {
                c.revoke_token(user_id)?;
                PyValue::Null
            }
            "subscriptions" => records(c.subscriptions(user_id)?),
            "subscription" => record(c.subscription(user_id, link_id)?),
            "check_quota" => {
                let [source, settlement, street, building] = place;
                c.check_quota(user_id, source, settlement, street, building)?;
                PyValue::Null
            }
            "link_address" => {
                let [source, settlement, street, building] = place;
                let label = a.opt_str("label").unwrap_or("");
                record(c.link_address(user_id, source, settlement, street, building, label)?)
            }
            "update_subscription" => {
                record(c.update_subscription(user_id, link_id, &a.changes())?)
            }
            "delete_subscription" => {
                c.delete_subscription(user_id, link_id)?;
                PyValue::Null
            }
            "users" => {
                let defaults = ["", "all", "all", "all", "created_at", "desc"]
                    .map(|t| PyValue::Str(t.to_string()));
                let names = ["q", "status", "subscriptions", "token", "sort", "direction"];
                let [q, status, subscriptions, token, sort, direction] =
                    std::array::from_fn(|i| a.or(names[i], &defaults[i]));
                let (hundred, zero) = (int(100), int(0));
                let page = |name, default| match a.or(name, default) {
                    PyValue::Int(py_value::PyInt::Small(i)) => *i,
                    _ => 0,
                };
                let (limit, offset) = (page("limit", &hundred), page("offset", &zero));
                let fields = [status, subscriptions, token, sort, direction];
                let query = py::user_query(limit, offset, q, fields)?;
                enc(&c.users(&query)?.to_py())
            }
            "update_user" => record(c.update_user(user_id, &a.changes())?),
            _ => return Err(PyError::new("AttributeError", method.to_string())),
        })
    }
}
