//! Glue from the front door to `admin-pages-rs`: the admin pages and assets, the API docs pages,
//! the vendored doc assets (`app/main.py:297-469`) and `GET /api/admin/session`
//! (`app/admin.py:602-612`); slice 3 of rust/notes/p3-plan.md.
//!
//! Every one of these routes needs the admin gate's decision (`edge::gated`). Without it (the
//! gate's switch `RUST_ANYTHING_UNIT_ADMIN_GATE=original`, or a gate that could not start) the
//! request goes to the original, so the switch never exposes an admin page. The decision must
//! be what the route itself checks: `_is_admin_page_request` (cookie or password) for a page,
//! `require_admin` (any admin method) for an asset, none for the session route. Files are
//! stat'ed and read on every request, as for the static pages (`static_pages::read`); any I/O
//! error or a file over `edge::MAX_FILE` (`swagger-ui-bundle.js`) goes to the original; core
//! mode, which has no original, reads files up to `core::MAX_FILE`.
//! `private_send`'s headers, the security headers and `date` are added by the edge.

use std::collections::HashMap;

use admin_auth_rs::port::api::{COOKIE_NAME, Decision, Method};
use admin_pages_rs::port::api::{self, Access};
use axum::extract::Request;
use axum::response::Response;
use static_pages_rs::port::api::{Fallback, Page};

use super::static_pages;
use crate::edge;

/// `route` is the route as wired (`GET /vendor/{package}/{name}`), `params` its path
/// parameters, percent-decoded.
pub async fn handle(route: &str, params: HashMap<String, String>, req: Request) -> Response {
    let (Some(admitted), Some(gated)) = (edge::admitted(&req).cloned(), edge::gated(&req).cloned())
    else {
        return edge::to_original(req).await;
    };
    let (Some(route_path), Some(gate), Some(path)) = (
        edge::route_path(&req),
        admitted.context.gate.as_ref(),
        route.strip_prefix("GET "),
    ) else {
        return edge::to_original(req).await;
    };
    let Some(access) = api::access(path) else {
        return edge::to_original(req).await;
    };
    if !allowed(access, &gated.decision) {
        return edge::to_original(req).await;
    }
    let answer = match path {
        "/api/admin/session" => {
            let auth = gate.auth();
            let current = auth.session(gated.head.cookie(COOKIE_NAME).as_deref());
            api::session(current.map(|(expires, _)| expires), auth.configured())
        }
        "/docs" => api::docs_page(false),
        "/redoc" => api::docs_page(true),
        "/vendor/{package}/{name}" => {
            // Starlette's `str` convertor is `[^/]+`: an empty segment (`/vendor//x`), which
            // axum matches, is no match there, and the router's own 404 is the original's.
            let (Some(package), Some(name)) = (params.get("package"), params.get("name")) else {
                return edge::to_original(req).await;
            };
            if package.is_empty() || name.is_empty() {
                return edge::to_original(req).await;
            }
            match api::vendor_page(package, name) {
                Some(page) => return serve(req, page, &admitted, route_path).await,
                None => api::not_found(),
            }
        }
        _ => match api::page(path) {
            Some(page) => return serve(req, page, &admitted, route_path).await,
            None => return edge::to_original(req).await,
        },
    };
    respond(req, answer, route_path).await
}

/// Whether the gate let through what the route wants (`_is_admin_page_request`,
/// `require_admin`, or a public path).
fn allowed(access: Access, decision: &Decision) -> bool {
    match access {
        Access::Public => *decision == Decision::Public,
        Access::Page => matches!(
            decision,
            Decision::Admitted(Method::Cookie | Method::Bearer)
        ),
        Access::Admin => matches!(decision, Decision::Admitted(_)),
    }
}

async fn respond(
    req: Request,
    answer: Result<starlette_compat::Response, Fallback>,
    route_path: String,
) -> Response {
    match answer {
        Ok(response) => edge::answer(req, response, route_path).await,
        Err(_) => edge::to_original(req).await,
    }
}

/// `FileResponse(WEB_DIR / page.file, media_type=...)`.
async fn serve(
    req: Request,
    page: Page,
    admitted: &edge::Admitted,
    route_path: String,
) -> Response {
    let path = admitted.context.web.join(&page.file);
    let limit = crate::core::max_file(&req);
    let Ok(Ok(Some((stat, content)))) =
        crate::core::blocking(&req, move || static_pages::read(path, limit)).await
    else {
        return edge::to_original(req).await;
    };
    static_pages::respond(req, &page, &stat, content, route_path).await
}
