//! FastAPI's validation of the routes' query parameters: each parameter in the order the
//! handler declares it, every error collected, then one 422 with the body of the app's own
//! `invalid_request` (`app/main.py:1063-1075`). Values are read as Starlette's `QueryParams`
//! gives them (the last value of a name); ints go through pydantic-core 2.41's lax `str` to
//! `int` and the `ge`/`le` bounds, bools through its lax `str` to `bool`.
//!
//! `Params`, `Absent` and `lax_bool` moved to fastapi-compat (routes plan F1) and are
//! re-exported here.

pub use fastapi_compat::query::{Absent, Params, lax_bool};

/// `MAX_SQL_INT` (`app/db.py:257`): the bound of ids and offsets.
pub const MAX_SQL_INT: i64 = i64::MAX;
