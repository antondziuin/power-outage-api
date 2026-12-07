//! What core mode answers itself (routes plan slice C1): the wired route units and the admin
//! gate of the edge, now from the core's own state, and the core's first route, `GET /health`.
//! Since slice R1 the gate is made over the core's own `admin` and `request_security`
//! (`Gate::with_auth`), and the core answers main.py's other routes ([`super::residue`]) and the
//! login and logout ([`super::login`]); the proxy admin routes (R2), the street sweep admin routes
//! (R3), the address subscription routes (R4, [`super::address_api`]), the Telegram client,
//! admin users and client MQTT routes (R5, [`super::client_api`]) and the service integration,
//! grouped v2 and admin integration routes (R6, [`super::integration_api`]), the Telegram bot
//! and bootstrap routes (R7, [`super::bot_api`]), the MCP admin routes (R8, [`super::mcp`]) and
//! the Kyiv Digital and YASNO routes with their push streams (R9, [`super::kd_yasno`]).
//!
//! The units (static pages, admin pages, public data, admin data, admin address data) and the
//! admin gate are the door's code: core mode runs the edge (`edge::app`) with a context made from
//! the core's settings, `web/` of `POWER_ORIGINAL_ROOT`, the core's clock, the gate over the
//! core's own `AdminAuth` and limiters, and the data routes'
//! read-only connections to the database the core writes. So each of these requests is answered
//! exactly as the door answers it, and whatever the door would hand to the original reaches
//! `crate::core::unproxied` instead (the not-ported 503 of ADR-033 D13).

use std::path::Path;
use std::sync::Arc;

use admin_address_data_rs::port::api::AdminAddressData;
use admin_data_rs::port::api::AdminData;
use axum::extract::Request;
use axum::http::Method;
use axum::response::Response;
use fastapi_compat::RouteClass;
use fastapi_compat::serialize::{DICT_ANY, ResponseModel, endpoint_response};
use indexmap::IndexMap;
use public_data_rs::port::api::{PublicData, Sources};
use py_value::PyValue;
use starlette_compat::RawHeaders;
use static_pages_rs::port::api::IconFiles;

use crate::core::front::Routed;
use crate::edge::{self, Clock, Context, Gate, Tally};
use crate::log::log;

/// The edge's context of core mode, or `None` (with one line on stderr) when `root` is unset or
/// holds no `web/`: the edge then sends every request to `crate::core::unproxied`.
pub fn context(
    settings: &config_rs::port::api::Settings,
    root: Option<&Path>,
    clock: Clock,
    gate: Gate,
) -> Option<Arc<Context>> {
    let Some(root) = root else {
        log!(
            "core: {} (or {}) is not set: no static/edge route is answered",
            edge::WEB_ROOT,
            edge::ORIGINAL_ROOT
        );
        return None;
    };
    let web = root.join("web");
    if !web.is_dir() {
        log!(
            "core: {}={} holds no web/: no static/edge route is answered",
            edge::WEB_ROOT,
            root.display()
        );
        return None;
    }
    // `ICON_FILES`, taken once at import.
    let icons = IconFiles::read(&web.join("icons"));
    let (public_data, admin_data, admin_address_data) = data_routes(settings);
    Some(Arc::new(Context {
        web,
        mcp_host: settings.mcp_host.clone(),
        telegram_bot_username: settings.telegram_bot_username.clone(),
        icons: Some(icons),
        clock,
        gate: Some(gate),
        public_data,
        admin_data,
        admin_address_data,
        tally: Tally::default(),
    }))
}

type DataRoutes = (
    Option<Arc<PublicData>>,
    Option<Arc<AdminData>>,
    Option<Arc<AdminAddressData>>,
);

/// The data routes' states over the core's database, each with its own read-only connection
/// (as in door mode), and the catalogue of the core's settings.
fn data_routes(settings: &config_rs::port::api::Settings) -> DataRoutes {
    let sources = match Sources::load(settings) {
        Ok(sources) => sources,
        Err(problem) => {
            log!("core: the source catalogue cannot be read ({problem}): no data route");
            return (None, None, None);
        }
    };
    let path = Path::new(&settings.db_path);
    let unopened = |problem: String, routes: &str| {
        log!(
            "core: the database {} cannot be opened read-only ({problem}): no {routes} data route",
            path.display()
        );
    };
    let public = PublicData::open(path, sources.clone(), settings.public_cache_ttl)
        .map_err(|problem| unopened(problem, "public"))
        .ok()
        .map(Arc::new);
    let admin = AdminData::open(path, sources.clone())
        .map_err(|problem| unopened(problem, "admin"))
        .ok()
        .map(Arc::new);
    let address = AdminAddressData::open(path, sources)
        .map_err(|problem| unopened(problem, "admin address"))
        .ok()
        .map(Arc::new);
    (public, admin, address)
}

/// A route of the core.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// `GET /health` (app/main.py:577-580).
    Health,
    /// `GET /status`, `POST /poll`, `GET /api/v1/sources`, `GET /openapi.json` (slice R1).
    Residue(super::residue::Residue),
    /// `POST /api/admin/login` (slice R1).
    Login,
    /// `POST /api/admin/logout` (slice R1).
    Logout,
    /// The proxy admin routes under `/api/admin/proxy` (slice R2).
    ProxyAdmin(super::proxy_admin::ProxyAdmin),
    /// The street sweep admin routes under `/api/admin/street-sweep` (slice R3).
    StreetSweep(super::street_sweep::StreetSweep),
    /// The address subscription routes under `/api/v1/address` and `/api/v1/subscriptions`
    /// (slice R4).
    AddressApi(super::address_api::AddressApi),
    /// The Telegram client routes under `/api/client` (with the client MQTT routes) and the admin
    /// users routes under `/api/admin/users` (slice R5).
    ClientApi(super::client_api::ClientApi),
    /// The service integration routes under `/api/integrations/v1` (without the bot and bootstrap
    /// routes), the v2 routes under `/api/integrations/v2` and the admin integration routes under
    /// `/api/admin/integrations` (slice R6).
    IntegrationApi(super::integration_api::IntegrationApi),
    /// The Telegram bot and bootstrap routes under `/api/integrations/v1` (slice R7).
    BotApi(super::bot_api::BotApi),
    /// The MCP admin routes under `/api/admin/mcp` (slice R8).
    McpAdmin(super::mcp::McpAdmin),
    /// The Kyiv Digital routes under `/api/kd` and the YASNO routes under `/api/yasno`, their two
    /// push streams included (slice R9).
    KdYasno(super::kd_yasno::KdYasno),
}

/// The core's route for a request the edge admitted and no unit took: the route the router
/// found (`front::Routed`, since slice E1), else the method and the path Starlette routes
/// (`scope["path"]`). Every other request is not ported.
pub fn route(request: &Request) -> Option<Route> {
    if let Some(Routed(found)) = request.extensions().get::<Routed>() {
        return match (found.method, found.path) {
            ("GET", "/health") => Some(Route::Health),
            ("POST", "/api/admin/login") => Some(Route::Login),
            ("POST", "/api/admin/logout") => Some(Route::Logout),
            _ if found.path.starts_with("/api/admin/proxy") => {
                super::proxy_admin::ProxyAdmin::of(found.name, found.path).map(Route::ProxyAdmin)
            }
            _ if found.path.starts_with("/api/admin/street-sweep") => {
                super::street_sweep::StreetSweep::of(found.name, found.path).map(Route::StreetSweep)
            }
            _ if found.path.starts_with("/api/v1/address/")
                || found.path.starts_with("/api/v1/subscriptions") =>
            {
                super::address_api::AddressApi::of(found.name, found.path).map(Route::AddressApi)
            }
            _ if found.path.starts_with("/api/client/")
                || found.path.starts_with("/api/admin/users") =>
            {
                super::client_api::ClientApi::of(found.name, found.path).map(Route::ClientApi)
            }
            _ if found.path.starts_with("/api/integrations/")
                || found.path.starts_with("/api/admin/integrations") =>
            {
                super::integration_api::IntegrationApi::of(found.name, found.path)
                    .map(Route::IntegrationApi)
                    .or_else(|| {
                        super::bot_api::BotApi::of(found.name, found.path).map(Route::BotApi)
                    })
            }
            _ if found.path.starts_with("/api/admin/mcp") => {
                super::mcp::McpAdmin::of(found.name, found.path).map(Route::McpAdmin)
            }
            _ if found.path.starts_with("/api/kd/") || found.path.starts_with("/api/yasno/") => {
                super::kd_yasno::KdYasno::of(found.name, found.path).map(Route::KdYasno)
            }
            _ => super::residue::Residue::of(found.name)
                .filter(|_| {
                    matches!(
                        found.path,
                        "/status" | "/poll" | "/api/v1/sources" | "/openapi.json"
                    )
                })
                .map(Route::Residue),
        };
    }
    let path = edge::route_path(request)?;
    (request.method() == Method::GET && path == "/health").then_some(Route::Health)
}

/// `health()`: `{"status": "ok", "time": iso(utcnow())}`, written as FastAPI writes the result of
/// a route annotated `-> dict[str, Any]` (pydantic's `dump_json`).
pub async fn health(clock: Clock, request: Request) -> Response {
    let now = jiff::Timestamp::from_nanosecond(i128::from(clock.now_ns()))
        .unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    let mut content = IndexMap::new();
    content.insert("status".to_string(), PyValue::Str("ok".to_string()));
    content.insert("time".to_string(), PyValue::Str(db_rs::port::api::iso(now)));
    let answer = endpoint_response(
        ResponseModel::Model(&DICT_ANY),
        RouteClass::Api,
        200,
        &PyValue::Dict(content),
        &RawHeaders::new(),
    );
    match answer {
        Ok(answer) => {
            let route_path = edge::route_path(&request).unwrap_or_else(|| "/health".to_string());
            edge::answer(request, answer, route_path).await
        }
        Err(_) => crate::core::unproxied(request).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: &str, target: &str) -> Request {
        axum::http::Request::builder()
            .method(method)
            .uri(target)
            .body(axum::body::Body::empty())
            .expect("request")
    }

    #[test]
    fn health_is_the_get_of_the_decoded_path() {
        assert_eq!(route(&request("GET", "/health")), Some(Route::Health));
        assert_eq!(
            route(&request("GET", "/health?probe=-1")),
            Some(Route::Health)
        );
        assert_eq!(route(&request("GET", "/%68ealth")), Some(Route::Health));
        assert_eq!(route(&request("GET", "/health/")), None);
        assert_eq!(route(&request("POST", "/health")), None);
        assert_eq!(route(&request("HEAD", "/health")), None);
        assert_eq!(route(&request("GET", "/status")), None);
    }
}
