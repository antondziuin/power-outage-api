//! The Rust port of the rate limiter and the body limit checks of `request_security.py`
//! (P3 slice 3, rust/notes/p3-plan.md 4.2; decisions D4, D6, D10 of ADR-031).
//!
//! The Rust API is [`api`]: `PublicRateLimiter` over a clock seam, the two limiters of
//! `RequestSecurityState` and the choice `RequestSecurity` makes, and `BodyLimitMiddleware`'s
//! `Content-Length` check and byte count. Every export of the original is a class (ASGI
//! middleware, a limiter built with a clock callable, the response cache of slice 4), so all of
//! them stay in Python (`rust-anything.json`); the one binding is the harness export
//! [`script`], which drives the API as its Python twin `record-env/request_security_twin.py`
//! drives the original.

#![forbid(unsafe_code)]

pub mod api;

// The harness driver is test scaffolding, like tests/: it lives outside src/ so that src/ holds
// only the port (rust/notes/unit-playbook.md, section 5).
#[path = "../harness/script.rs"]
mod script;

/// Harness export: runs the steps of `record-env/request_security_twin.py` against [`api`].
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    script::run(steps)
}
