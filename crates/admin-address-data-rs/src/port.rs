//! Port of `app/admin_address_api.py:84-114`, slice S1 of rust/notes/p5-routes-plan.md.
//!
//! A route unit has no bindings and no recorded unit cases (ADR-028): it is proved by the
//! replay through the front door, by `rust/harness/head_parity.py` (pair `ADMIN_ADDRESS_DATA`)
//! and by the tests in `tests/`, which check the answers against what the original sends for
//! the same data (`make_fixtures.py`).

#![forbid(unsafe_code)]

pub mod api;
