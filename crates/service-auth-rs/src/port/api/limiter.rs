//! The limiter `ServiceAuth` owns: `WindowLimiter` of `app/client_api.py:46-66`, shared with
//! the other routes in request-security-rs since slice F4 of the routes plan, keyed by the
//! original's `(kind, value)` tuples.

use super::HttpError;
pub use request_security_rs::port::api::{
    Clock as LimiterClock, TooManyRequests, monotonic_clock as monotonic,
};

/// A limiter key: the original's tuple `(kind, value)` (`("ip", key)`, `("client", id)`).
pub type Key = (String, String);

/// `WindowLimiter(clock=..., maximum_keys=...)` over [`Key`]s.
pub type WindowLimiter = request_security_rs::port::api::WindowLimiter<Key>;

/// The limiter's `HTTPException(429, ..., headers={"Retry-After": str(window)})`.
pub fn too_many(refused: TooManyRequests) -> HttpError {
    HttpError::new(TooManyRequests::STATUS, refused.detail(), refused.headers())
}
