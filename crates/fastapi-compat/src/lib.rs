//! The request side of the original's web stack, for the core mode of `rust/app` (routes plan
//! section 4 items 1-3, slice F1): what FastAPI 0.135.2 and Starlette 1.0.0 (CPython 3.13) do
//! with a request before and around the endpoint.
//!
//! * [`router`]: the app's route table in the order Starlette tries it ([`table::ROUTES`],
//!   generated from `app.main.app.routes`), the match with Python `re` semantics (`[^/]+`
//!   parameters, `$` before a final newline), the 405 of the first partial match (its `Allow`
//!   is that route's method only), HEAD as a partial match of a GET route, `redirect_slashes`'
//!   307 with the absolute Location `URL(scope=...)` builds, and the router's 404.
//! * [`query`]: the query string as Starlette reads it (`parse_qsl`, the last value of a
//!   repeated name), pydantic-core 2.41's lax `str` to `int` and `bool`, and FastAPI's
//!   parameter validation: scalar query and path parameters in declaration order, unbounded
//!   ints kept as Python ints (big ints as decimal text), and a query model with
//!   `extra="forbid"` (YASNO's `OutageQuery`).
//! * [`body`]: `BodyLimitMiddleware` (app/request_security.py) as an async reader over any
//!   `http_body::Body` (400, 413 before and while reading, 408 after `BODY_READ_TIMEOUT`, a
//!   disconnect), FastAPI's body parsing (the content-type rule, `json.loads` of the bytes,
//!   `json_invalid` at `["body", <position>]`, the 400 of an undecodable body, an empty or
//!   `null` body as missing or as the default of an optional body), the order of
//!   `BoundedBootstrapRoute` (app/subscription_bootstrap.py:197-218), and the drain of a body a
//!   refusal did not read.
//!
//! The response side (section 4 item 5, slice F3):
//!
//! * [`json`]: `json.dumps` as the C encoder writes it, Starlette's `JSONResponse` (insertion
//!   order, `ensure_ascii=False`, `allow_nan=False`), app/fast_json.py's `json_response`, and
//!   FastAPI's `jsonable_encoder` (`_sa` keys dropped), with the recursion levels measured in
//!   the deployed stack.
//! * [`serialize`]: pydantic's `dump_json` of a route's `dict[str, Any]` (moved from
//!   public-data-rs) and the `response_model` serializer (Python lax validation, then
//!   `dump_json` in the model's field order), and the tail of FastAPI's request handler
//!   (statuses without a body, the injected response's headers).
//! * [`errors`]: `HTTPException` with any detail and merged headers, the three 422 bodies of
//!   the app (main.py's `invalid_request`, `PrivateRoute`, `_ProxyAdminRoute`), main.py's 500
//!   and its log records (logs-rs).
//! * [`cookie`]: `Response.set_cookie` / `delete_cookie` (`http.cookies.SimpleCookie`).
//!
//! Errors are `pydantic_compat::ErrorDetail` (type, loc, msg), the shape the app's three 422
//! handlers read. Every rule is checked against fixtures the installed FastAPI, Starlette and
//! pydantic wrote (`make_fixtures.py`, `make_response_fixtures.py`, `tests/`), and against the
//! recorded 307, 405 and 413 cases of `rust/app-cases`.

#![forbid(unsafe_code)]

pub mod body;
pub mod cookie;
pub mod errors;
pub mod json;
pub mod query;
pub mod router;
pub mod serialize;
pub mod table;

pub use errors::{HttpException, Unhandled};
pub use pydantic_compat::{ErrorDetail, Loc};
pub use router::{Answer, BodyParam, Head, Resolution, Route, RouteClass, Router};
