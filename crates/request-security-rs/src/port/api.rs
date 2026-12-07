//! The Rust API of `request_security.py`'s limiter and body checks, for the door's edge
//! (`rust/app/src/edge/gate.rs`): from slice 3 on the door owns the public bucket of all five
//! `PUBLIC_DATA_PATHS` (D10), before the gate (D4).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use admin_auth_rs::port::api::{RequestHead, client_key, route_path};
use starlette_compat::response::{Response, json_detail};

pub mod window;
pub use window::{TooManyRequests, WINDOW_TOO_MANY, WindowLimiter};

/// `LOGIN_BODY_LIMIT`: bytes of a login or Telegram login body.
pub const LOGIN_BODY_LIMIT: usize = 8 * 1024;
/// `REQUEST_BODY_LIMIT`: bytes of any other body.
pub const REQUEST_BODY_LIMIT: usize = 1024 * 1024;
/// `BODY_READ_TIMEOUT`, seconds.
pub const BODY_READ_TIMEOUT: f64 = 15.0;
/// `PUBLIC_DATA_PATHS`: one shared bucket.
pub const PUBLIC_DATA_PATHS: [&str; 5] = [
    "/api/v1/today",
    "/api/v1/schedule",
    "/api/v1/groups",
    "/api/v1/messages",
    "/api/v1/sources",
];
/// The limit of `RequestSecurityState.login_limiter`.
pub const LOGIN_RATE_LIMIT: i64 = 30;
/// The default `limit`, `window` and `max_clients` of `PublicRateLimiter`.
pub const DEFAULT_LIMIT: i64 = 120;
pub const DEFAULT_WINDOW: f64 = 60.0;
pub const DEFAULT_MAX_CLIENTS: i64 = 10_000;
/// The detail of the 429.
pub const RATE_LIMITED: &str = "Забагато запитів. Спробуйте пізніше.";

/// `time.monotonic()` of the limiters, in seconds.
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// `time.monotonic()`.
pub fn monotonic_clock() -> Clock {
    let start = std::time::Instant::now();
    Arc::new(move || start.elapsed().as_secs_f64())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every critical section leaves the data consistent, so a poisoned lock is still usable.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `(tokens, seen)` of a client.
type Bucket = (f64, f64);

#[derive(Default)]
struct Clients {
    /// Client -> (tokens, seen, place in the order).
    entries: HashMap<String, (f64, f64, u64)>,
    /// Place -> client: the `OrderedDict` order, least recently seen first.
    order: BTreeMap<u64, String>,
    next: u64,
    overflow: Option<Bucket>,
}

impl Clients {
    fn put_last(&mut self, client: &str, (tokens, seen): Bucket) {
        if let Some((_, _, place)) = self.entries.get(client) {
            self.order.remove(place);
        }
        let place = self.next;
        self.next += 1;
        self.order.insert(place, client.to_string());
        self.entries
            .insert(client.to_string(), (tokens, seen, place));
    }
}

/// `PublicRateLimiter`: a token bucket per client, `limit` at once, then `limit / window` per
/// second. At most `max_clients` clients are kept; new ones then share one overflow bucket, so a
/// new address cannot push out a limited one.
pub struct PublicRateLimiter {
    limit: i64,
    window: f64,
    max_clients: usize,
    clock: Clock,
    clients: Mutex<Clients>,
}

impl PublicRateLimiter {
    /// `PublicRateLimiter(limit, window, max_clients, clock)`.
    pub fn new(limit: i64, window: f64, max_clients: i64, clock: Clock) -> Result<Self, String> {
        if limit < 1 || max_clients < 1 || !window.is_finite() || window <= 0.0 {
            return Err("ValueError: Ліміти частоти мають бути додатними".to_string());
        }
        Ok(Self {
            limit,
            window,
            max_clients: usize::try_from(max_clients).unwrap_or(usize::MAX),
            clock,
            clients: Mutex::new(Clients::default()),
        })
    }

    /// `clear()`.
    pub fn clear(&self) {
        *lock(&self.clients) = Clients::default();
    }

    /// `retry_after(client)`: takes a token, or returns the seconds until one is there.
    pub fn retry_after(&self, client: &str) -> Option<i64> {
        let mut clients = lock(&self.clients);
        let now = (self.clock)();
        // Entries whose window has passed since they were last seen go, oldest first.
        while let Some((&place, oldest)) = clients.order.first_key_value() {
            let seen = clients
                .entries
                .get(oldest)
                .map_or(f64::NEG_INFINITY, |e| e.1);
            if now - seen < self.window {
                break;
            }
            let oldest = oldest.clone();
            clients.order.remove(&place);
            clients.entries.remove(&oldest);
        }
        let overflow =
            !clients.entries.contains_key(client) && clients.entries.len() >= self.max_clients;
        let previous = if overflow {
            clients.overflow
        } else {
            clients
                .entries
                .get(client)
                .map(|&(tokens, seen, _)| (tokens, seen))
        };
        let limit = self.limit as f64;
        let (tokens, seen) = previous.unwrap_or((limit, now));
        // max(0.0, now - seen) and min(float(limit), ...) as Python picks: the first on a tie.
        let elapsed = if now - seen > 0.0 { now - seen } else { 0.0 };
        let refilled = tokens + elapsed * limit / self.window;
        let tokens = if refilled < limit { refilled } else { limit };
        let wait =
            (tokens < 1.0).then(|| (((1.0 - tokens) * self.window / limit).ceil() as i64).max(1));
        let state = (if wait.is_some() { tokens } else { tokens - 1.0 }, now);
        if overflow {
            clients.overflow = Some(state);
        } else {
            clients.put_last(client, state);
        }
        wait
    }

    /// The clients with `(tokens, seen)`, least recently seen first, and the overflow bucket.
    pub fn snapshot(&self) -> LimiterSnapshot {
        let clients = lock(&self.clients);
        let list = clients
            .order
            .values()
            .filter_map(|client| {
                clients
                    .entries
                    .get(client)
                    .map(|e| (client.clone(), e.0, e.1))
            })
            .collect();
        LimiterSnapshot {
            clients: list,
            overflow: clients.overflow,
        }
    }
}

/// What a [`PublicRateLimiter`] holds: `(client, tokens, seen)` least recently seen first, and
/// the shared overflow bucket `(tokens, seen)`.
#[derive(Clone, Debug, PartialEq)]
pub struct LimiterSnapshot {
    pub clients: Vec<(String, f64, f64)>,
    pub overflow: Option<(f64, f64)>,
}

/// The bucket `RequestSecurity` counts a request in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limited {
    /// GET or HEAD of a `PUBLIC_DATA_PATHS` path.
    Public,
    /// POST `/api/admin/login`.
    Login,
}

/// Which bucket `RequestSecurity` counts `method` on the route path `path` in.
pub fn limited(method: &str, path: &str) -> Option<Limited> {
    if method == "POST" && path == "/api/admin/login" {
        return Some(Limited::Login);
    }
    ((method == "GET" || method == "HEAD") && PUBLIC_DATA_PATHS.contains(&path))
        .then_some(Limited::Public)
}

/// The two limiters of `RequestSecurityState`.
pub struct Limiters {
    pub public: PublicRateLimiter,
    pub login: PublicRateLimiter,
}

impl Limiters {
    /// `RequestSecurityState(rate_limit=...)`: the public limiter with `rate_limit`, the login
    /// limiter with 30, both with the default window and client bound.
    pub fn new(rate_limit: i64, clock: Clock) -> Result<Self, String> {
        Ok(Self {
            public: PublicRateLimiter::new(
                rate_limit,
                DEFAULT_WINDOW,
                DEFAULT_MAX_CLIENTS,
                clock.clone(),
            )?,
            login: PublicRateLimiter::new(
                LOGIN_RATE_LIMIT,
                DEFAULT_WINDOW,
                DEFAULT_MAX_CLIENTS,
                clock,
            )?,
        })
    }

    /// `clear()` of both.
    pub fn clear(&self) {
        self.public.clear();
        self.login.clear();
    }

    /// `RequestSecurity`: the seconds to put in the 429 when the request's bucket is empty.
    pub fn check(&self, head: &RequestHead) -> Option<i64> {
        let limiter = match limited(&head.method, route_path(&head.path, &head.root_path))? {
            Limited::Public => &self.public,
            Limited::Login => &self.login,
        };
        limiter.retry_after(&client_key(head.client.as_deref()))
    }
}

/// The 429 of `RequestSecurity` (`_error(429, ..., Retry-After=wait)`).
pub fn too_many_requests(wait: i64) -> Response {
    let wait = wait.to_string();
    // INFALLIBLE: the header values are ASCII.
    json_detail(
        429,
        RATE_LIMITED,
        &[("Cache-Control", "no-store"), ("Retry-After", &wait)],
    )
    .expect("ASCII headers")
}

/// The limit `BodyLimitMiddleware` sets for a route path.
pub fn body_limit(path: &str) -> usize {
    if path == "/api/admin/login" || path == "/api/client/auth/telegram" {
        LOGIN_BODY_LIMIT
    } else {
        REQUEST_BODY_LIMIT
    }
}

/// Why `BodyLimitMiddleware` refuses a body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyRefusal {
    /// 400: several `Content-Length` fields, or one that is not digits.
    BadLength,
    /// 413: declared or received beyond the limit.
    TooLarge,
    /// 408: not received within `BODY_READ_TIMEOUT`.
    Timeout,
}

impl BodyRefusal {
    pub fn response(self) -> Response {
        let (status, detail) = match self {
            BodyRefusal::BadLength => (400, "Некоректний Content-Length"),
            BodyRefusal::TooLarge => (413, "Тіло запиту завелике"),
            BodyRefusal::Timeout => (408, "Час отримання тіла запиту вичерпано"),
        };
        // INFALLIBLE: the header values are ASCII.
        json_detail(status, detail, &[("Cache-Control", "no-store")]).expect("ASCII headers")
    }
}

/// `bytes.strip()`: ASCII whitespace, vertical tab included.
fn strip(value: &[u8]) -> &[u8] {
    let space = |b: &u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c);
    let start = value.iter().position(|b| !space(b)).unwrap_or(value.len());
    let end = value
        .iter()
        .rposition(|b| !space(b))
        .map_or(start, |at| at + 1);
    &value[start..end]
}

/// `BodyLimitMiddleware`'s check of the `Content-Length` fields (names compared after ASCII
/// lowering) before any byte is read.
pub fn check_content_length(
    headers: &[(Vec<u8>, Vec<u8>)],
    limit: usize,
) -> Result<(), BodyRefusal> {
    let lengths: Vec<&[u8]> = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case(b"content-length"))
        .map(|(_, value)| strip(value))
        .collect();
    let Some(&first) = lengths.first() else {
        return Ok(());
    };
    if lengths.len() != 1 || first.is_empty() || !first.iter().all(u8::is_ascii_digit) {
        return Err(BodyRefusal::BadLength);
    }
    let declared = std::str::from_utf8(first)
        .ok()
        .and_then(|d| d.parse::<u64>().ok());
    if first.len() > 10 || declared.is_none_or(|n| n > limit as u64) {
        return Err(BodyRefusal::TooLarge);
    }
    Ok(())
}

/// `BodyLimitMiddleware`'s count of the bytes received.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodyCount {
    pub limit: usize,
    pub received: usize,
}

impl BodyCount {
    pub fn new(limit: usize) -> Self {
        Self { limit, received: 0 }
    }

    /// Adds a chunk; refused (and not counted) once the total would pass the limit.
    pub fn add(&mut self, chunk: usize) -> Result<(), BodyRefusal> {
        if self.received.saturating_add(chunk) > self.limit {
            return Err(BodyRefusal::TooLarge);
        }
        self.received += chunk;
        Ok(())
    }
}

#[cfg(test)]
mod body_count_tests {
    use super::*;

    #[test]
    fn add_saturates_instead_of_overflowing_on_large_chunk() {
        let mut count = BodyCount::new(1024);
        assert_eq!(count.add(10), Ok(()));
        assert_eq!(count.add(usize::MAX), Err(BodyRefusal::TooLarge));
        assert_eq!(count.received, 10);
    }
}
