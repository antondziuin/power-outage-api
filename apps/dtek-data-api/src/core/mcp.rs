//! The MCP endpoint and the MCP admin routes in core mode (routes plan slice R8), over the state's
//! `McpStore`, the readers of the core's three databases and the gateway's own limiter.
//!
//! * [`gateway`]: `POST /mcp` (any method) on the dedicated MCP host, which `core::front` takes in
//!   front of every other middleware, as `McpGateway` stands outside them in app/main.py. It runs
//!   `_handle` as mcp-gateway-rs ports it: [`Gateway::admit`] on the tracked blocking pool (the
//!   Origin check, the limiter, the switch, the bearer token, the signed assistant context, the
//!   method and the transport fields), then the body as `request.stream()` gives it (uvicorn's
//!   `100 Continue` where hyper writes none, at most 64 KiB: past it the 413 goes out and the rest
//!   is read after it), then [`Gateway::message`] on the pool. Neither `BodyLimitMiddleware` nor
//!   the admin gate sees these requests. A body that keeps a lone surrogate is read again with
//!   marks (`core::surrogate`), and an answer whose text keeps one is `JSONResponse`'s
//!   `UnicodeEncodeError`, main.py's 500; tool arguments that keep one are not ported.
//! * [`admin`]: the six routes of `create_mcp_admin_router` (`PrivateRoute`, behind the admin gate):
//!   the body first (FastAPI's 400 or `PrivateRoute`'s 422), then `require_mcp_admin` with the
//!   gate's method, then the body model, then the `def` endpoint on the pool.

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::response::Response;
use core_runtime::private::Outcome as Private;
use fastapi_compat::RouteClass;
use fastapi_compat::errors::{HttpException, exception_answer};
use fastapi_compat::serialize::{ResponseModel, endpoint_response};
use mcp_gateway_rs::port::api::admin::{self as mcp_admin, Refusal};
use mcp_gateway_rs::port::api::{
    Admitted, Env, Gateway, Head, MAX_BODY_BYTES, Message, Reply, has_constant, parse, render,
};
use mcp_store_rs::port::api::McpStore;
use py_value::PyValue;
use request_models::ErrorDetail;
use request_models::mcp_auth::{McpAccountCreate, McpAccountUpdate, McpSettingsUpdate};
use sources_rs::port::api::Source;
use starlette_compat::RawHeaders;

use super::front::{self, Capped};
use super::integration_api::{Outcome, Read, body_input, invalid, private, read, validated};
use super::residue::internal;
use super::surrogate::{self, Marks, Reread};
use crate::edge;

/// `route_path(scope)` of the MCP endpoint.
const MCP_PATH: &str = "/mcp";

/// What `_handle` reaches of the core's state, moved into the blocking jobs.
#[derive(Clone)]
struct Ctx {
    store: Arc<McpStore>,
    gateway: Arc<Gateway>,
    host: String,
    databases: Vec<(String, PathBuf)>,
    sources: Vec<Source>,
    clock: edge::Clock,
}

impl Ctx {
    fn env(&self) -> Env<'_> {
        let ns = self.clock.now_ns();
        Env {
            store: &self.store,
            host: &self.host,
            databases: self.databases.clone(),
            sources: Some(self.sources.clone()),
            now: ns as f64 / 1e9,
            today: jiff::Timestamp::from_nanosecond(i128::from(ns))
                .unwrap_or(jiff::Timestamp::UNIX_EPOCH),
            monotonic: None,
        }
    }
}

/// `McpGateway._handle` for `/mcp` on the dedicated host.
pub async fn gateway(core: Arc<super::Core>, request: Request) -> Response {
    let Some(state) = core.state.as_ref() else {
        return super::not_ported(&core, request).await;
    };
    let settings = &state.module.settings;
    let ctx = Ctx {
        store: Arc::clone(&state.lifespan.mcp_store),
        gateway: Arc::clone(&state.module.mcp_gateway),
        host: settings.mcp_host.clone(),
        // `get_mcp_reader()`: `McpReader({"power": db.path, "kd": ..., "yasno": ...})`.
        databases: vec![
            ("power".into(), PathBuf::from(&settings.db_path)),
            ("kd".into(), PathBuf::from(&settings.kd_db_path)),
            ("yasno".into(), PathBuf::from(&settings.yasno_db_path)),
        ],
        sources: state
            .module
            .service
            .addresses
            .parent
            .sources()
            .into_values()
            .collect(),
        clock: core.clock,
    };
    let (parts, body) = request.into_parts();
    let headers: Vec<(Vec<u8>, Vec<u8>)> = parts
        .headers
        .iter()
        .map(|(name, value)| (name.as_str().as_bytes().to_vec(), value.as_bytes().to_vec()))
        .collect();
    let (client, _) = edge::forwarded_for_peer(&parts.headers, edge::peer_ip(&parts.extensions));
    let method = parts.method.as_str().to_string();
    let (c, h) = (ctx.clone(), headers.clone());
    let admitted = core
        .blocking
        .run(move || {
            let head = Head {
                method: &method,
                headers: &h,
                client: Some(&client),
            };
            c.gateway.admit(&c.env(), &head)
        })
        .await
        .unwrap_or_else(|e| Err(Reply::Unhandled(format!("RuntimeError: {e}"))));
    let admitted = match admitted {
        Ok(admitted) => admitted,
        Err(reply) => {
            // Answered before a byte of the body was read: the rest is read after the answer.
            let (method, fields) = (parts.method.clone(), parts.headers.clone());
            let request = Request::from_parts(parts, Body::empty());
            let response = answer(&core, request, reply, None).await;
            return front::read_after(response, &method, &fields, body, front::DRAIN_LIMIT);
        }
    };
    let date = core.clock.date().ok();
    let read = front::read_capped(&parts, body, MAX_BODY_BYTES, date.as_deref()).await;
    let request = Request::from_parts(parts, Body::empty());
    let bytes = match read {
        Capped::Body(bytes) => bytes,
        Capped::TooLarge(rest) => {
            let reply = ctx.gateway.respond(
                &ctx.env(),
                &admitted,
                mcp_gateway_rs::port::api::Body::TooLarge,
            );
            let response = answer(&core, request, reply, None).await;
            return front::after_started(response, rest);
        }
        Capped::Timeout => {
            let response = request_security_rs::port::api::BodyRefusal::Timeout.response();
            return match edge::marked(response, MCP_PATH.to_string()) {
                Some(response) => response,
                None => internal(
                    request,
                    MCP_PATH,
                    "RuntimeError: the answer cannot be written",
                ),
            };
        }
        Capped::Gone(response) => return response,
    };
    respond(&core, ctx, admitted, request, bytes).await
}

/// The parsed body and the rest of `_handle`, on the tracked pool.
async fn respond(
    core: &Arc<super::Core>,
    ctx: Ctx,
    admitted: Admitted,
    request: Request,
    bytes: Vec<u8>,
) -> Response {
    let (message, marks) = match parse(&bytes) {
        Some(message) => (message, None),
        None if has_constant(&bytes) => (Message::Invalid, None),
        None => match surrogate::reread(&bytes) {
            Reread::Undecodable | Reread::Invalid(_) => (Message::Invalid, None),
            Reread::Value(value) => (Message::Value(value), None),
            Reread::Parses => match surrogate::kept(&bytes) {
                Some((value, marks)) => {
                    let test = marks.clone();
                    let marked = Box::new(move |text: &str| test.in_text(text));
                    (Message::Kept(value, marked), Some(marks))
                }
                None => return super::not_ported(core, request).await,
            },
            Reread::NotPorted => return super::not_ported(core, request).await,
        },
    };
    let reply = core
        .blocking
        .run(move || ctx.gateway.message(&ctx.env(), &admitted, message))
        .await
        .unwrap_or_else(|e| Reply::Unhandled(format!("RuntimeError: {e}")));
    answer(core, request, reply, marks.as_ref()).await
}

/// `reply` as the original writes it: marked for the edge's finish (`SecurityHeaders`), main.py's
/// 500 for an exception (a body `JSONResponse` cannot encode included), not ported where the
/// port stops.
async fn answer(
    core: &Arc<super::Core>,
    request: Request,
    reply: Reply,
    marks: Option<&Marks>,
) -> Response {
    if reply == Reply::NotPorted {
        return super::not_ported(core, request).await;
    }
    match render(&reply) {
        Ok(response) => {
            let text = String::from_utf8_lossy(&response.body);
            if let Some(error) = marks.and_then(|marks| marks.encode_error(&text)) {
                return internal(request, MCP_PATH, &format!("UnicodeEncodeError: {error}"));
            }
            match edge::marked(response, MCP_PATH.to_string()) {
                Some(response) => response,
                None => internal(
                    request,
                    MCP_PATH,
                    "RuntimeError: the answer cannot be written",
                ),
            }
        }
        Err(line) => internal(request, MCP_PATH, &line),
    }
}

/// A route of `create_mcp_admin_router`, by its route in the original's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpAdmin {
    Status,
    Settings,
    Create,
    Update,
    Rotate,
    Delete,
}

impl McpAdmin {
    /// The route of `fastapi_compat::table::ROUTES` by its endpoint and path template.
    pub fn of(name: &str, path: &str) -> Option<McpAdmin> {
        Some(match (name, path) {
            ("status", "/api/admin/mcp") => McpAdmin::Status,
            ("settings", "/api/admin/mcp") => McpAdmin::Settings,
            ("create", "/api/admin/mcp/accounts") => McpAdmin::Create,
            ("update", "/api/admin/mcp/accounts/{account_id}") => McpAdmin::Update,
            ("rotate", "/api/admin/mcp/accounts/{account_id}/token") => McpAdmin::Rotate,
            ("delete", "/api/admin/mcp/accounts/{account_id}") => McpAdmin::Delete,
            _ => return None,
        })
    }

    fn body(self) -> bool {
        matches!(
            self,
            McpAdmin::Settings | McpAdmin::Create | McpAdmin::Update
        )
    }

    fn method(self) -> &'static str {
        match self {
            McpAdmin::Status => "GET",
            McpAdmin::Settings | McpAdmin::Update => "PATCH",
            McpAdmin::Create | McpAdmin::Rotate => "POST",
            McpAdmin::Delete => "DELETE",
        }
    }
}

/// A validated body of an admin route.
enum AdminBody {
    None,
    Settings(McpSettingsUpdate),
    Create(McpAccountCreate),
    Update(McpAccountUpdate),
}

fn admin_body(route: McpAdmin, read: Option<Read>, errors: &mut Vec<ErrorDetail>) -> AdminBody {
    let Some(read) = read else {
        return AdminBody::None;
    };
    let value = match read {
        Read::Payload(payload) => body_input(payload, errors),
        // Every `str` of these models has a length constraint or a `Literal`, and every model
        // forbids extra keys: a kept lone surrogate is a validation error wherever it is.
        Read::Kept(..) => {
            errors.push(super::integration_api::refusal());
            None
        }
    };
    let Some(value) = value else {
        return AdminBody::None;
    };
    let parsed = match route {
        McpAdmin::Settings => validated(&value, errors).map(AdminBody::Settings),
        McpAdmin::Create => validated(&value, errors).map(AdminBody::Create),
        _ => validated(&value, errors).map(AdminBody::Update),
    };
    parsed.unwrap_or(AdminBody::None)
}

/// The answer of an admin route to an admitted, routed request whose body `front::route` has
/// let through `BodyLimitMiddleware`.
pub async fn admin(route: McpAdmin, core: Arc<super::Core>, request: Request) -> Response {
    let route_path = edge::route_path(&request).unwrap_or_default();
    let method = match edge::gated(&request).map(|gated| &gated.decision) {
        Some(admin_auth_rs::port::api::Decision::Admitted(method)) => method.as_str(),
        _ => "",
    };
    let Some(state) = core.state.as_ref() else {
        return crate::core::unproxied(request).await;
    };
    let store = Arc::clone(&state.lifespan.mcp_store);
    let path = request
        .extensions()
        .get::<front::CoreScope>()
        .map(|s| s.path.clone())
        .unwrap_or_default();
    let (parts, received) = request.into_parts();
    let bytes = match axum::body::to_bytes(received, usize::MAX).await {
        Ok(bytes) => bytes.to_vec(),
        Err(e) => {
            let request = Request::from_parts(parts, Body::empty());
            return internal(request, &route_path, &format!("OSError: {e}"));
        }
    };
    let headers: Vec<(Vec<u8>, Vec<u8>)> = parts
        .headers
        .iter()
        .map(|(name, value)| (name.as_str().as_bytes().to_vec(), value.as_bytes().to_vec()))
        .collect();
    let request = Request::from_parts(parts, Body::empty());
    let params = match fastapi_compat::Router::app().resolve(route.method(), &path) {
        fastapi_compat::Resolution::Found { params, .. } => params,
        _ => return crate::core::unproxied(request).await,
    };
    let account_id = params
        .iter()
        .find(|(name, _)| *name == "account_id")
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    let outcome = admin_outcome(route, &core, store, method, &headers, bytes, account_id).await;
    match outcome {
        Outcome::Answer(response) => edge::answer(request, response, route_path).await,
        Outcome::Unhandled(line) => internal(request, &route_path, &line),
        Outcome::NotPorted => crate::core::unproxied(request).await,
    }
}

/// The body, `require_mcp_admin`, the body model, then the endpoint.
async fn admin_outcome(
    route: McpAdmin,
    core: &Arc<super::Core>,
    store: Arc<McpStore>,
    method: &str,
    headers: &[(Vec<u8>, Vec<u8>)],
    bytes: Vec<u8>,
    account_id: String,
) -> Outcome {
    // `request.json()` comes before the dependencies.
    let read = match route.body() {
        false => None,
        true => match read(headers, bytes) {
            Ok(read) => Some(read),
            Err(outcome) => return outcome,
        },
    };
    if let Err(refusal) = mcp_admin::require(method) {
        return refused(refusal);
    }
    let mut errors = Vec::new();
    let body = admin_body(route, read, &mut errors);
    if !errors.is_empty() {
        return invalid();
    }
    let ran = core
        .blocking
        .run(move || match (route, body) {
            (McpAdmin::Status, _) => mcp_admin::status(&store),
            (McpAdmin::Settings, AdminBody::Settings(body)) => mcp_admin::settings(&store, &body),
            (McpAdmin::Create, AdminBody::Create(body)) => mcp_admin::create(&store, &body),
            (McpAdmin::Update, AdminBody::Update(body)) => {
                mcp_admin::update(&store, &account_id, &body)
            }
            (McpAdmin::Rotate, _) => mcp_admin::rotate(&store, &account_id),
            (McpAdmin::Delete, _) => mcp_admin::delete(&store, &account_id),
            _ => Err(Refusal::Unhandled("RuntimeError: no body".into())),
        })
        .await;
    match ran.unwrap_or_else(|e| Err(Refusal::Unhandled(format!("RuntimeError: {e}")))) {
        Ok((status, content)) => written(status, &content),
        Err(refusal) => refused(refusal),
    }
}

fn refused(refusal: Refusal) -> Outcome {
    match refusal {
        Refusal::Http { status, detail } => {
            let exception = HttpException {
                status,
                detail: PyValue::Str(detail),
                headers: Vec::new(),
            };
            match exception_answer(RouteClass::Private, exception) {
                Ok(answer) => Outcome::Answer(answer),
                Err(e) => Outcome::Unhandled(e.exception_line()),
            }
        }
        Refusal::Unhandled(line) => Outcome::Unhandled(line),
    }
}

/// The endpoint's value as FastAPI writes a route without a response model.
fn written(status: u16, content: &PyValue) -> Outcome {
    let response = endpoint_response(
        ResponseModel::None,
        RouteClass::Private,
        status,
        content,
        &RawHeaders::new(),
    );
    match response {
        Ok(response) => private(Private::Answer(response)),
        Err(e) => Outcome::Unhandled(e.exception_line()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mcp_admin_route_of_the_table_is_known() {
        let routes: Vec<_> = fastapi_compat::table::ROUTES
            .iter()
            .filter(|route| route.path.starts_with("/api/admin/mcp"))
            .collect();
        assert_eq!(routes.len(), 6);
        for route in routes {
            let found = McpAdmin::of(route.name, route.path).expect(route.name);
            assert_eq!(found.method(), route.method, "{}", route.name);
            assert_eq!(found.body(), route.body != fastapi_compat::BodyParam::None);
        }
        assert_eq!(McpAdmin::of("status", "/api/admin/mcp/accounts"), None);
    }
}
