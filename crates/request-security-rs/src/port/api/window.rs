//! `WindowLimiter` of `app/client_api.py:46-66`: the sliding-window limiter that
//! `authenticate_client`, the client router, `mqtt_api`, `McpGateway` and `ServiceAuth` each
//! own (routes plan slice F4). A limiter is generic over its key, the original's tuple
//! (`("ip", key)`, `("user", id)`, `("subject", id, telegram_id)`) or a bare user id.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::Hash;
use std::sync::Mutex;

use super::{Clock, lock};

/// The `detail` of the 429 `check` raises (`HTTPException(429, ...)`).
pub const WINDOW_TOO_MANY: &str = "Забагато запитів. Спробуйте трохи пізніше";
/// `WindowLimiter(maximum_keys=4096)`.
pub const MAXIMUM_KEYS: usize = 4096;
/// `check(..., window=60)`.
pub const WINDOW: i64 = 60;

/// `HTTPException(429, WINDOW_TOO_MANY, headers={"Retry-After": str(window)})`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TooManyRequests {
    pub window: i64,
}

impl TooManyRequests {
    pub const STATUS: u16 = 429;

    /// `exc.detail`.
    pub fn detail(&self) -> &'static str {
        WINDOW_TOO_MANY
    }

    /// `exc.headers`: `{"Retry-After": str(window)}`.
    pub fn headers(&self) -> Vec<(String, String)> {
        vec![("Retry-After".to_string(), self.window.to_string())]
    }
}

/// Per key: the times of the allowed requests and the key's place in the order.
struct Keys<K> {
    entries: HashMap<K, (VecDeque<f64>, u64)>,
    /// Place -> key: the `OrderedDict` order, least recently checked first.
    order: BTreeMap<u64, K>,
    next: u64,
}

/// `WindowLimiter(clock=..., maximum_keys=...)`: per key the times of the allowed requests in
/// the last `window` seconds; keys in least recently checked order, at most `maximum_keys`.
pub struct WindowLimiter<K = (String, String)> {
    clock: Clock,
    pub maximum_keys: usize,
    keys: Mutex<Keys<K>>,
}

impl<K: Hash + Eq + Clone> WindowLimiter<K> {
    /// `WindowLimiter(clock=clock)`.
    pub fn new(clock: Clock) -> Self {
        Self::with_maximum(clock, MAXIMUM_KEYS)
    }

    /// `WindowLimiter(clock=clock, maximum_keys=maximum_keys)`.
    pub fn with_maximum(clock: Clock, maximum_keys: usize) -> Self {
        let keys = Keys {
            entries: HashMap::new(),
            order: BTreeMap::new(),
            next: 0,
        };
        WindowLimiter {
            clock,
            maximum_keys,
            keys: Mutex::new(keys),
        }
    }

    /// `check(key, maximum, window)`: counts the request when fewer than `maximum` were counted
    /// in the last `window` seconds (a time at `now - window` or earlier is out), else the 429.
    /// Either way the key becomes the most recent one, and the oldest keys beyond
    /// `maximum_keys` are dropped, the checked key too when `maximum_keys` is 0.
    pub fn check(&self, key: K, maximum: usize, window: i64) -> Result<(), TooManyRequests> {
        let allowed = {
            let mut keys = lock(&self.keys);
            let keys = &mut *keys;
            let now = (self.clock)();
            let mut times = match keys.entries.remove(&key) {
                Some((times, place)) => {
                    keys.order.remove(&place);
                    times
                }
                None => VecDeque::new(),
            };
            while times.front().is_some_and(|t| *t <= now - window as f64) {
                times.pop_front();
            }
            let allowed = times.len() < maximum;
            if allowed {
                times.push_back(now);
            }
            let place = keys.next;
            keys.next += 1;
            keys.order.insert(place, key.clone());
            keys.entries.insert(key, (times, place));
            while keys.entries.len() > self.maximum_keys {
                let Some((_, oldest)) = keys.order.pop_first() else {
                    break;
                };
                keys.entries.remove(&oldest);
            }
            allowed
        };
        if allowed {
            Ok(())
        } else {
            Err(TooManyRequests { window })
        }
    }

    /// Non-recording precheck for [`Self::check`]: returns `Err(TooManyRequests { window })` when
    /// `key` already has at least `limit` active hits after `now - window`, without recording a
    /// hit or changing key recency order.
    pub fn is_limited(&self, key: &K, limit: usize, window: i64) -> Result<(), TooManyRequests> {
        let active = {
            let keys = lock(&self.keys);
            let now = (self.clock)();
            keys.entries.get(key).map_or(0, |(times, _)| {
                times.iter().skip_while(|&&t| t <= now - window as f64).count()
            })
        };
        if active < limit {
            Ok(())
        } else {
            Err(TooManyRequests { window })
        }
    }

    /// The keys, least recently checked first, with the number of requests each holds.
    pub fn snapshot(&self) -> Vec<(K, usize)> {
        let keys = lock(&self.keys);
        let count = |key: &K| keys.entries.get(key).map_or(0, |(times, _)| times.len());
        keys.order.values().map(|k| (k.clone(), count(k))).collect()
    }

    /// `entries.clear()`.
    pub fn clear(&self) {
        let mut keys = lock(&self.keys);
        keys.entries.clear();
        keys.order.clear();
    }
}
