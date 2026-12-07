//! Runtime pieces of rust/app's core mode (rust/notes/p5-routes-plan.md section 4 item 6,
//! slice F4; ADR-033). A support crate: no unit of the original, proved by `cargo test` against
//! fixtures that `make_fixtures.py` writes from FastAPI 0.135.2, Starlette 1.0.0 and CPython
//! 3.13 under the harness's hermetic environment, and against the recorded corpus.
//!
//! - [`gzip`]: `accepts_gzip` and `IntegrationCompression` of app/integration_api.py:32-106 as
//!   a tower layer (level 5, `mtime=0`, 8192 bytes, `Vary`), on stock zlib (ADR-033 D2).
//! - [`sse`]: the SSE loop of the KD and YASNO streams (kd_api.py:198-230,
//!   yasno_api.py:240-264): lazy subscribe, a queue of 50, the keepalive timer, the
//!   `still_valid` check after each wait, and the cancel at the end of the drain.
//! - [`disconnect`]: `telegram_changes_rs::port::api::Disconnect` over a hyper connection.
//! - [`blocking`]: `spawn_blocking` with every task tracked for the clean stop (plan 3.8).
//! - [`private`]: the headers `PrivateRoute` (app/client_api.py:28-43) puts on a route's
//!   answers, as functions and as a tower layer.
//! - [`order`]: the middleware order of app/main.py:197-212 (plan section 4 item 7).
//!
//! # Layer order
//!
//! Starlette's `add_middleware` puts each middleware outside the ones added before it, so
//! app/main.py's last call is the outermost. Outermost first, the original's stack is:
//!
//! | # | Layer | Original |
//! |---|---|---|
//! | 0 | `ServerErrorMiddleware` (Starlette): the 500 handler of main.py:1078-1083 | Starlette |
//! | 1 | `SecurityHeaders` | app/security_headers.py |
//! | 2 | `McpGateway` | app/mcp_server.py |
//! | 3 | `RequestSecurity` | app/request_security.py |
//! | 4 | `AdminGate` | app/admin.py |
//! | 5 | `BodyLimitMiddleware` | app/request_security.py |
//! | 6 | `PublicResponseCache` | app/request_security.py |
//! | 7 | `IntegrationCompression` ([`gzip::IntegrationCompressionLayer`]) | app/integration_api.py |
//! | 8 | `ExceptionMiddleware` (Starlette): `HTTPException` and the 422 handlers | Starlette |
//! | 9 | the router; `PrivateRoute` ([`private`]) wraps single routes inside it | FastAPI |
//!
//! [`order::LAYERS`] holds rows 1-7, checked against `app.user_middleware` by the fixtures.
//! What follows from the order:
//!
//! - The gzip layer sees the `HTTPException` and 422 answers (row 8 is inside it), but not the
//!   500 of row 0, the gate's refusals, the body limit's 413, the public cache's hits or the
//!   MCP host's answers, which are made outside it.
//! - In tower, `ServiceBuilder::new().layer(a).layer(b)` makes `a` the outer layer, and
//!   `Router::layer` calls wrap what was there before, so the last call is the outermost, as
//!   in Starlette. Core mode builds rows 1-7 in the table's order with `ServiceBuilder`, or
//!   calls `Router::layer` from row 7 up to row 1.

#![forbid(unsafe_code)]

pub mod blocking;
pub mod disconnect;
pub mod gzip;
pub mod order;
pub mod private;
pub mod sse;

/// The error type of the bodies this crate builds.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
