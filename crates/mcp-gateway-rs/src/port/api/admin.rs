//! The MCP admin routes of app/mcp_auth.py (`create_mcp_admin_router`, under `/api/admin/mcp` with
//! `PrivateRoute`, mounted with `dependencies=ADMIN`; routes plan slice R8): `require_mcp_admin`,
//! then each `def` endpoint over mcp-store-rs's `McpStore` (routes plan L2), `_admin_errors`
//! turning a `KeyError` into 404 and a `ValueError` into 422 with its text.

use indexmap::IndexMap;
use mcp_store_rs::port::api::{McpStore, require_mcp_admin};
use py_value::{PyError, PyValue};
use pydantic_compat::Model;
use request_models::mcp_auth::{McpAccountCreate, McpAccountUpdate, McpSettingsUpdate};

/// `_admin_errors`' 404.
pub const NO_ACCOUNT: &str = "Обліковий запис MCP не знайдено";

/// What an endpoint raises.
#[derive(Clone, Debug, PartialEq)]
pub enum Refusal {
    /// `HTTPException(status, detail)`.
    Http { status: u16, detail: String },
    /// An exception the route does not catch: `Class: message`.
    Unhandled(String),
}

/// What an endpoint returns: the value FastAPI writes (`jsonable_encoder`) at the route's status.
pub type Answer = Result<(u16, PyValue), Refusal>;

fn unhandled(e: PyError) -> Refusal {
    Refusal::Unhandled(format!("{}: {}", e.class, e.message))
}

/// `with _admin_errors():` (`except ValueError` takes its subclasses too).
fn admin_error(e: PyError) -> Refusal {
    match e.class {
        "KeyError" => Refusal::Http {
            status: 404,
            detail: NO_ACCOUNT.to_string(),
        },
        "ValueError" | "UnicodeError" | "UnicodeEncodeError" | "UnicodeDecodeError" => {
            Refusal::Http {
                status: 422,
                detail: e.message,
            }
        }
        _ => unhandled(e),
    }
}

fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_string())
}

/// `require_mcp_admin(method)`: credential management needs the administrator's cookie or
/// password, not the read-only API token.
pub fn require(method: &str) -> Result<(), Refusal> {
    require_mcp_admin(method)
        .map(|_| ())
        .map_err(|detail| Refusal::Http {
            status: 403,
            detail: detail.to_string(),
        })
}

/// `GET /api/admin/mcp`: `store.status()`.
pub fn status(store: &McpStore) -> Answer {
    Ok((200, store.status().map_err(unhandled)?))
}

/// `PATCH /api/admin/mcp`: `store.set_enabled(body.enabled)`.
pub fn settings(store: &McpStore, body: &McpSettingsUpdate) -> Answer {
    Ok((200, store.set_enabled(body.enabled).map_err(unhandled)?))
}

/// `POST /api/admin/mcp/accounts` (201): the account and its token.
pub fn create(store: &McpStore, body: &McpAccountCreate) -> Answer {
    let created = store.create(&s(&body.name), &s(body.access_mode));
    Ok((201, created.map_err(admin_error)?))
}

/// `PATCH /api/admin/mcp/accounts/{account_id}`: `store.update(account_id,
/// **body.model_dump(exclude_unset=True))`.
pub fn update(store: &McpStore, account_id: &str, body: &McpAccountUpdate) -> Answer {
    let changes: IndexMap<String, PyValue> =
        body.dump().exclude_unset().into_dict().unwrap_or_default();
    let account = store
        .update(&s(account_id), &changes)
        .map_err(admin_error)?;
    Ok((200, PyValue::Dict(account)))
}

/// `POST /api/admin/mcp/accounts/{account_id}/token`: a new token.
pub fn rotate(store: &McpStore, account_id: &str) -> Answer {
    Ok((200, store.rotate(&s(account_id)).map_err(admin_error)?))
}

/// `DELETE /api/admin/mcp/accounts/{account_id}`: `{"ok": True}`.
pub fn delete(store: &McpStore, account_id: &str) -> Answer {
    store.delete(&s(account_id)).map_err(admin_error)?;
    let ok = IndexMap::from([("ok".to_string(), PyValue::Bool(true))]);
    Ok((200, PyValue::Dict(ok)))
}
