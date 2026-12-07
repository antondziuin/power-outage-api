//! Route unit of `app/main.py` and `app/admin.py`, slice 3 of rust/notes/p3-plan.md (ADR-028,
//! ADR-031): the admin pages and their assets, the API documentation pages and the vendored
//! documentation assets, and `GET /api/admin/session`. The front door's glue
//! (`rust/app/src/units/admin_pages.rs`) does the I/O and calls [`port::api`]; the door's edge
//! has already admitted the request through the admin gate (`rust/app/src/edge/gate.rs`).

pub mod port;
