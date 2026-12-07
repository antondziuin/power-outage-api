//! Port of the admin routes of `app/main.py` (`:297-469`) and of `GET /api/admin/session`
//! (`app/admin.py:602-612`), slice 3 of rust/notes/p3-plan.md.
//!
//! A route unit has no bindings and no recorded unit cases (ADR-028): it is proved by the
//! replay through the front door and by `rust/harness/head_parity.py`, and by the tests in
//! `tests/`, which check the route table against app/main.py's own syntax tree and the answers
//! against what the original's functions send (`make_fixtures.py`).

pub mod api;
