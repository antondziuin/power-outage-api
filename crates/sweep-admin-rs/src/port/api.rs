//! The Rust API of the street sweep admin routes (`create_admin_street_sweep_router`,
//! app/admin_sweep_api.py:241-338): each endpoint over the address service's two sweeps
//! (`manager.sweep`, street-sweep-rs's `StreetSweep`, and `manager.group_sweep`,
//! kyiv-group-sweep-rs's `KyivGroupSweep`, as address-service-rs's [`ServiceSweeps`] holds them),
//! after FastAPI has validated the request (rust/app's core mode does that with request-models
//! and fastapi-compat, routes plan slice R3).
//!
//! An endpoint gives the dict the route returns (written through its `response_model`,
//! [`models`]), an `HTTPException` it raises ([`Refusal::Http`]; `_sweep_errors` turns the
//! sweeps' `KeyError`, `SweepUnavailable`, `SweepStopping` and `ValueError` into 404, 409, 503
//! and 422), or the exception line of an error the route does not catch ([`Refusal::Unhandled`],
//! main.py's 500). Handlers change the saved jobs and wake the source's runner; they never wait
//! for a provider.

pub mod models;

use address_service_rs::port::api::ServiceSweeps;
use kyiv_group_sweep_rs::port::api::GroupLookup;
use py_value::{PyError, PyInt, PyValue};
use request_models::admin_sweep_api::{
    GroupSweepSettingsUpdate, SweepSettingsUpdate, SweepStartRequest,
};
use street_sweep_rs::port::api::Patch;

/// The 404 of `_sweep_errors` (a `KeyError`: an unknown source).
pub const NOT_FOUND: &str = "Джерело не знайдено";
/// `configure_group_sweep` for a source other than Kyiv (`SweepUnavailable`, 409).
pub const KYIV_ONLY: &str = "Додаткова перевірка YASNO доступна лише для Києва";
/// `configure_group_sweep` while the service stops (`SweepStopping`, 503).
pub const STOPPING: &str = "Сервіс зупиняється";
/// `update` with nothing to change (422, before the source is looked up).
pub const NOTHING_TO_UPDATE: &str = "Вкажіть паузу, період або дозвіл запитів через проксі";
/// The only source with a Kyiv group sweep.
pub const KYIV: &str = "dtek-kyiv";

/// The exception classes that are `ValueError`s in the original (`except ValueError` takes them):
/// `ValueError` itself and the subclasses these calls can raise (app/address_service.py:84-96,
/// `json.JSONDecodeError`, `UnicodeError`'s subclasses).
const VALUE_ERRORS: [&str; 8] = [
    "ValueError",
    "AddressPollingDisabled",
    "AddressPollQueueFull",
    "UnknownBuilding",
    "CatalogMismatch",
    "JSONDecodeError",
    "UnicodeDecodeError",
    "UnicodeEncodeError",
];

/// What an endpoint raises.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// `HTTPException(status, detail)`.
    Http(u16, String),
    /// An exception the route does not catch: `Class: message`.
    Unhandled(String),
}

/// What an endpoint gives back: the dict FastAPI validates against the route's response model.
pub type Answer = Result<PyValue, Refusal>;

/// The two sweeps of the address service (`manager.sweep`, `manager.group_sweep`).
pub type Sweeps<L> = ServiceSweeps<L>;

/// `with _sweep_errors():` around a sweep's call.
pub fn sweep_error(e: PyError) -> Refusal {
    match e.class {
        "KeyError" => Refusal::Http(404, NOT_FOUND.to_string()),
        "SweepUnavailable" => Refusal::Http(409, e.message),
        "SweepStopping" => Refusal::Http(503, e.message),
        class if VALUE_ERRORS.contains(&class) => Refusal::Http(422, e.message),
        class => Refusal::Unhandled(format!("{class}: {}", e.message)),
    }
}

fn unhandled(e: PyError) -> Refusal {
    Refusal::Unhandled(format!("{}: {}", e.class, e.message))
}

/// A field of `model_dump(exclude_none=True)` as the keyword the sweep gets (`Null`: left out).
fn given<T>(value: Option<T>, to: impl FnOnce(T) -> PyValue) -> PyValue {
    value.map_or(PyValue::Null, to)
}

/// `_settings(body)`: `body.model_dump(exclude_none=True)` as the sweep's keyword arguments (a
/// `null` means "do not change"); no body is no argument.
pub fn patch_of(body: Option<&SweepSettingsUpdate>) -> Patch {
    let Some(body) = body else {
        return Patch::default();
    };
    Patch {
        delay_seconds: given(body.delay_seconds, PyValue::Float),
        period_seconds: given(body.period_seconds, |p| PyValue::Int(PyInt::Small(p))),
        use_proxy: given(body.use_proxy, PyValue::Bool),
    }
}

/// `GET ""` (`overview`): `manager.sweep.overview()`, with no `_sweep_errors` around it.
pub fn overview<L: GroupLookup + 'static>(sweeps: &Sweeps<L>) -> Answer {
    sweeps.street.overview().map_err(unhandled)
}

/// `GET /{source_id}` (`status`): `manager.sweep.source_status(source_id)`.
pub fn status<L: GroupLookup + 'static>(sweeps: &Sweeps<L>, source_id: &str) -> Answer {
    sweeps.street.source_status(source_id).map_err(sweep_error)
}

/// `PATCH /{source_id}/group-sweep` (`configure_group_sweep`): the source must exist and be
/// Kyiv, the service must not be stopping; then `manager.group_sweep.configure(**body)` and the
/// source's status (which the original reads in its thread pool).
pub fn configure_group_sweep<L: GroupLookup + 'static>(
    sweeps: &Sweeps<L>,
    source_id: &str,
    body: &GroupSweepSettingsUpdate,
) -> Answer {
    sweeps.street.source(source_id).map_err(sweep_error)?;
    if source_id != KYIV {
        return Err(Refusal::Http(409, KYIV_ONLY.to_string()));
    }
    if sweeps.street.stopping() {
        return Err(Refusal::Http(503, STOPPING.to_string()));
    }
    let enabled = given(body.enabled, PyValue::Bool);
    let delay = given(body.delay_seconds, PyValue::Float);
    sweeps
        .group
        .configure(&enabled, &delay)
        .map_err(sweep_error)?;
    status(sweeps, source_id)
}

/// `POST /{source_id}/catalog` (`refresh_catalog`, 202): the regional catalogue is collected in
/// the background; the answer does not wait for the provider.
pub async fn refresh_catalog<L: GroupLookup + 'static>(
    sweeps: &Sweeps<L>,
    source_id: &str,
) -> Answer {
    let found = sweeps.street.refresh_catalog(source_id).await;
    found.map_err(sweep_error)
}

/// `POST /{source_id}/{mode}/start` (`start`, 202), with the body's settings and `restart`.
pub async fn start<L: GroupLookup + 'static>(
    sweeps: &Sweeps<L>,
    source_id: &str,
    mode: &str,
    body: Option<&SweepStartRequest>,
) -> Answer {
    let patch = patch_of(body.map(|b| &b.settings));
    let restart = PyValue::Bool(body.is_some_and(|b| b.restart));
    let found = sweeps.street.start(source_id, mode, &patch, &restart).await;
    found.map_err(sweep_error)
}

/// `POST /{source_id}/{mode}/pause` (`pause`).
pub async fn pause<L: GroupLookup + 'static>(
    sweeps: &Sweeps<L>,
    source_id: &str,
    mode: &str,
) -> Answer {
    let found = sweeps.street.pause(source_id, mode).await;
    found.map_err(sweep_error)
}

/// `POST /{source_id}/{mode}/resume` (`resume`, 202), with the body's settings.
pub async fn resume<L: GroupLookup + 'static>(
    sweeps: &Sweeps<L>,
    source_id: &str,
    mode: &str,
    body: Option<&SweepSettingsUpdate>,
) -> Answer {
    let found = sweeps.street.resume(source_id, mode, &patch_of(body)).await;
    found.map_err(sweep_error)
}

/// `POST /{source_id}/{mode}/stop` (`stop`).
pub async fn stop<L: GroupLookup + 'static>(
    sweeps: &Sweeps<L>,
    source_id: &str,
    mode: &str,
) -> Answer {
    let found = sweeps.street.stop(source_id, mode).await;
    found.map_err(sweep_error)
}

/// `PATCH /{source_id}/{mode}` (`update`): nothing to change is the 422 of the route itself,
/// before the source is looked up; then `manager.sweep.update(...)`.
pub async fn update<L: GroupLookup + 'static>(
    sweeps: &Sweeps<L>,
    source_id: &str,
    mode: &str,
    body: &SweepSettingsUpdate,
) -> Answer {
    let patch = patch_of(Some(body));
    if patch == Patch::default() {
        return Err(Refusal::Http(422, NOTHING_TO_UPDATE.to_string()));
    }
    let found = sweeps.street.update_settings(source_id, mode, &patch).await;
    found.map_err(sweep_error)
}
