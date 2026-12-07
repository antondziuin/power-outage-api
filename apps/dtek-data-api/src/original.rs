//! Detached fallback placeholder for pure-Rust core mode.
//!
//! All routes are served natively in Rust; any unmapped fallback reaches
//! [`crate::core::unproxied`].

use axum::extract::{Request, State};
use axum::response::Response;

/// Zero-sized router state kept for compatibility with the route units.
#[derive(Clone, Default)]
pub struct Original;

impl Original {
    /// Detached instance used by pure-Rust core mode.
    pub fn detached() -> Original {
        Original
    }
}

/// Handles any request that falls through a route unit in pure-Rust core mode.
pub async fn proxy(State(_original): State<Original>, request: Request) -> Response {
    crate::core::unproxied(request).await
}
