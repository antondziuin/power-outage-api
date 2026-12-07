//! The street sweep admin routes of app/admin_sweep_api.py (`create_admin_street_sweep_router`,
//! app/admin_sweep_api.py:241-338; routes plan slice R3), mounted at main.py behind the admin gate
//! (`dependencies=ADMIN`), over the core's address service and its two sweeps (the street sweep
//! and the Kyiv group sweep of the state's source service).
//!
//! What FastAPI and `PrivateRoute` do around each endpoint is done here: the body is read and
//! parsed (a body `json.loads` cannot read is FastAPI's 400, which the original sends without
//! `PRIVATE_HEADERS`);
//! the path parameters (`source_id`: 1 to 64 characters; `mode`: `all` or `missing`) and the body
//! (`SweepStartRequest`, `SweepSettingsUpdate`, `GroupSweepSettingsUpdate`) are validated, and
//! any validation error is `PrivateRoute`'s `422 {"detail": "Некоректні поля запиту"}`; the
//! endpoint is sweep-admin-rs's port; its result is written through the route's
//! `response_model` (`SweepOverview`, `SweepSource`) with `PRIVATE_HEADERS`, an `HTTPException`
//! by FastAPI's handler with `PRIVATE_HEADERS` merged in, and an exception it does not catch is
//! main.py's 500. The sync endpoints (`overview`, `status`) and `configure_group_sweep` (whose
//! status the original reads in its thread pool) run on the core's tracked blocking pool.
//!
//! A sweep's runner, when the sweep is switched on and launched by the lifespan, reaches the
//! provider through the address clients, which net-guard refuses under `POWER_OUTBOUND=loopback`
//! (the provider path is proved in V1); a regional catalogue collection started here goes the
//! same way.

use std::sync::Arc;

use axum::extract::Request;
use axum::response::Response;
use core_runtime::private::{Outcome as Private, private_route};
use fastapi_compat::body::{ParseError, Payload, body_value, model_input, parse};
use fastapi_compat::query::{Default as Absent, Field, Kind, Value, extract};
use fastapi_compat::serialize::{ResponseModel, Type, endpoint_response};
use fastapi_compat::{BodyParam, Resolution, RouteClass, Router};
use request_models::admin_sweep_api::{
    GroupSweepSettingsUpdate, SweepSettingsUpdate, SweepStartRequest,
};
use request_models::{ErrorDetail, Loc, Model};
use starlette_compat::RawHeaders;
use sweep_admin_rs::port::api::{self as sweep, Answer, Refusal, models};

use super::front::CoreScope;
use super::residue::internal;
use super::state::Service;
use super::surrogate::Reread;
use crate::edge;

/// An endpoint of the router, by the name the original's route table gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreetSweep {
    Overview,
    Status,
    Group,
    Catalog,
    Start,
    Pause,
    Resume,
    Stop,
    Update,
}

impl StreetSweep {
    /// The route of `fastapi_compat::table::ROUTES` by its endpoint, under
    /// `/api/admin/street-sweep`.
    pub fn of(name: &str, path: &str) -> Option<StreetSweep> {
        if !path.starts_with("/api/admin/street-sweep") {
            return None;
        }
        Some(match name {
            "overview" => StreetSweep::Overview,
            "status" => StreetSweep::Status,
            "configure_group_sweep" => StreetSweep::Group,
            "refresh_catalog" => StreetSweep::Catalog,
            "start" => StreetSweep::Start,
            "pause" => StreetSweep::Pause,
            "resume" => StreetSweep::Resume,
            "stop" => StreetSweep::Stop,
            "update" => StreetSweep::Update,
            _ => return None,
        })
    }

    /// The body parameter (FastAPI reads the body of these routes only).
    fn body(self) -> BodyParam {
        match self {
            StreetSweep::Group | StreetSweep::Update => BodyParam::Required,
            StreetSweep::Start | StreetSweep::Resume => BodyParam::Optional,
            _ => BodyParam::None,
        }
    }

    /// The route's `status_code`.
    fn status(self) -> u16 {
        match self {
            StreetSweep::Catalog | StreetSweep::Start | StreetSweep::Resume => 202,
            _ => 200,
        }
    }

    /// The route's `response_model`.
    fn model(self) -> &'static Type {
        match self {
            StreetSweep::Overview => &models::OVERVIEW,
            _ => &models::SOURCE,
        }
    }
}

/// `SourceId`: `Path(min_length=1, max_length=64)`.
const SOURCE_ID: Field = Field {
    name: "source_id",
    kind: Kind::Str {
        min: Some(1),
        max: Some(64),
    },
    default: Absent::Required,
};
/// `Mode`: `Literal["all", "missing"]`.
const MODE: Field = Field {
    name: "mode",
    kind: Kind::Literal(&["all", "missing"]),
    default: Absent::Required,
};

/// What the route gives back: a `PrivateRoute` outcome, the exception line of main.py's 500, or
/// a request the core cannot answer as the original would.
enum Outcome {
    Answer(starlette_compat::Response),
    Unhandled(String),
    NotPorted,
}

/// A `PrivateRoute` outcome as its answer (`HTTPException`s with `PRIVATE_HEADERS` merged in).
fn private(outcome: Private) -> Outcome {
    match private_route(outcome) {
        Ok(answer) => Outcome::Answer(answer),
        Err(e) => Outcome::Unhandled(e.exception_line()),
    }
}

fn exception(status: u16, detail: String) -> Outcome {
    private(Private::HttpException {
        status,
        detail,
        headers: None,
    })
}

/// FastAPI's 400 for a body `json.loads` cannot read (or a `RecursionError`): measured against
/// the original, it reaches the client without `PrivateRoute`'s headers (no `Pragma`; the admin
/// gate's `Cache-Control` comes after `content-type`), unlike the endpoint's `HTTPException`s.
fn undecodable() -> Outcome {
    Outcome::Answer(fastapi_compat::body::undecodable())
}

/// The body as FastAPI reads it before validation: its payload, or the answer that replaces
/// validation (the 400, a `json_invalid` 422, not ported).
fn payload(
    headers: &[(Vec<u8>, Vec<u8>)],
    bytes: Vec<u8>,
) -> Result<fastapi_compat::body::Payload, Outcome> {
    match parse(headers, bytes.clone()) {
        Ok(payload) => Ok(payload),
        Err(ParseError::Undecodable) => Err(undecodable()),
        Err(ParseError::JsonInvalid { .. }) => Err(private(Private::RequestValidation)),
        // Every field of the three models refuses a `str` wherever it is (a number, a strict
        // int or bool, `extra="forbid"`, not a dict), and the 422 does not show the errors: a
        // body that parses keeping the surrogate is the 422 too. One whose every surrogate
        // `json.loads` dropped (a repeated key) is validated as any body.
        Err(ParseError::LoneSurrogate) => match super::surrogate::reread(&bytes) {
            Reread::Value(value) => Ok(Payload::Json(value)),
            Reread::Undecodable => Err(undecodable()),
            Reread::Invalid(_) | Reread::Parses => Err(private(Private::RequestValidation)),
            Reread::NotPorted => Err(Outcome::NotPorted),
        },
    }
}

/// The body validated by the route's model, its errors added to `errors`.
fn validated<M: Model>(
    payload: fastapi_compat::body::Payload,
    param: BodyParam,
    errors: &mut Vec<ErrorDetail>,
) -> Option<M> {
    let value = match body_value(payload, param) {
        Ok(Some(value)) => value,
        Ok(None) => return None,
        Err(e) => {
            errors.push(e);
            return None;
        }
    };
    let input = match model_input(&value) {
        Ok(input) => input,
        Err(e) => {
            errors.push(e);
            return None;
        }
    };
    match M::validate_body(input, &[Loc::Key("body".into())]) {
        Ok(body) => Some(body),
        Err(found) => {
            errors.extend(found);
            None
        }
    }
}

fn text(value: Option<&Value>) -> String {
    match value {
        Some(Value::Str(text)) => text.clone(),
        _ => String::new(),
    }
}

/// The answer of `route` to an admitted, routed request of core mode whose body
/// `front::route` has let through `BodyLimitMiddleware`.
pub async fn answer(route: StreetSweep, service: Arc<Service>, request: Request) -> Response {
    let route_path = edge::route_path(&request).unwrap_or_default();
    let path = request
        .extensions()
        .get::<CoreScope>()
        .map(|scope| scope.path.clone())
        .unwrap_or_default();
    let headers: Vec<(Vec<u8>, Vec<u8>)> = request
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str().as_bytes().to_vec(), v.as_bytes().to_vec()))
        .collect();
    let params = match Router::app().resolve(request.method().as_str(), &path) {
        Resolution::Found { params, .. } => params,
        _ => return crate::core::unproxied(request).await,
    };
    let blocking = crate::core::of(&request).map(|core| core.blocking_pool());
    // FastAPI reads the body of a route with a body parameter only; the others answer with it
    // unread, as the residue routes do.
    let (request, bytes) = if route.body() != BodyParam::None {
        let (parts, received) = request.into_parts();
        let bytes = match axum::body::to_bytes(received, usize::MAX).await {
            Ok(bytes) => bytes.to_vec(),
            Err(e) => {
                let request = Request::from_parts(parts, axum::body::Body::empty());
                return internal(request, &route_path, &format!("OSError: {e}"));
            }
        };
        (Request::from_parts(parts, axum::body::Body::empty()), bytes)
    } else {
        (request, Vec::new())
    };
    let Some(blocking) = blocking else {
        return crate::core::unproxied(request).await;
    };
    let outcome = endpoint(route, service, blocking, &params, &headers, bytes).await;
    match outcome {
        Outcome::Answer(response) => edge::answer(request, response, route_path).await,
        Outcome::Unhandled(line) => internal(request, &route_path, &line),
        Outcome::NotPorted => crate::core::unproxied(request).await,
    }
}

/// Reading the body, validation, then the endpoint and its answer.
async fn endpoint(
    route: StreetSweep,
    service: Arc<Service>,
    blocking: blocking_pool::BlockingPool,
    params: &[(&'static str, String)],
    headers: &[(Vec<u8>, Vec<u8>)],
    bytes: Vec<u8>,
) -> Outcome {
    let param = route.body();
    // `request.json()` comes before the parameters are validated.
    let payload = match param {
        BodyParam::None => None,
        _ => match payload(headers, bytes) {
            Ok(payload) => Some(payload),
            Err(outcome) => return outcome,
        },
    };
    let mut errors = Vec::new();
    let fields: &[Field] = match route {
        StreetSweep::Overview => &[],
        StreetSweep::Status | StreetSweep::Group | StreetSweep::Catalog => &[SOURCE_ID],
        _ => &[SOURCE_ID, MODE],
    };
    let values = extract("path", params, fields, &mut errors);
    let (source, mode) = (
        text(values.first().and_then(Option::as_ref)),
        text(values.get(1).and_then(Option::as_ref)),
    );
    let (mut start, mut settings, mut group) = (None, None, None);
    if let Some(payload) = payload {
        match route {
            StreetSweep::Start => {
                start = validated::<SweepStartRequest>(payload, param, &mut errors)
            }
            StreetSweep::Group => {
                group = validated::<GroupSweepSettingsUpdate>(payload, param, &mut errors)
            }
            _ => settings = validated::<SweepSettingsUpdate>(payload, param, &mut errors),
        }
    }
    if !errors.is_empty() {
        return private(Private::RequestValidation);
    }
    let sync = |work: Box<dyn FnOnce() -> Answer + Send>| async move {
        blocking
            .run(work)
            .await
            .unwrap_or_else(|e| Err(Refusal::Unhandled(format!("RuntimeError: {e}"))))
    };
    let sweeps = &*service.sweeps;
    let answer = match route {
        StreetSweep::Overview => {
            let service = Arc::clone(&service);
            sync(Box::new(move || sweep::overview(&service.sweeps))).await
        }
        StreetSweep::Status => {
            let service = Arc::clone(&service);
            sync(Box::new(move || sweep::status(&service.sweeps, &source))).await
        }
        StreetSweep::Group => match group {
            Some(body) => {
                let service = Arc::clone(&service);
                let configure =
                    move || sweep::configure_group_sweep(&service.sweeps, &source, &body);
                sync(Box::new(configure)).await
            }
            None => return Outcome::Unhandled("TypeError: no body".into()),
        },
        StreetSweep::Catalog => sweep::refresh_catalog(sweeps, &source).await,
        StreetSweep::Start => sweep::start(sweeps, &source, &mode, start.as_ref()).await,
        StreetSweep::Pause => sweep::pause(sweeps, &source, &mode).await,
        StreetSweep::Resume => sweep::resume(sweeps, &source, &mode, settings.as_ref()).await,
        StreetSweep::Stop => sweep::stop(sweeps, &source, &mode).await,
        StreetSweep::Update => match settings {
            Some(body) => sweep::update(sweeps, &source, &mode, &body).await,
            None => return Outcome::Unhandled("TypeError: no body".into()),
        },
    };
    written(route, answer)
}

/// The endpoint's answer as FastAPI and `PrivateRoute` write it.
fn written(route: StreetSweep, answer: Answer) -> Outcome {
    match answer {
        Ok(content) => match endpoint_response(
            ResponseModel::Model(route.model()),
            RouteClass::Private,
            route.status(),
            &content,
            &RawHeaders::new(),
        ) {
            Ok(response) => private(Private::Answer(response)),
            Err(e) => Outcome::Unhandled(e.exception_line()),
        },
        Err(Refusal::Http(status, detail)) => exception(status, detail),
        Err(Refusal::Unhandled(line)) => Outcome::Unhandled(line),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_routes_are_found_by_their_endpoint_under_the_prefix() {
        let table = fastapi_compat::table::ROUTES
            .iter()
            .filter(|r| r.path.starts_with("/api/admin/street-sweep"));
        let mut found = 0;
        for route in table {
            let sweep = StreetSweep::of(route.name, route.path).expect("a sweep route");
            assert_eq!(route.class, RouteClass::Private, "{route:?}");
            assert_eq!(route.body, sweep.body(), "{route:?}");
            found += 1;
        }
        assert_eq!(found, 9);
        assert_eq!(StreetSweep::of("status", "/status"), None);
        assert_eq!(
            StreetSweep::of("get_proxy", "/api/admin/street-sweep"),
            None
        );
    }

    /// The answer `payload` and validation give `data` sent as `application/json` to
    /// `POST /api/admin/street-sweep/dtek-kyiv/all/start`: its status, or 0 where the core does
    /// not port the request, or 200 for a body the model takes.
    fn status_of(data: &[u8]) -> u16 {
        let headers = [(b"content-type".to_vec(), b"application/json".to_vec())];
        let payload = match payload(&headers, data.to_vec()) {
            Ok(payload) => payload,
            Err(Outcome::Answer(answer)) => return answer.status,
            Err(Outcome::Unhandled(line)) => panic!("{line}"),
            Err(Outcome::NotPorted) => return 0,
        };
        let mut errors = Vec::new();
        let body = validated::<SweepStartRequest>(payload, BodyParam::Optional, &mut errors);
        match (body, errors.is_empty()) {
            (_, false) => 422,
            _ => 200,
        }
    }

    #[test]
    fn bodies_get_the_private_answers() {
        assert_eq!(status_of(b""), 200);
        assert_eq!(status_of(b"null"), 200);
        assert_eq!(status_of(br#"{"restart": true, "delay_seconds": 5}"#), 200);
        for refused in [
            &br#"{"delay_seconds": "5"}"#[..],
            br#"{"x": 1}"#,
            b"[]",
            b"{",
            br#"{"delay_seconds": NaN}"#,
            br#"{"delay_seconds": "\ud800"}"#,
            br#"{"\udc00": 1}"#,
            br#""\ud800""#,
            br#"{"restart": true} x"#,
            br#"{"restart": "\ud800"} x"#,
        ] {
            assert_eq!(
                status_of(refused),
                422,
                "{}",
                String::from_utf8_lossy(refused)
            );
        }
        assert_eq!(status_of(b"{\"x\": \"\xff\"}"), 400);
        let depth = fastapi_compat::body::BODY_JSON_DEPTH;
        let nested = |n: usize| {
            let mut data = br#"["\ud800", "#.to_vec();
            data.extend(std::iter::repeat_n(b'[', n - 1));
            data.extend(std::iter::repeat_n(b']', n));
            data
        };
        assert_eq!(status_of(&nested(depth)), 422);
        assert_eq!(status_of(&nested(depth + 1)), 400);
        // A value nested past the boundary that closes before a later fault: CPython built it
        // first (R3 review, measured on the launcher path: fastapi-compat depth.json).
        let deep_then = |n: usize, tail: &[u8]| {
            let mut data = vec![b'['; n];
            data.extend(std::iter::repeat_n(b']', n));
            data.extend_from_slice(tail);
            data
        };
        assert_eq!(status_of(&deep_then(depth, b" x")), 422);
        assert_eq!(status_of(&deep_then(depth + 1, b" x")), 400);
        assert_eq!(status_of(&deep_then(depth + 2, b" x")), 400);
    }

    /// `json.loads` keeps the last value of a repeated key: a lone surrogate in an earlier one
    /// is gone from the value the original validates (R3 review, probed against the original).
    #[test]
    fn a_surrogate_json_loads_drops_is_not_validated() {
        for taken in [
            &br#"{"delay_seconds": "\ud800", "delay_seconds": 5}"#[..],
            br#"{"delay_seconds": "\ud800", "delay_seconds": null}"#,
            br#"{"restart": "\udfff", "restart": true}"#,
            b"{\"delay_seconds\": \"\xed\xa0\x80\", \"delay_seconds\": 9}",
        ] {
            assert_eq!(status_of(taken), 200, "{}", String::from_utf8_lossy(taken));
        }
        for refused in [
            &br#"{"restart": true, "restart": "\ud800"}"#[..],
            br#"{"restart": "\ud800", "restart": true, "x": "\udc00"}"#,
            br#"{"delay_seconds": "\ud800", "delay_seconds": "5"}"#,
        ] {
            assert_eq!(
                status_of(refused),
                422,
                "{}",
                String::from_utf8_lossy(refused)
            );
        }
    }

    #[test]
    fn a_refusal_carries_the_private_headers() {
        let Outcome::Answer(answer) = exception(409, "x".into()) else {
            panic!("an answer");
        };
        assert_eq!(answer.status, 409);
        let names: Vec<String> = answer
            .headers
            .fields()
            .iter()
            .map(|(k, _)| String::from_utf8_lossy(k).to_lowercase())
            .collect();
        assert!(names.contains(&"cache-control".to_string()), "{names:?}");
        assert!(names.contains(&"pragma".to_string()), "{names:?}");
        // The 400 of an unreadable body carries no private header (measured on the original).
        let Outcome::Answer(answer) = undecodable() else {
            panic!("an answer");
        };
        assert_eq!(answer.status, 400);
        assert!(String::from_utf8_lossy(&answer.body).contains("error parsing the body"));
        let names: Vec<String> = answer
            .headers
            .fields()
            .iter()
            .map(|(k, _)| String::from_utf8_lossy(k).to_lowercase())
            .collect();
        assert!(!names.contains(&"pragma".to_string()), "{names:?}");
    }
}
