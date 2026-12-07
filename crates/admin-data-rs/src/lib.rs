//! Route unit of `app/main.py`, slice 5 of rust/notes/p3-plan.md (section 4.4, ADR-028,
//! ADR-031): the admin SQLite reads `GET /api/v1/snapshot`, `/api/v1/snapshots`,
//! `/api/v1/streets`, `/api/v1/changes`, `/api/v1/diff`, `/api/v1/history/fact` and
//! `/api/v1/history/{group}`, answered from the door's own read-only SQLite connection. The
//! front door's glue (`rust/app/src/units/admin_data.rs`) runs [`port::api::AdminData`] on a
//! blocking thread, only for a request the door's admin gate admitted
//! (`rust/app/src/edge/gate.rs`, `require_admin`).

pub mod port;
