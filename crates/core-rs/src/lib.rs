//! Route unit `core` of the front door (rust/app): the route `*`, every request no other unit
//! answers. Wired in slice S0 of rust/notes/p5-routes-plan.md, so that the generated routing
//! (`rust/app/src/units/mod.rs`) and `rust-anything app lift` know the core's route.
//!
//! Core mode (ADR-033 D1) does not exist yet: in door mode the glue
//! (`rust/app/src/units/core.rs`) hands every such request to the original. Slice C0 adds the
//! core-mode branch and its safety envelope, slice C1 the application state and the lifespan
//! (`rust/app/src/core.rs` and `src/core/`), dispatched from that glue.

pub mod port;
