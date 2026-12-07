//! Route unit of `app/main.py`, slice 4 of rust/notes/p3-plan.md (ADR-028, ADR-031 D7 and D10):
//! `GET /api/v1/today`, `/api/v1/schedule`, `/api/v1/groups` and `/api/v1/messages`, answered
//! from the door's own read-only SQLite connection, with the original's public response cache.
//! The front door's glue (`rust/app/src/units/public_data.rs`) runs [`port::api::PublicData`]
//! on a blocking thread; the door's edge has already admitted the request through the admin gate
//! and counted it in the public limiter (`rust/app/src/edge/gate.rs`).

pub mod port;
