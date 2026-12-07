//! Port of the static routes of `app/main.py` (slices 1 and 2 of rust/notes/p3-plan.md).
//!
//! A route unit has no bindings and no recorded unit cases (ADR-028): it is proved by the
//! replay through the front door and by `rust/harness/head_parity.py`, and by the tests in
//! `tests/`, which check every response form against Starlette's (through `starlette-compat`,
//! whose fixtures were written by the real classes) and the Telegram page against the
//! original's own route function (`make_fixtures.py`).

pub mod api;
