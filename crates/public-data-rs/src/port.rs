//! Port of the public data routes of `app/main.py` (`:705-879`) and of `PublicResponseCache`
//! (`app/request_security.py:214-278`), slice 4 of rust/notes/p3-plan.md.
//!
//! A route unit has no bindings and no recorded unit cases (ADR-028): it is proved by the
//! replay through the front door and by `rust/harness/head_parity.py`, and by the tests in
//! `tests/`, which check the answers against what the original sends for the same data
//! (`make_fixtures.py`).

#![forbid(unsafe_code)]

pub mod api;
