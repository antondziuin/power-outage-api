//! The Rust port of the admin auth of `admin.py` (P3 slice 3, rust/notes/p3-plan.md 4.2).
//!
//! The Rust API is [`api`]: the session store as Python writes it, `AdminAuth` (sessions, the
//! Bearer check, the lockout with its 10000-key overflow), the request helpers and the
//! `AdminGate` decision with its responses, for the door's edge gate. Almost every export of
//! the original takes a Starlette `Request`, an ASGI scope, a `Settings` object or a class
//! instance, so it stays in Python (`rust-anything.json`); the bridged functions are
//! `token_allows`, `public_url` and the harness export [`script`], which drives the API through
//! a list of steps as its Python twin `record-env/admin_twin.py` drives the original.

#![forbid(unsafe_code)]

pub mod api;
pub mod cookies;

// The harness driver is test scaffolding, like tests/: it lives outside src/ so that src/ holds
// only the port (rust/notes/unit-playbook.md, section 5).
#[path = "../harness/script.rs"]
mod script;

/// Port of `token_allows` (`admin.py:252`).
pub fn token_allows(method: String, path: String) -> Result<bool, String> {
    Ok(api::token_allows(&method, &path))
}

/// Port of `public_url` (`admin.py:262`).
pub fn public_url(url: String) -> Result<String, String> {
    api::public_url(&url)
}

/// Harness export: runs the steps of `record-env/admin_twin.py` against [`api`].
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    script::run(steps)
}
