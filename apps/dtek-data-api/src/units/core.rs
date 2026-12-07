//! Glue of the `core` unit (`core-rs`, route `*`): every request no other unit answers, and
//! every method a wired route does not take (rust/notes/p5-routes-plan.md, slice S0; ADR-033).
//!
//! Door mode, today's and the deployed mode: the original answers such a request, exactly as
//! the router's fallback (`original::proxy`) did before the core was wired. It is not a
//! hand-back of a Rust route, so the edge's tally does not count it as one (`edge::to_original`
//! would). The kill switch `RUST_ANYTHING_UNIT_CORE=original` takes the same path in the
//! generated router, before this glue.
//!
//! Core mode (`POWER_RUST_CORE=1`, slice C0): `crate::core::app` marks every request as one of
//! core mode, and the dispatch point below hands it to `crate::core::dispatch`, which never
//! reaches an original. Slice C0 answers everything there with the not-ported 503 (ADR-033
//! D13); slice C1 answers the core's routes there.

use std::collections::HashMap;

use axum::extract::{Request, State};
use axum::response::Response;

use crate::edge;
use crate::original;

/// `route` is `*` and `params` is empty: the core reads the request itself.
pub async fn handle(_route: &str, _params: HashMap<String, String>, req: Request) -> Response {
    // ==== DISPATCH POINT OF CORE MODE (slices C0 and C1) ====================================
    // A request of core mode never goes past this point to an original (ADR-033 D1).
    if let Some(core) = crate::core::of(&req) {
        return crate::core::dispatch(core, req).await;
    }
    // ==========================================================================================

    // Door mode: the router's fallback, as before the core was wired. Every request the router
    // sees passed the edge's guard, which put the original into its extensions.
    let Some(original) = edge::admitted(&req).map(|admitted| admitted.original.clone()) else {
        // Not reached through the guard: a bug of the door (logged, 500).
        return edge::to_original(req).await;
    };
    original::proxy(State(original), req).await
}
