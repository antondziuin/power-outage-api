//! The routes app/main.py declares itself besides `/health` (routes plan slice R1, "main.py
//! residue"): `GET /status` (main.py:582-626), `POST /poll` (629-641), `GET /api/v1/sources`
//! (644-692), the frozen `GET /openapi.json` (ADR-033 D9) and their dependency `get_db`
//! (234-242), over the core's own state: the source service, its pollers and databases.
//!
//! What the answers share with the original's stack: each result is written as FastAPI writes
//! a `dict[str, Any]` (pydantic's `dump_json`), with the headers the endpoint put on its
//! `response` parameter after FastAPI's own; an `HTTPException` is FastAPI's handler's answer; an
//! admitted request gets `private_send`'s headers (`edge::answer`); and an exception the
//! original would not catch is main.py's 500 with its two log records ([`internal`]). The sync
//! endpoints (`status`, `list_sources`) and the sync dependency `get_db` run their SQLite reads
//! on the core's tracked blocking pool, as FastAPI runs them in its thread pool.

use std::sync::Arc;

use admin_auth_rs::port::api::{Decision, public_url};
use axum::extract::Request;
use axum::response::Response;
use db_rs::port::api::Database;
use fastapi_compat::serialize::{DICT_ANY, ResponseModel, endpoint_response};
use fastapi_compat::{HttpException, RouteClass};
use indexmap::IndexMap;
use poller_rs::port::api::{POLL_DISABLED, Poller, poll_failed};
use py_value::{PyInt, PyValue};
use rusqlite::types::Value as SqlValue;
use sources_rs::port::api::Source;
use starlette_compat::RawHeaders;
use starlette_compat::headers::from_latin1;

use super::front::CoreScope;
use super::state::Service;
use crate::edge::{self, Clock};

/// `openapi_schema()`'s body, `JSONResponse(app.openapi()).body`, frozen by
/// rust/harness/openapi_snapshot.py (its `--check` is the CI drift check).
pub static OPENAPI: &[u8] = include_bytes!("openapi.json");

type Dict = IndexMap<String, PyValue>;

/// What a route of this module gives back: Starlette's response, or the exception line of an
/// error the original would not catch (main.py's 500).
type Answer = Result<starlette_compat::Response, String>;

fn text(value: &str) -> PyValue {
    PyValue::Str(value.to_string())
}

fn opt_text(value: Option<&str>) -> PyValue {
    value.map_or(PyValue::Null, text)
}

fn int(value: i64) -> PyValue {
    PyValue::Int(PyInt::Small(value))
}

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> Dict {
    items
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect()
}

/// A column value as Python's `sqlite3` returns it, for `dump_json`: pydantic writes `bytes` as
/// UTF-8 text and raises for bytes that are not (the original never stores a blob here).
fn sql(value: &SqlValue) -> Result<PyValue, String> {
    Ok(match value {
        SqlValue::Null => PyValue::Null,
        SqlValue::Integer(i) => int(*i),
        SqlValue::Real(x) => PyValue::Float(*x),
        SqlValue::Text(t) => text(t),
        SqlValue::Blob(b) => match std::str::from_utf8(b) {
            Ok(t) => text(t),
            Err(_) => return Err("PydanticSerializationError: invalid utf-8 sequence".into()),
        },
    })
}

fn failed(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn py(e: py_value::PyError) -> String {
    format!("{}: {}", e.class, e.message)
}

fn service_error(e: service_rs::port::api::Error) -> String {
    format!("{}: {}", e.class, e.message)
}

/// `utcnow().isoformat(timespec="milliseconds")`.
fn server_time(clock: Clock) -> PyValue {
    let ns = clock.now_ns();
    let at =
        jiff::Timestamp::from_nanosecond(i128::from(ns)).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    let t = at.to_zoned(jiff::tz::TimeZone::UTC).datetime();
    let millis = t.subsec_nanosecond() / 1_000_000;
    PyValue::Str(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{millis:03}+00:00",
        t.year(),
        t.month(),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    ))
}

/// `source.settings_for(service.settings).poll_interval`: the source's own interval (an int
/// stays an int), else the settings' float.
fn interval(source: &Source, service: &Service) -> PyValue {
    match &source.poll_interval {
        Some(own) => own.to_py(),
        None => PyValue::Float(service.settings().poll_interval),
    }
}

/// The poller's fields both routes read: `running`, and its status when there is a poller.
struct Polled {
    running: bool,
    status: Option<poller_rs::port::api::Status>,
}

fn polled(poller: Option<&Arc<Poller>>) -> Polled {
    Polled {
        running: poller.is_some_and(|p| p.running()),
        status: poller.map(|p| p.status()),
    }
}

/// The source's database (`get_db`): the default source for no or an empty `source`, the last
/// `source` of the query otherwise; an unknown one is the 404 `get_db` raises.
fn database(service: &Service, query: &str) -> Result<Arc<Database>, Answer> {
    let pairs = fastapi_compat::query::parse_qsl(query, None).unwrap_or_default();
    let source = fastapi_compat::query::last(&pairs, "source");
    match service.database(source.unwrap_or("")) {
        Ok(db) => Ok(db),
        Err(e) if e.class == "KeyError" => {
            let shown = source.map_or_else(|| "None".to_string(), py_text::repr);
            let detail = format!("Джерело {shown} не знайдено");
            Err(HttpException::text(404, &detail)
                .response()
                .map_err(|e| e.exception_line()))
        }
        Err(e) => Err(Err(service_error(e))),
    }
}

/// A `dict[str, Any]` result as FastAPI writes it, with the endpoint's own headers after.
fn result(content: Dict, injected: &RawHeaders) -> Answer {
    let content = PyValue::Dict(content);
    endpoint_response(
        ResponseModel::Model(&DICT_ANY),
        RouteClass::Api,
        200,
        &content,
        injected,
    )
    .map_err(|e| e.exception_line())
}

/// `status()` (main.py:582-626).
fn status(service: &Service, db: &Database, clock: Clock) -> Answer {
    let latest = db.latest_snapshot().map_err(py)?;
    let source = service.source(&db.source_id).map_err(service_error)?;
    let poller = service.pollers.get(&source.id);
    let Polled { running, status } = polled(poller);
    let state = status.as_ref();
    let polling = dict([
        ("enabled", PyValue::Bool(source.enabled)),
        ("running", PyValue::Bool(running)),
        ("interval_seconds", interval(&source, service)),
        ("source_url", text(&source.url)),
        (
            "fetcher",
            poller.map_or(PyValue::Null, |p| PyValue::Str(p.fetcher().name())),
        ),
        (
            "fallback_enabled",
            PyValue::Bool(poller.is_some_and(|p| p.has_fallback())),
        ),
        (
            "using_fallback",
            PyValue::Bool(state.is_some_and(|s| s.using_fallback)),
        ),
        (
            "last_ok_at",
            opt_text(state.and_then(|s| s.last_ok_at.as_deref())),
        ),
        (
            "last_error",
            opt_text(state.and_then(|s| s.last_error.as_deref())),
        ),
        (
            "next_poll_at",
            opt_text(
                state
                    .filter(|_| running)
                    .and_then(|s| s.next_poll_at.as_deref()),
            ),
        ),
    ]);
    let latest = match latest {
        None => PyValue::Null,
        Some(row) => PyValue::Dict(dict([
            ("id", int(row.id)),
            ("fetched_at", text(&row.fetched_at)),
            ("changed", PyValue::Bool(row.changed != 0)),
            ("source_update", sql(&row.source_update)?),
        ])),
    };
    let stats = db.stats().map_err(py)?;
    let stats = dict([
        ("snapshots", int(stats.snapshots)),
        ("changes", int(stats.changes)),
        ("streets_active", int(stats.streets_active)),
        ("streets_total", int(stats.streets_total)),
        ("last_change_at", opt_text(stats.last_change_at.as_deref())),
    ]);
    let runs = db.recent_runs(10).map_err(py)?.into_iter().map(|r| {
        PyValue::Dict(dict([
            ("id", int(r.id)),
            ("started_at", text(&r.started_at)),
            ("finished_at", opt_text(r.finished_at.as_deref())),
            ("duration_ms", r.duration_ms.map_or(PyValue::Null, int)),
            ("ok", PyValue::Bool(r.ok != 0)),
            ("error", opt_text(r.error.as_deref())),
            ("snapshot_id", r.snapshot_id.map_or(PyValue::Null, int)),
        ]))
    });
    let content = dict([
        ("server_time", server_time(clock)),
        ("source", PyValue::Dict(source.public())),
        ("polling", PyValue::Dict(polling)),
        ("proxy", service.proxy_status().map_err(service_error)?),
        ("latest_snapshot", latest),
        ("stats", PyValue::Dict(stats)),
        ("recent_runs", PyValue::List(runs.collect())),
    ]);
    result(content, &RawHeaders::new())
}

/// One item of `list_sources()`, the admin's fields added when `private`.
fn source_item(service: &Service, source: &Source, private: bool) -> Result<Dict, String> {
    let poller = service.pollers.get(&source.id);
    let Polled { running, status } = polled(poller);
    let state = status.as_ref();
    let database = service.database(&source.id).map_err(service_error)?;
    let latest = database.latest_snapshot_info().map_err(py)?;
    let last_ok_at = match state
        .and_then(|s| s.last_ok_at.clone())
        .filter(|t| !t.is_empty())
    {
        Some(at) => Some(at),
        None => database.last_ok_poll_at().map_err(py)?,
    };
    let latest = match latest {
        None => PyValue::Null,
        Some(info) => PyValue::Dict(dict([
            ("id", int(info.id)),
            ("fetched_at", text(&info.fetched_at)),
            ("source_update", sql(&info.source_update)?),
        ])),
    };
    let last_error = state.and_then(|s| s.last_error.as_deref());
    let mut item = dict([
        ("id", text(&source.id)),
        ("name", text(&source.name)),
        ("provider", text(&source.provider)),
        ("region", text(&source.region)),
        ("url", text(&public_url(&source.url)?)),
        ("enabled", PyValue::Bool(source.enabled)),
        ("has_data", PyValue::Bool(!matches!(latest, PyValue::Null))),
        ("running", PyValue::Bool(running)),
        ("last_ok_at", opt_text(last_ok_at.as_deref())),
        (
            "next_poll_at",
            opt_text(
                state
                    .filter(|_| running)
                    .and_then(|s| s.next_poll_at.as_deref()),
            ),
        ),
        ("interval_seconds", interval(source, service)),
        (
            "has_error",
            PyValue::Bool(last_error.is_some_and(|e| !e.is_empty())),
        ),
        (
            "using_fallback",
            PyValue::Bool(state.is_some_and(|s| s.using_fallback)),
        ),
        ("latest_snapshot", latest),
    ]);
    if private {
        // `{**item, **source.public(), "last_error": ...}`: a key already there keeps its place.
        item.extend(source.public());
        item.insert("last_error".to_string(), opt_text(last_error));
    }
    Ok(item)
}

/// `list_sources()` (main.py:644-692): every source, the admin's view when the gate admitted
/// an admin (`request.state.admin`).
fn sources(service: &Service, private: bool, clock: Clock) -> Answer {
    let catalogue = service.parent.sources();
    let items = catalogue
        .values()
        .map(|source| source_item(service, source, private).map(PyValue::Dict))
        .collect::<Result<Vec<_>, _>>()?;
    let content = dict([
        ("server_time", server_time(clock)),
        ("default_source", text(service.default_source())),
        ("count", int(i64::try_from(items.len()).unwrap_or(i64::MAX))),
        ("sources", PyValue::List(items)),
    ]);
    let mut injected = RawHeaders::new();
    let cache = if private {
        "private, no-store"
    } else {
        "no-store"
    };
    injected.set("Cache-Control", cache);
    injected.set("Vary", "Cookie, Authorization");
    result(content, &injected)
}

/// A route of this module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Residue {
    Status,
    Poll,
    Sources,
    OpenApi,
}

impl Residue {
    /// The route of the original's table (`fastapi_compat::table::ROUTES`) by its endpoint.
    pub fn of(name: &str) -> Option<Residue> {
        Some(match name {
            "status" => Residue::Status,
            "force_poll" => Residue::Poll,
            "list_sources" => Residue::Sources,
            "openapi_schema" => Residue::OpenApi,
            _ => return None,
        })
    }
}

/// The answer of `route` to an admitted, routed request of core mode.
pub async fn answer(
    route: Residue,
    service: Arc<Service>,
    clock: Clock,
    request: Request,
) -> Response {
    let route_path = edge::route_path(&request).unwrap_or_default();
    let answered = match route {
        Residue::OpenApi => starlette_compat::response::response(
            200,
            OPENAPI.to_vec(),
            &[],
            Some("application/json"),
        )
        .map_err(failed),
        Residue::Sources => {
            let private = edge::gated(&request)
                .is_some_and(|gated| matches!(gated.decision, Decision::Optional(Some(_))));
            let work = move || sources(&service, private, clock);
            crate::core::blocking(&request, work)
                .await
                .unwrap_or_else(|e| Err(failed(e)))
        }
        Residue::Status => {
            let query = query(&request);
            let work = move || match database(&service, &query) {
                Ok(db) => status(&service, &db, clock),
                Err(answer) => answer,
            };
            crate::core::blocking(&request, work)
                .await
                .unwrap_or_else(|e| Err(failed(e)))
        }
        Residue::Poll => poll(&service, &query(&request)).await,
    };
    match answered {
        Ok(response) => edge::answer(request, response, route_path).await,
        Err(exception) => internal(request, &route_path, &exception),
    }
}

/// `scope["query_string"]` as Starlette's `QueryParams` decodes it (latin-1).
fn query(request: &Request) -> String {
    request
        .extensions()
        .get::<CoreScope>()
        .map(|scope| from_latin1(&scope.query))
        .unwrap_or_default()
}

/// `force_poll()` (main.py:629-641): the source's poller polls now; 409 without a poller, 502
/// when the poll failed.
async fn poll(service: &Service, query: &str) -> Answer {
    let db = match database(service, query) {
        Ok(db) => db,
        Err(answer) => return answer,
    };
    let Some(poller) = service.pollers.get(&db.source_id).cloned() else {
        return HttpException::text(409, POLL_DISABLED)
            .response()
            .map_err(|e| e.exception_line());
    };
    match poller.poll_once().await {
        Ok(polled) => {
            let Ok(content) = polled.to_py().into_dict() else {
                return Err("TypeError: the poll result is not a dict".into());
            };
            result(content, &RawHeaders::new())
        }
        Err(error) => HttpException::text(502, &poll_failed(&error))
            .response()
            .map_err(|e| e.exception_line()),
    }
}

/// main.py's `unhandled` (the 500 of `ServerErrorMiddleware`, which carries the security
/// headers itself and no `private_send`), after its `log.exception("Необроблена помилка на
/// %s", path)` and uvicorn's `Exception in ASGI application`, each with the exception line.
pub fn internal(request: Request, route_path: &str, exception: &str) -> Response {
    for log in fastapi_compat::errors::unhandled_logs(Some(route_path)) {
        super::logging::exception(log.name, &log.message, exception);
    }
    let response = fastapi_compat::errors::unhandled(route_path)
        .ok()
        .and_then(|answer| edge::marked(answer, route_path.to_string()));
    drop(request);
    response.unwrap_or_else(|| {
        let mut response = Response::new(axum::body::Body::from("core: internal error\n"));
        *response.status_mut() = axum::http::StatusCode::INTERNAL_SERVER_ERROR;
        response
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sources_rs::port::api::Interval;

    #[test]
    fn server_time_has_milliseconds_cut_not_rounded() {
        let clock =
            Clock::from_test_now(Some("2026-11-20T10:00:00.999999+02:00")).expect("a clock");
        assert_eq!(
            server_time(clock),
            PyValue::Str("2026-11-20T08:00:00.999+00:00".into())
        );
    }

    #[test]
    fn the_frozen_openapi_is_valid_json() {
        assert_eq!(OPENAPI.len(), 154_347);
        let parsed: serde_json::Value =
            serde_json::from_slice(OPENAPI).expect("embedded openapi.json is valid JSON");
        assert!(parsed.get("openapi").and_then(|v| v.as_str()).is_some());
        assert!(parsed.get("paths").and_then(|v| v.as_object()).is_some());
    }

    #[test]
    fn an_int_interval_stays_an_int() {
        assert_eq!(Interval::Int(PyInt::Small(300)).to_py(), int(300));
    }

    #[test]
    fn the_routes_are_found_by_their_endpoint() {
        assert_eq!(Residue::of("status"), Some(Residue::Status));
        assert_eq!(Residue::of("force_poll"), Some(Residue::Poll));
        assert_eq!(Residue::of("list_sources"), Some(Residue::Sources));
        assert_eq!(Residue::of("openapi_schema"), Some(Residue::OpenApi));
        assert_eq!(Residue::of("health"), None);
    }
}
