//! The proxy admin routes of app/proxy.py (`create_proxy_router`, app/proxy.py:1554-1741; routes
//! plan slice R2), mounted at main.py:224 behind the admin gate, over the core's source service,
//! its proxy pool (the pool `set_active_proxy_pool` makes active, a field of the state) and the
//! process's provider request log.
//!
//! What FastAPI does around each endpoint is done here: the query parameters and the body
//! (`ProxyUpdateRequest`, `ProxyPoolImportRequest`, `ProxyPoolUseRequest`,
//! `ProxyPoolCandidateRequest`) are validated as FastAPI validates them, and any validation error
//! is `_ProxyAdminRoute`'s `HTTPException(422, "Некоректні параметри проксі")`; the endpoint is
//! proxy-admin-rs's port; its result is written as FastAPI writes a `dict[str, Any]`, an
//! `HTTPException` it raises by FastAPI's handler, and an exception it does not catch is
//! main.py's 500. The sync endpoints (`get_proxy`, `get_provider_logs`, `clear_provider_logs`,
//! `get_proxy_pool`) run on the core's tracked blocking pool, as FastAPI runs them in its thread
//! pool. The list download of the import goes through proxy-import-rs (net-guard, its TLS context
//! prepared on the tracked pool).

use std::sync::Arc;

use axum::extract::Request;
use axum::response::Response;
use fastapi_compat::body::{ParseError, Payload, body_value, model_input, parse, undecodable};
use fastapi_compat::errors::validation_answer;
use fastapi_compat::query::{Bounds, Default as Absent, Field, Kind, Value, extract, parse_qsl};
use fastapi_compat::serialize::{DICT_ANY, ResponseModel, endpoint_response};
use fastapi_compat::{BodyParam, HttpException, RouteClass};
use proxy_admin_rs::port::api::{self as admin, Answer, Download, LogsQuery, Refusal};
use proxy_import_rs::port::api::Network;
use py_value::PyInt;
use request_models::proxy::{
    ProxyPoolCandidateRequest, ProxyPoolImportRequest, ProxyPoolUseRequest, ProxyUpdateRequest,
};
use request_models::{ErrorDetail, Loc, Model};
use starlette_compat::RawHeaders;
use starlette_compat::headers::from_latin1;

use super::front::CoreScope;
use super::residue::internal;
use super::state::Service;
use super::surrogate::Reread;
use crate::edge::{self, Clock};

/// An endpoint of the router, by the name the original's route table gives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyAdmin {
    Get,
    Update,
    Check,
    Logs,
    ClearLogs,
    Pool,
    Import,
    Use,
    Scan,
    Add,
    Remove,
}

impl ProxyAdmin {
    /// The route of `fastapi_compat::table::ROUTES` by its endpoint, under `/api/admin/proxy`.
    pub fn of(name: &str, path: &str) -> Option<ProxyAdmin> {
        if !path.starts_with("/api/admin/proxy") {
            return None;
        }
        Some(match name {
            "get_proxy" => ProxyAdmin::Get,
            "update_proxy" => ProxyAdmin::Update,
            "check_proxy" => ProxyAdmin::Check,
            "get_provider_logs" => ProxyAdmin::Logs,
            "clear_provider_logs" => ProxyAdmin::ClearLogs,
            "get_proxy_pool" => ProxyAdmin::Pool,
            "import_proxy_pool" => ProxyAdmin::Import,
            "use_proxy_pool_candidate" => ProxyAdmin::Use,
            "scan_proxy_pool" => ProxyAdmin::Scan,
            "add_proxy_pool_candidate" => ProxyAdmin::Add,
            "remove_proxy_pool_candidate" => ProxyAdmin::Remove,
            _ => return None,
        })
    }
}

/// `str | None = None`.
const fn text(name: &'static str) -> Field {
    Field {
        name,
        kind: Kind::Str {
            min: None,
            max: None,
        },
        default: Absent::None,
    }
}

/// `int = <default>` (any size).
const fn int(name: &'static str, default: i64) -> Field {
    Field {
        name,
        kind: Kind::Int(Bounds {
            gt: None,
            ge: None,
            lt: None,
            le: None,
        }),
        default: Absent::Int(default),
    }
}

const SCOPE: Field = Field {
    name: "scope",
    kind: Kind::Str {
        min: None,
        max: None,
    },
    default: Absent::Str("all"),
};

/// `get_provider_logs(source, sources, scope, channel, status, operation, limit)`.
const LOGS: [Field; 7] = [
    text("source"),
    text("sources"),
    SCOPE,
    text("channel"),
    text("status"),
    text("operation"),
    int("limit", 200),
];
/// `clear_provider_logs(source, sources, scope)`.
const CLEAR: [Field; 3] = [text("source"), text("sources"), SCOPE];
/// `get_proxy_pool(limit=50)`.
const POOL: [Field; 1] = [int("limit", 50)];
/// `scan_proxy_pool(max_candidates=24)`.
const SCAN: [Field; 1] = [int("max_candidates", 24)];
/// `remove_proxy_pool_candidate(address: str)`.
const REMOVE: [Field; 1] = [Field {
    name: "address",
    kind: Kind::Str {
        min: None,
        max: None,
    },
    default: Absent::Required,
}];

/// What validation gives an endpoint, or the answer that replaces it.
enum Outcome {
    Answer(starlette_compat::Response),
    Unhandled(String),
    NotPorted,
}

/// The validated query values (in the fields' order), or `_ProxyAdminRoute`'s 422.
fn query_values(
    query: &str,
    fields: &[Field],
    route_path: &str,
) -> Result<Vec<Option<Value>>, Outcome> {
    let pairs = parse_qsl(query, None).unwrap_or_default();
    let mut errors = Vec::new();
    let values = extract("query", &pairs, fields, &mut errors);
    match errors.is_empty() {
        true => Ok(values),
        false => Err(invalid(route_path, &errors)),
    }
}

fn invalid(route_path: &str, errors: &[ErrorDetail]) -> Outcome {
    match validation_answer(RouteClass::ProxyAdmin, route_path, errors) {
        Ok(answer) => Outcome::Answer(answer),
        Err(e) => Outcome::Unhandled(e.exception_line()),
    }
}

/// FastAPI's validation of the body parameter: `None` for an optional body that is absent or
/// `null`.
fn body<M: Model>(
    headers: &[(Vec<u8>, Vec<u8>)],
    bytes: Vec<u8>,
    param: BodyParam,
    route_path: &str,
) -> Result<Option<M>, Outcome> {
    let payload = match parse(headers, bytes.clone()) {
        Ok(payload) => payload,
        Err(ParseError::LoneSurrogate) => match super::surrogate::reread(&bytes) {
            Reread::Value(value) => Payload::Json(value),
            reread => return Err(with_surrogate(reread, route_path)),
        },
        Err(ParseError::Undecodable) => return Err(Outcome::Answer(undecodable())),
        Err(error) => {
            let errors: Vec<ErrorDetail> = error.detail().into_iter().collect();
            return Err(invalid(route_path, &errors));
        }
    };
    let value = body_value(payload, param).map_err(|e| invalid(route_path, &[e]))?;
    let Some(value) = value else {
        return Ok(None);
    };
    let input = model_input(&value).map_err(|e| invalid(route_path, &[e]))?;
    M::validate_body(input, &[Loc::Key("body".into())])
        .map(Some)
        .map_err(|errors| invalid(route_path, &errors))
}

/// The answer to a JSON body that holds a lone surrogate (an escape like `\ud800`, or the bytes
/// of one), which CPython keeps in a `str` and py-value cannot carry ([`super::surrogate`]),
/// unless `json.loads` dropped every one (the value of a key repeated later: validated as any
/// body). When `json.loads` parses it keeping one, the original's value holds it in a `str`, which
/// pydantic refuses wherever it is: `string_unicode` in a `StrictStr` field, a parsing or type
/// error in the `StrictBool`, `int` and `float` fields of the four models, `extra_forbidden`
/// under any other key, `model_type` when the body is not a dict. That is `_ProxyAdminRoute`'s
/// 422, which does not depend on the errors.
fn with_surrogate(reread: Reread, route_path: &str) -> Outcome {
    match reread {
        Reread::Undecodable => Outcome::Answer(undecodable()),
        Reread::Invalid(errors) => invalid(route_path, &errors),
        Reread::Parses | Reread::Value(_) => invalid(route_path, &[]),
        Reread::NotPorted => Outcome::NotPorted,
    }
}

fn some_text(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::Str(text)) => Some(text.clone()),
        _ => None,
    }
}

fn some_int(value: Option<&Value>) -> PyInt {
    match value {
        Some(Value::Int(n)) => n.clone(),
        _ => PyInt::Small(0),
    }
}

/// The endpoint's answer as FastAPI writes it.
fn written(answer: Answer) -> Outcome {
    match answer {
        Ok(content) => match endpoint_response(
            ResponseModel::Model(&DICT_ANY),
            RouteClass::ProxyAdmin,
            200,
            &content,
            &RawHeaders::new(),
        ) {
            Ok(response) => Outcome::Answer(response),
            Err(e) => Outcome::Unhandled(e.exception_line()),
        },
        Err(Refusal::Http(status, detail)) => match HttpException::text(status, &detail).response()
        {
            Ok(response) => Outcome::Answer(response),
            Err(e) => Outcome::Unhandled(e.exception_line()),
        },
        Err(Refusal::Unhandled(line)) => Outcome::Unhandled(line),
    }
}

/// `fetch_proxy_list(url)` over the process's network (net-guard), its TLS context prepared on
/// the core's tracked blocking pool.
fn download(blocking: blocking_pool::BlockingPool) -> Download {
    // `Network` has no clock: its seams are the resolver, the TCP backend and the TLS context.
    let network = Arc::new(Network {
        blocking,
        ..Network::default()
    });
    Arc::new(move |url: String| {
        let network = Arc::clone(&network);
        Box::pin(async move { proxy_import_rs::port::api::fetch_proxy_list(&url, &network).await })
    })
}

/// The answer of `route` to an admitted, routed request of core mode whose body
/// `front::route` has let through `BodyLimitMiddleware`.
pub async fn answer(
    route: ProxyAdmin,
    service: Arc<Service>,
    clock: Clock,
    request: Request,
) -> Response {
    let route_path = edge::route_path(&request).unwrap_or_default();
    let query = request
        .extensions()
        .get::<CoreScope>()
        .map(|scope| from_latin1(&scope.query))
        .unwrap_or_default();
    let headers: Vec<(Vec<u8>, Vec<u8>)> = request
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str().as_bytes().to_vec(), v.as_bytes().to_vec()))
        .collect();
    let blocking = crate::core::of(&request).map(|core| core.blocking_pool());
    // FastAPI reads the body of a route with a body parameter only; the others answer with it
    // unread, as the residue routes do.
    let with_body = matches!(
        route,
        ProxyAdmin::Update
            | ProxyAdmin::Check
            | ProxyAdmin::Import
            | ProxyAdmin::Use
            | ProxyAdmin::Add
    );
    let (request, bytes) = if with_body {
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
    let input = Input {
        query: &query,
        headers: &headers,
        route_path: &route_path,
        blocking,
        logs: super::clocks::provider_log(clock),
    };
    let outcome = endpoint(route, service, input, bytes)
        .await
        .unwrap_or_else(|outcome| outcome);
    match outcome {
        Outcome::Answer(response) => edge::answer(request, response, route_path).await,
        Outcome::Unhandled(line) => internal(request, &route_path, &line),
        Outcome::NotPorted => crate::core::unproxied(request).await,
    }
}

/// What an endpoint reads besides the service and the body.
struct Input<'a> {
    query: &'a str,
    headers: &'a [(Vec<u8>, Vec<u8>)],
    route_path: &'a str,
    /// The core's tracked blocking pool.
    blocking: blocking_pool::BlockingPool,
    /// The process's provider request log, on the core's clock.
    logs: &'static logs_rs::port::api::ProviderRequestLog,
}

/// Validation, then the endpoint.
async fn endpoint(
    route: ProxyAdmin,
    service: Arc<Service>,
    input: Input<'_>,
    bytes: Vec<u8>,
) -> Result<Outcome, Outcome> {
    let Input {
        query,
        headers,
        route_path,
        blocking,
        logs,
    } = input;
    let svc = &*service;
    let pool = blocking.clone();
    let sync = |work: Box<dyn FnOnce() -> Answer + Send>| async move {
        pool.run(work)
            .await
            .unwrap_or_else(|e| Err(Refusal::Unhandled(format!("RuntimeError: {e}"))))
    };
    let answer = match route {
        ProxyAdmin::Get => {
            let service = Arc::clone(&service);
            sync(Box::new(move || admin::get_proxy(&service))).await
        }
        ProxyAdmin::Logs => {
            let v = query_values(query, &LOGS, route_path)?;
            let q = LogsQuery {
                source: some_text(v[0].as_ref()),
                sources: some_text(v[1].as_ref()),
                scope: some_text(v[2].as_ref()).unwrap_or_default(),
                channel: some_text(v[3].as_ref()),
                status: some_text(v[4].as_ref()),
                operation: some_text(v[5].as_ref()),
                limit: some_int(v[6].as_ref()),
            };
            let service = Arc::clone(&service);
            sync(Box::new(move || {
                admin::get_provider_logs(&service, logs, &q)
            }))
            .await
        }
        ProxyAdmin::ClearLogs => {
            let v = query_values(query, &CLEAR, route_path)?;
            let (source, sources) = (some_text(v[0].as_ref()), some_text(v[1].as_ref()));
            let scope = some_text(v[2].as_ref()).unwrap_or_default();
            let clear = move || {
                admin::clear_provider_logs(logs, source.as_deref(), sources.as_deref(), &scope)
            };
            sync(Box::new(clear)).await
        }
        ProxyAdmin::Pool => {
            let limit = some_int(query_values(query, &POOL, route_path)?[0].as_ref());
            let service = Arc::clone(&service);
            sync(Box::new(move || admin::get_proxy_pool(&service, &limit))).await
        }
        ProxyAdmin::Scan => {
            let max = some_int(query_values(query, &SCAN, route_path)?[0].as_ref());
            admin::scan_proxy_pool(svc, &max).await
        }
        ProxyAdmin::Remove => {
            let address = query_values(query, &REMOVE, route_path)?;
            let address = some_text(address[0].as_ref()).unwrap_or_default();
            admin::remove_proxy_pool_candidate(svc, &address).await
        }
        ProxyAdmin::Update => {
            let required = BodyParam::Required;
            match body::<ProxyUpdateRequest>(headers, bytes, required, route_path)? {
                Some(body) => admin::update_proxy(svc, &body).await,
                None => return Ok(Outcome::Unhandled("TypeError: no body".into())),
            }
        }
        ProxyAdmin::Check => {
            let optional = BodyParam::Optional;
            let body = body::<ProxyUpdateRequest>(headers, bytes, optional, route_path)?;
            admin::check_proxy(svc, body.as_ref()).await
        }
        ProxyAdmin::Import => {
            let required = BodyParam::Required;
            match body::<ProxyPoolImportRequest>(headers, bytes, required, route_path)? {
                Some(body) => admin::import_proxy_pool(svc, &body, &download(blocking)).await,
                None => return Ok(Outcome::Unhandled("TypeError: no body".into())),
            }
        }
        ProxyAdmin::Use => {
            let required = BodyParam::Required;
            match body::<ProxyPoolUseRequest>(headers, bytes, required, route_path)? {
                Some(body) => admin::use_proxy_pool_candidate(svc, &body.address).await,
                None => return Ok(Outcome::Unhandled("TypeError: no body".into())),
            }
        }
        ProxyAdmin::Add => {
            let required = BodyParam::Required;
            match body::<ProxyPoolCandidateRequest>(headers, bytes, required, route_path)? {
                Some(body) => admin::add_proxy_pool_candidate(svc, &body).await,
                None => return Ok(Outcome::Unhandled("TypeError: no body".into())),
            }
        }
    };
    Ok(written(answer))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_routes_are_found_by_their_endpoint_under_the_prefix() {
        let table = fastapi_compat::table::ROUTES
            .iter()
            .filter(|r| r.path.starts_with("/api/admin/proxy"));
        let mut found = 0;
        for route in table {
            assert!(
                ProxyAdmin::of(route.name, route.path).is_some(),
                "{route:?}"
            );
            assert_eq!(route.class, RouteClass::ProxyAdmin, "{route:?}");
            found += 1;
        }
        assert_eq!(found, 11);
        assert_eq!(ProxyAdmin::of("get_proxy", "/status"), None);
        assert_eq!(ProxyAdmin::of("status", "/api/admin/proxy"), None);
    }

    #[test]
    fn query_values_take_the_last_value_and_refuse_with_the_proxy_422() {
        let values = query_values("limit=1&limit=+7", &POOL, "/api/admin/proxy/pool");
        let Ok(values) = values else {
            panic!("a lax int");
        };
        assert_eq!(some_int(values[0].as_ref()), PyInt::Small(7));
        let refused = query_values("limit=1.5", &POOL, "/api/admin/proxy/pool");
        assert!(matches!(refused, Err(Outcome::Answer(ref a)) if a.status == 422));
        let big = query_values("limit=100000000000000000000", &POOL, "/x");
        let Ok(big) = big else {
            panic!("a big int");
        };
        assert_eq!(admin::bounded(&some_int(big[0].as_ref()), 1, 1000), 1000);
        let missing = query_values("", &REMOVE, "/api/admin/proxy/pool");
        assert!(matches!(missing, Err(Outcome::Answer(ref a)) if a.status == 422));
    }

    /// The answer `body` gives `data` sent as `application/json` to `PUT /api/admin/proxy`:
    /// its status, or 0 where the core does not port the request.
    fn status_of(data: &[u8]) -> u16 {
        let headers = [(b"content-type".to_vec(), b"application/json".to_vec())];
        let route = "/api/admin/proxy";
        match body::<ProxyUpdateRequest>(&headers, data.to_vec(), BodyParam::Required, route) {
            Ok(_) => 200,
            Err(Outcome::Answer(answer)) => {
                if answer.status == 422 {
                    let constant = validation_answer(RouteClass::ProxyAdmin, route, &[]);
                    assert_eq!(Ok(answer.clone()), constant.map_err(|_| ()), "{data:?}");
                }
                answer.status
            }
            Err(Outcome::Unhandled(line)) => panic!("{line}"),
            Err(Outcome::NotPorted) => 0,
        }
    }

    /// `["\ud800", [[...]]]` with `containers` lists in all, and `inner` in the innermost.
    fn nested(head: &[u8], containers: usize, inner: &[u8]) -> Vec<u8> {
        let mut data = b"[".to_vec();
        data.extend_from_slice(head);
        data.extend_from_slice(b", ");
        data.extend(std::iter::repeat_n(b'[', containers - 1));
        data.extend_from_slice(inner);
        data.extend(std::iter::repeat_n(b']', containers));
        data
    }

    /// A lone surrogate anywhere in a body makes pydantic refuse it (every field of the four
    /// models is a strict scalar, and `extra="forbid"`), so the answer is the route class's 422,
    /// unless `json.loads` itself fails first: the 422 of `json_invalid`, or the 400 of a
    /// `RecursionError` at `BODY_JSON_DEPTH`. Measured against the original (R2 review): every
    /// one of these was the not-ported 503 before.
    #[test]
    fn a_lone_surrogate_in_a_body_gets_the_answers_of_the_original() {
        let escape = br#""\ud800""#;
        let raw = b"\"\xed\xa0\x80\"";
        for data in [
            &br#"{"host": "\ud800"}"#[..],
            br#"{"host": "x\uDFFFy"}"#,
            br#"{"\udc00": 1}"#,
            br#""\ud800""#,
            br#"["\ud800"]"#,
            br#"{"host": ["\ud800"]}"#,
            br#"{"host": "\ud83d\ude00\ud83d"}"#,
            br#"{"host": "\ud800"} x"#,
            br#"{"host": "\ud800",}"#,
            br#"["\ud800", NaN]"#,
            b"{\"host\": \"\xed\xa0\x80\"}",
            b"\xef\xbb\xbf{\"host\": \"\\ud800\"}",
            b"{\x00\"\x00h\x00o\x00s\x00t\x00\"\x00:\x00 \x00\"\x00\x00\xd8\"\x00}\x00",
            b"\xff\xfe{\x00\"\x00h\x00\"\x00:\x00\"\x00\x00\xd8\"\x00}\x00",
        ] {
            assert_eq!(status_of(data), 422, "{}", String::from_utf8_lossy(data));
        }
        let depth = fastapi_compat::body::BODY_JSON_DEPTH;
        assert_eq!(status_of(&nested(escape, depth, b"")), 422);
        assert_eq!(status_of(&nested(escape, depth + 1, b"")), 400);
        assert_eq!(status_of(&nested(raw, depth, b"")), 422);
        assert_eq!(status_of(&nested(raw, depth + 1, b"")), 400);
        assert_eq!(status_of(&nested(escape, depth - 1, b"NaN")), 422);
        assert_eq!(status_of(&nested(escape, depth, b"NaN")), 400);
        // Not a surrogate: an escaped backslash before `ud800`, and a valid pair.
        assert_eq!(status_of(br#"{"host": "\\ud800"}"#), 200);
        assert_eq!(status_of(br#"{"host": "\ud83d\ude00"}"#), 200);
        // Bytes json.loads cannot decode stay Starlette's 400.
        assert_eq!(status_of(b"{\"host\": \"\xed\xa0\x80\xff\"}"), 400);
    }

    /// `json.loads` keeps the last value of a repeated key: a lone surrogate in an earlier one
    /// is gone from the value the original validates (R3 review: the original's 200).
    #[test]
    fn a_surrogate_json_loads_drops_is_not_validated() {
        assert_eq!(
            status_of(br#"{"enabled": "\ud800", "enabled": false}"#),
            200
        );
        assert_eq!(
            status_of(b"{\"host\": \"\xed\xa0\x80\", \"host\": \"h\"}"),
            200
        );
        assert_eq!(
            status_of(br#"{"enabled": false, "enabled": "\ud800"}"#),
            422
        );
        assert_eq!(status_of(br#"{"enabled": "\ud800", "enabled": 2}"#), 422);
    }
}
