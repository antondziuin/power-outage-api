//! Port of the admin data routes of `app/main.py` (`:695-1060`), slice 5 of
//! rust/notes/p3-plan.md.
//!
//! A route unit has no bindings and no recorded unit cases (ADR-028): it is proved by the
//! replay through the front door, by `rust/harness/head_parity.py` (pair `ADMIN_DATA`) and by
//! the tests in `tests/`, which check the answers against what the original sends for the same
//! data (`make_fixtures.py`).

#![forbid(unsafe_code)]

pub mod api;
