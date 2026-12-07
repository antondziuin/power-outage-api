//! Glue from the front door to `admin-data-rs`: the admin SQLite reads `GET /api/v1/snapshot`,
//! `/snapshots`, `/streets`, `/changes`, `/diff`, `/history/fact` and `/history/{group}`
//! (`app/main.py:695-1060`); slice 5 of rust/notes/p3-plan.md (section 4.4).
//!
//! Every one of these routes has `dependencies=ADMIN` (`require_admin`): it answers only a
//! request the Rust admin gate admitted (`edge::gated`, decision `Admitted`, which includes the
//! read-only API token, as `token_allows` lets it read `/api/v1/*`). Without the gate (its switch
//! `RUST_ANYTHING_UNIT_ADMIN_GATE=original`, or a gate that could not start) the request goes to
//! the original, so the switch never exposes these routes. The route is chosen from the decoded
//! path as Starlette matches it (`/api/v1/history/%66act` is the fact route there), and the
//! answer is computed on a blocking thread from the door's read-only SQLite connection
//! (`edge::Context::admin_data`) with the door's clock (`POWER_TEST_NOW`, ADR-020). Any place
//! where the original would raise hands the request to the original (E4), which answers it as
//! if the door had not looked. `private_send`'s headers, the security headers and `date` are
//! added by the edge.

use std::collections::HashMap;
use std::sync::Arc;

use admin_auth_rs::port::api::Decision;
use axum::extract::Request;
use axum::response::Response;

use crate::edge;

/// `route` is the route as wired (`GET /api/v1/history/{group}`); the answer follows the
/// decoded path, so the parameters are not needed.
pub async fn handle(_route: &str, _params: HashMap<String, String>, req: Request) -> Response {
    let (Some(admitted), Some(gated)) = (edge::admitted(&req).cloned(), edge::gated(&req).cloned())
    else {
        return edge::to_original(req).await;
    };
    let (Some(route_path), Some(data)) =
        (edge::route_path(&req), admitted.context.admin_data.clone())
    else {
        return edge::to_original(req).await;
    };
    if !matches!(gated.decision, Decision::Admitted(_))
        || admin_data_rs::port::api::route(&route_path).is_none()
    {
        return edge::to_original(req).await;
    }
    let path = route_path.clone();
    let raw_query = req.uri().query().unwrap_or_default().to_string();
    let now = admitted.context.clock.now_ns();
    let data = Arc::clone(&data);
    let answer = crate::core::blocking(&req, move || data.answer(&path, &raw_query, now)).await;
    match answer {
        Ok(Ok(response)) => edge::answer(req, response, route_path).await,
        _ => edge::to_original(req).await,
    }
}
