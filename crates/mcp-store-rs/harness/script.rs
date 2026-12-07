//! The McpStore of the harness export `script` (`src/port.rs`): the Rust twin of
//! `record-env/mcp_store_twin.py`. Test scaffolding, like `tests/`: it lives outside `src/` and
//! is included with `#[path]`. The steps and the rest of the script are notifications-rs's
//! (`notifications_rs::port::harness`), which calls [`Mcp`] for `["mcp", name, db]`.

use super::api::{MCP_ENDPOINT, McpEnv, McpStore, py, require_mcp_admin};
use db_rs::port::api::Database;
use notifications_rs::port::api::Env;
use notifications_rs::port::harness::{
    Args, Extension, Kind::*, Methods, Store, enc, record, records,
};
use py_value::{PyError, PyValue};
use std::sync::Arc;

/// `MCP_METHODS` of the twin.
#[rustfmt::skip]
const MCP_METHODS: Methods = &[
    ("enabled", &[], false),
    ("set_enabled", &[("enabled", Any, true)], false),
    ("status", &[], false),
    ("get", &[("account_id", Any, true)], false),
    ("list", &[], false),
    ("create", &[("name", Any, true), ("access_mode", Any, false)], false),
    ("update", &[("account_id", Any, true)], true),
    ("rotate", &[("account_id", Any, true)], false),
    ("revoke", &[("account_id", Any, true)], false),
    ("delete", &[("account_id", Any, true)], false),
    ("authenticate", &[("token", Any, true)], false),
    ("require_mcp_admin", &[("method", Str, true)], false),
];

/// The twin's `padded`: `token_urlsafe(n)` is `ceil(4n / 3)` characters long.
fn padded(token: String, nbytes: usize) -> String {
    let length = (4 * nbytes).div_ceil(3);
    let fill = length.saturating_sub(token.chars().count());
    token + &"_".repeat(fill)
}

/// `["mcp", name, db]` and `["mcp_bare", name, db]`: `McpStore(db, clock=..., endpoint=...)`.
pub struct Mcp;

impl Extension for Mcp {
    fn store(
        &self,
        op: &str,
        db: Arc<Database>,
        env: &Env,
    ) -> Option<Result<Arc<dyn Store>, PyError>> {
        let endpoint = match op {
            "mcp" => Some(MCP_ENDPOINT.to_string()),
            "mcp_bare" => None,
            _ => return None,
        };
        let tokens = env.tokens.clone();
        let env = McpEnv {
            clock: env.clock.clone(),
            tokens: Arc::new(move |n| Ok(padded(tokens(n)?, n))),
        };
        Some(McpStore::with_env(db, env, endpoint).map(|s| Arc::new(Handle(s)) as Arc<dyn Store>))
    }
}

struct Handle(McpStore);

impl Store for Handle {
    fn methods(&self) -> Methods {
        MCP_METHODS
    }

    fn call(&self, method: &str, a: &Args<'_>) -> Result<PyValue, PyError> {
        let m = &self.0;
        let id = a.any("account_id");
        Ok(match method {
            "enabled" => PyValue::Bool(m.enabled()?),
            "set_enabled" => enc(&m.set_enabled(py::switch(a.any("enabled"))?)?),
            "status" => enc(&m.status()?),
            "get" => record(m.get(id)?),
            "list" => records(m.list()?),
            "create" => {
                let full = PyValue::Str("full".to_string());
                enc(&m.create(a.any("name"), a.or("access_mode", &full))?)
            }
            "update" => record(m.update(id, &a.changes())?),
            "rotate" => enc(&m.rotate(id)?),
            "revoke" => record(m.revoke(id)?),
            "delete" => {
                m.delete(id)?;
                PyValue::Null
            }
            "authenticate" => match py::token(a.any("token")) {
                Some(token) => m.authenticate(token)?.map_or(PyValue::Null, record),
                None => PyValue::Null,
            },
            "require_mcp_admin" => match require_mcp_admin(a.str("method")) {
                Ok(method) => PyValue::Str(method.to_string()),
                Err(detail) => return Err(PyError::new("HTTPException", format!("403: {detail}"))),
            },
            _ => return Err(PyError::new("AttributeError", method.to_string())),
        })
    }
}
