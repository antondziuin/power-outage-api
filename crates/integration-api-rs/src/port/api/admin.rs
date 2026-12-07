//! The admin integration routes of app/service_auth.py (`create_integration_admin_router`,
//! mounted with `dependencies=ADMIN` under `/api/admin/integrations`; `_admin_errors` turns a
//! `KeyError` into 404 and any `ValueError` into 422 with its text), over service-auth-rs's
//! `ServiceAuth` (routes plan L1).

use address_service_rs::port::api::AddressService;
use py_value::{PyError, PyValue};
use pydantic_compat::Model;
use request_models::service_auth::{IntegrationCreate, IntegrationUpdate};
use service_auth_rs::port::api::ServiceAuth;

use super::{Answer, Refusal, Written, dict, http, is_value_error, s, unhandled};

/// `_admin_errors`' 404.
pub const NO_INTEGRATION: &str = "Інтеграцію не знайдено";
/// `check_sources`' 422.
pub const SOURCE_UNAVAILABLE: &str = "Джерело не доступне для інтеграцій";

/// `with _admin_errors():` around a call of the authenticator.
pub fn admin_error(e: PyError) -> Refusal {
    match e.class {
        "KeyError" => http(404, NO_INTEGRATION),
        class if is_value_error(class) => http(422, &e.message),
        _ => unhandled(e),
    }
}

/// `integration_source_ids(manager)`.
pub fn source_ids(manager: &AddressService) -> Vec<String> {
    let supported = |id: &str| manager.supported(id).unwrap_or(false);
    service_auth_rs::port::api::integration_source_ids(&manager.parent.sources(), &supported)
}

/// `check_sources(source_ids, manager)`: every source must be one the integration API serves.
fn check_sources(ids: &[String], manager: &AddressService) -> Result<(), Refusal> {
    let available = source_ids(manager);
    match ids.iter().all(|id| available.contains(id)) {
        true => Ok(()),
        false => Err(http(422, SOURCE_UNAVAILABLE)),
    }
}

fn texts(items: &[String]) -> PyValue {
    PyValue::List(items.iter().map(|x| s(x)).collect())
}

/// `GET /api/admin/integrations`: a page of the integrations and their count (errors not
/// caught: main.py's 500).
pub fn integrations(auth: &ServiceAuth, limit: &PyValue, offset: &PyValue) -> Answer {
    let page = auth.list(limit, offset).map_err(unhandled)?;
    let total = auth.count().map_err(unhandled)?;
    let items = page.into_iter().map(PyValue::Dict).collect();
    Ok(Written::Value(
        200,
        dict([("integrations", PyValue::List(items)), ("total", total)]),
    ))
}

/// `POST /api/admin/integrations` (201): a new integration and its token; without
/// `allowed_sources`, every source the integration API serves.
pub fn create(auth: &ServiceAuth, manager: &AddressService, body: &IntegrationCreate) -> Answer {
    let allowed = match &body.allowed_sources {
        Some(ids) => ids.clone(),
        None => source_ids(manager),
    };
    check_sources(&allowed, manager)?;
    let issued = auth.create(
        &s(&body.name),
        &texts(&body.scopes),
        &texts(&allowed),
        &PyValue::Int(py_value::PyInt::Small(body.max_watches)),
    );
    let issued = issued.map_err(admin_error)?;
    Ok(Written::Value(201, issued.to_py()))
}

/// `PATCH /api/admin/integrations/{client_id}`: the fields the body gave
/// (`model_dump(exclude_unset=True)`).
pub fn update(
    auth: &ServiceAuth,
    manager: &AddressService,
    client_id: &str,
    body: &IntegrationUpdate,
) -> Answer {
    if let Some(ids) = &body.allowed_sources {
        check_sources(ids, manager)?;
    }
    let changes = body.dump().exclude_unset().into_dict().unwrap_or_default();
    let client = auth.update(client_id, &changes).map_err(admin_error)?;
    Ok(Written::Value(200, PyValue::Dict(client)))
}

/// `POST /api/admin/integrations/{client_id}/token`: a new token.
pub fn rotate(auth: &ServiceAuth, client_id: &str) -> Answer {
    let issued = auth.rotate(client_id).map_err(admin_error)?;
    Ok(Written::Value(200, issued.to_py()))
}

/// `DELETE /api/admin/integrations/{client_id}/token`: the token revoked.
pub fn revoke(auth: &ServiceAuth, client_id: &str) -> Answer {
    let client = auth.revoke(client_id).map_err(admin_error)?;
    Ok(Written::Value(200, PyValue::Dict(client)))
}
