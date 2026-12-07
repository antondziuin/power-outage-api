//! The public response cache of `app/request_security.py` (`RequestSecurityState.get/put`,
//! `PublicResponseCache`), ported exactly (ADR-031 D7): an LRU of at most 256 answers and
//! 8 MiB of bodies, each kept for `POWER_PUBLIC_CACHE_TTL` seconds (default 5) of the monotonic
//! clock, keyed by the path, the sorted query pairs and the revision of the source's data.
//!
//! A hit is the stored answer as the route sent it (status 200, its head and body); the edge then
//! finishes it as it finishes any Rust answer, as the original's outer middleware does.
//!
//! The door has two caches for one original's: this one, and the original's own, which keeps
//! every answer it gives for a request the door hands back. A key handed back is *delegated*
//! ([`Cache::delegate`]) for the cache's lifetime from the end of that answer: while it lives,
//! the same key goes to the original again, which answers from its own cache as the original
//! alone would. Delegates are kept apart from the entries (no body, no part in the entry or
//! byte limits of the answers) and mirror the original's own limit of 256 entries.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use starlette_compat::Response;

use super::store::Revision;

/// `max_cache_entries`.
pub const MAX_ENTRIES: usize = 256;
/// `max_cache_bytes`.
pub const MAX_BYTES: usize = 8 * 1024 * 1024;

/// A cache key: `(path, tuple(sorted(pairs)), revision)`. The revision's database is the
/// source's id (`service.database(...)`, one `Database` per source).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Key {
    pub path: String,
    pub pairs: Vec<(String, String)>,
    pub source: String,
    pub revision: Revision,
}

struct Entry {
    expires: Instant,
    response: Response,
}

struct State {
    entries: IndexMap<Key, Entry>,
    bytes: usize,
    /// Keys the original may hold an answer for, until when; least recently handed back first.
    delegates: IndexMap<Key, Instant>,
}

/// The monotonic clock (`time.monotonic`).
pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// `RequestSecurityState`'s cache.
pub struct Cache {
    ttl: Option<Duration>,
    clock: Clock,
    max_entries: usize,
    max_bytes: usize,
    state: Mutex<State>,
}

impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cache")
            .field("ttl", &self.ttl)
            .finish_non_exhaustive()
    }
}

impl Cache {
    /// A cache whose answers live `ttl` seconds (`cache_ttl`); 0 turns it off. The settings
    /// allow only finite values of at least 0.
    pub fn new(ttl: f64, clock: Clock) -> Cache {
        Cache::with_limits(ttl, clock, MAX_ENTRIES, MAX_BYTES)
    }

    /// [`Cache::new`] with other limits than the original's (`max_cache_entries`,
    /// `max_cache_bytes`; tests).
    pub fn with_limits(ttl: f64, clock: Clock, max_entries: usize, max_bytes: usize) -> Cache {
        Cache {
            ttl: Duration::try_from_secs_f64(ttl)
                .ok()
                .filter(|ttl| !ttl.is_zero()),
            clock,
            max_entries,
            max_bytes,
            state: Mutex::new(State {
                entries: IndexMap::new(),
                bytes: 0,
                delegates: IndexMap::new(),
            }),
        }
    }

    /// `state.cache_ttl > 0`.
    pub fn enabled(&self) -> bool {
        self.ttl.is_some()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `get(key)`: a live answer becomes the most recently used; an expired one is dropped.
    pub fn get(&self, key: &Key) -> Option<Response> {
        let mut state = self.state();
        let (at, _, entry) = state.entries.get_full(key)?;
        let expires = entry.expires;
        if expires <= (self.clock)() {
            let (_, entry) = state.entries.shift_remove_index(at)?;
            state.bytes -= entry.response.body.len();
            return None;
        }
        let last = state.entries.len() - 1;
        state.entries.move_index(at, last);
        state.entries.get(key).map(|entry| entry.response.clone())
    }

    /// `put(key, headers, body)`: oldest answers leave while there are 256 or the bodies would
    /// pass 8 MiB; a body over 8 MiB is not kept.
    pub fn put(&self, key: Key, response: &Response) {
        let Some(ttl) = self.ttl else {
            return;
        };
        let size = response.body.len();
        if size > self.max_bytes {
            return;
        }
        let mut state = self.state();
        if let Some(old) = state.entries.shift_remove(&key) {
            state.bytes -= old.response.body.len();
        }
        while !state.entries.is_empty()
            && (state.entries.len() >= self.max_entries || state.bytes + size > self.max_bytes)
        {
            if let Some((_, oldest)) = state.entries.shift_remove_index(0) {
                state.bytes -= oldest.response.body.len();
            }
        }
        let expires = (self.clock)() + ttl;
        state.entries.insert(
            key,
            Entry {
                expires,
                response: response.clone(),
            },
        );
        state.bytes += size;
    }

    /// The original answered this key (the door handed the request back): for the cache's
    /// lifetime from now, [`Cache::delegated`] says so. The glue calls it when it hands the
    /// request back and again once the original's answer has ended, after the original stored
    /// it in its own cache. Calls with the cache off do nothing.
    pub fn delegate(&self, key: Key) {
        let Some(ttl) = self.ttl else {
            return;
        };
        let expires = (self.clock)() + ttl;
        let mut state = self.state();
        state.delegates.shift_remove(&key);
        while state.delegates.len() >= self.max_entries {
            state.delegates.shift_remove_index(0);
        }
        state.delegates.insert(key, expires);
    }

    /// Whether the original may hold a live answer for `key` in its own cache: a live delegate.
    /// An expired one is dropped.
    pub fn delegated(&self, key: &Key) -> bool {
        let mut state = self.state();
        let Some(&expires) = state.delegates.get(key) else {
            return false;
        };
        if expires <= (self.clock)() {
            state.delegates.shift_remove(key);
            return false;
        }
        true
    }

    /// How many answers are kept (tests).
    pub fn len(&self) -> usize {
        self.state().entries.len()
    }

    /// Whether no answer is kept (tests).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
