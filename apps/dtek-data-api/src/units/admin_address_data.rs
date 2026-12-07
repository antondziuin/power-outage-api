//! Glue from the front door to `admin-address-data-rs`: `GET /api/admin/address-data/summary`
//! and `GET /api/admin/address-data/streets` (`app/admin_address_api.py:84-114`); slice S1 of
//! rust/notes/p5-routes-plan.md.
//!
//! Both routes are mounted with `dependencies=ADMIN` (`require_admin`): they answer only a
//! request the Rust admin gate admitted (`edge::gated`, decision `Admitted`; the read-only API
//! token is refused by the gate itself). Without the gate (its switch
//! `RUST_ANYTHING_UNIT_ADMIN_GATE=original`, or a gate that could not start) the request goes
//! to the original, so the switch never exposes these routes. The route is chosen from the
//! decoded path as Starlette matches it, and the answer is computed on a blocking thread from
//! read-only address stores over the door's own SQLite connection
//! (`edge::Context::admin_address_data`). Any place where the original would raise, and any
//! stored response the port reads only with the original's own JSON reader, hands the request
//! to the original (E4), which answers it as if the door had not looked. `private_send`'s
//! headers, the security headers and `date` are added by the edge.

use std::collections::HashMap;
use std::sync::Arc;

use admin_auth_rs::port::api::Decision;
use axum::extract::Request;
use axum::response::Response;

use crate::edge;

/// `route` is the route as wired; the answer follows the decoded path, so the parameters are
/// not needed.
pub async fn handle(_route: &str, _params: HashMap<String, String>, req: Request) -> Response {
    let (Some(admitted), Some(gated)) = (edge::admitted(&req).cloned(), edge::gated(&req).cloned())
    else {
        return edge::to_original(req).await;
    };
    let (Some(route_path), Some(data)) = (
        edge::route_path(&req),
        admitted.context.admin_address_data.clone(),
    ) else {
        return edge::to_original(req).await;
    };
    if !matches!(gated.decision, Decision::Admitted(_))
        || admin_address_data_rs::port::api::route(&route_path).is_none()
    {
        return edge::to_original(req).await;
    }
    let path = route_path.clone();
    let raw_query = req.uri().query().unwrap_or_default().to_string();
    let data = Arc::clone(&data);
    let answer = crate::core::blocking(&req, move || data.answer(&path, &raw_query)).await;
    match answer {
        Ok(Ok(response)) => edge::answer(req, response, route_path).await,
        _ => edge::to_original(req).await,
    }
}
