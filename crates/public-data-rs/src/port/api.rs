//! `GET /api/v1/today`, `/schedule`, `/groups` and `/messages` (`app/main.py:705-879`) behind the
//! public response cache (`app/request_security.py:214-278`), slice 4 of rust/notes/p3-plan.md.
//!
//! [`PublicData::answer`] does what the original does for a GET of one of the four paths once
//! its outer middleware let the request through (the door's edge: the Host check, the public
//! limiter, the admin gate, which passes these public paths without `identify`):
//!
//! 1. `PublicResponseCache`: for a request without `Authorization`, `Cookie`,
//!    `Transfer-Encoding` or a body, with at most 4096 bytes of query and at most 10 fields in
//!    it, each name once and every name one the path takes, the key is the path, the sorted
//!    pairs and the revision of the source's data (`_public_revision`: the newest snapshot's id
//!    and the catalogue's revision; an unknown source is never cached). A live entry is the
//!    answer.
//! 2. The route: `get_db` (`source`, the last one given; an unknown source is 404
//!    `Джерело '<repr>' не знайдено`), then FastAPI's validation of the other parameters (422 with
//!    the body of `invalid_request`), then the handler (503 without a snapshot, the route's own
//!    404s, else the dict written by pydantic).
//! 3. A 200 JSON answer goes into the cache.
//!
//! Every place where the original raises (a 500 and its log line) or where this port does not
//! follow Python's dynamic typing is a [`Fallback`]: the glue hands the request to the original.

mod cache;
pub mod json;
pub mod query;
pub mod routes;
pub mod store;

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use indexmap::IndexMap;
use sources_rs::port::api::Source;
use starlette_compat::Response;

pub use cache::{Cache, Clock, Key, MAX_BYTES, MAX_ENTRIES};
pub use routes::Outcome;
pub use store::{Revision, Snap, Store};

/// The four routes, as wired.
pub const ROUTES: [&str; 4] = [
    "/api/v1/today",
    "/api/v1/schedule",
    "/api/v1/groups",
    "/api/v1/messages",
];

/// The original has to answer: the reason, for the door's log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fallback(pub &'static str);

/// `CACHE_PARAMETERS`: the query names each path takes (`app/request_security.py:25-30`).
pub fn parameters(path: &str) -> Option<&'static [&'static str]> {
    match path {
        "/api/v1/today" => Some(&["source", "group"]),
        "/api/v1/schedule" => Some(&["source", "group", "day"]),
        "/api/v1/groups" | "/api/v1/messages" => Some(&["source"]),
        _ => None,
    }
}

/// The longest query the cache considers (`len(raw_query) <= 4096`).
pub const MAX_CACHED_QUERY: usize = 4096;
/// `parse_qsl(..., max_num_fields=10)` of the cache.
pub const MAX_CACHED_FIELDS: usize = 10;

/// What the original's request head says about the cache: `PublicResponseCache` passes a
/// request with any `Authorization`, `Cookie` or `Transfer-Encoding` field, or a
/// `Content-Length` other than `0`, without looking.
pub fn bypasses_cache<'a>(fields: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> bool {
    fields.into_iter().any(|(name, value)| {
        let name = name.to_ascii_lowercase();
        matches!(
            name.as_str(),
            "authorization" | "cookie" | "transfer-encoding"
        ) || (name == "content-length" && value.trim_ascii() != b"0")
    })
}

/// The original's source catalogue (`service.sources`, `load_sources`) and its default.
#[derive(Debug, Clone, PartialEq)]
pub struct Sources {
    pub sources: IndexMap<String, Source>,
    pub default_source: String,
}

impl Sources {
    /// `load_sources(settings)` as the original's `SourceService` reads it at import.
    pub fn load(settings: &config_rs::port::api::Settings) -> Result<Sources, String> {
        let sources =
            sources_rs::port::api::load_sources(settings).map_err(|error| error.to_string())?;
        Ok(Sources {
            sources,
            default_source: settings.default_source.clone(),
        })
    }

    /// `service.source(source_id)`: `sources[source_id or default_source]`.
    pub fn source(&self, source_id: Option<&str>) -> Option<&Source> {
        let key = source_id
            .filter(|id| !id.is_empty())
            .unwrap_or(&self.default_source);
        self.sources.get(key)
    }
}

/// The state of the four routes: the door's read-only connection, the source catalogue and the
/// public cache.
#[derive(Debug)]
pub struct PublicData {
    pub store: Store,
    pub sources: Sources,
    pub cache: Cache,
}

fn json_response(status: u16, body: Vec<u8>) -> Result<Response, Fallback> {
    starlette_compat::response::response(status, body, &[], Some("application/json"))
        .map_err(|_| Fallback("a head that is not latin-1"))
}

/// FastAPI's `http_exception_handler` for `HTTPException(status, detail)`.
fn http_exception(status: u16, detail: &str) -> Result<Response, Fallback> {
    starlette_compat::response::http_exception(status, detail, &[])
        .map_err(|_| Fallback("a head that is not latin-1"))
}

/// `invalid_request`'s answer: `Response(body, 422, media_type="application/json",
/// headers={"Cache-Control": "no-store", **security_headers(route_path)})`. Every route of the
/// app answers its validation errors with it (`admin-data-rs` too). The handler is
/// `fastapi_compat::errors::invalid_request` (routes plan F3).
pub fn invalid(path: &str, errors: &[query::Invalid]) -> Result<Response, Fallback> {
    let details: Vec<_> = errors.iter().map(query::Invalid::detail).collect();
    fastapi_compat::errors::invalid_request(path, &details)
        .map_err(|_| Fallback("a head that is not latin-1"))
}

impl PublicData {
    /// The routes' state over an open store, with the cache's monotonic clock.
    pub fn new(store: Store, sources: Sources, cache_ttl: f64, clock: Clock) -> PublicData {
        PublicData {
            store,
            sources,
            cache: Cache::new(cache_ttl, clock),
        }
    }

    /// Opens the database read-only, with the real monotonic clock.
    pub fn open(db_path: &Path, sources: Sources, cache_ttl: f64) -> Result<PublicData, String> {
        let store = Store::open(db_path)?;
        Ok(PublicData::new(
            store,
            sources,
            cache_ttl,
            Arc::new(Instant::now),
        ))
    }

    /// The public cache's key for a request, or `None` when the original's cache would not look.
    fn cache_key(&self, path: &str, raw_query: &str) -> Result<Option<Key>, Fallback> {
        let Some(allowed) = parameters(path) else {
            return Ok(None);
        };
        if !self.cache.enabled() || raw_query.len() > MAX_CACHED_QUERY {
            return Ok(None);
        }
        let Some(mut pairs) = query::parse_qsl(raw_query, Some(MAX_CACHED_FIELDS)) else {
            return Ok(None);
        };
        let unique = pairs
            .iter()
            .enumerate()
            .all(|(at, (name, _))| pairs[..at].iter().all(|(other, _)| other != name));
        if !unique
            || !pairs
                .iter()
                .all(|(name, _)| allowed.contains(&name.as_str()))
        {
            return Ok(None);
        }
        let source = query::last(&pairs, "source");
        let Some(source) = self.sources.source(source) else {
            return Ok(None);
        };
        let revision = self.store.revision(&source.id)?;
        pairs.sort();
        Ok(Some(Key {
            path: path.to_string(),
            pairs,
            source: source.id.clone(),
            revision,
        }))
    }

    /// The answer of the original for a GET of `path` with this query, the cache included.
    /// `bypass_cache`: [`bypasses_cache`] of the request's head.
    pub fn answer(
        &self,
        path: &str,
        raw_query: &str,
        bypass_cache: bool,
    ) -> Result<Response, Fallback> {
        self.answer_with_key(path, raw_query, bypass_cache).1
    }

    /// [`PublicData::answer`] with the request's cache key, when the original's cache would
    /// look at the request. A request handed back with a key goes through the original's own
    /// cache: the glue tells [`PublicData::handed_back`], so that the key is handed back again
    /// while the original may still hold that answer (a key already delegated is a
    /// [`Fallback`] here). Without it, the same request a moment later would get the answer
    /// computed afresh from Rust while the original alone would answer it from its cache.
    pub fn answer_with_key(
        &self,
        path: &str,
        raw_query: &str,
        bypass_cache: bool,
    ) -> (Option<Key>, Result<Response, Fallback>) {
        if parameters(path).is_none() {
            return (None, Err(Fallback("not a route of this unit")));
        }
        if !raw_query.is_ascii() {
            return (None, Err(Fallback("a query that is not ASCII")));
        }
        let key = if bypass_cache {
            None
        } else {
            match self.cache_key(path, raw_query) {
                Ok(key) => key,
                Err(fallback) => return (None, Err(fallback)),
            }
        };
        let Some(key) = key else {
            return (None, self.route(path, raw_query));
        };
        if self.cache.delegated(&key) {
            return (
                Some(key),
                Err(Fallback("the original's cache may hold this answer")),
            );
        }
        if let Some(hit) = self.cache.get(&key) {
            return (Some(key), Ok(hit));
        }
        let response = match self.route(path, raw_query) {
            Ok(response) => response,
            Err(fallback) => return (Some(key), Err(fallback)),
        };
        let json = response
            .headers
            .get("content-type")
            .is_some_and(|value| value.starts_with(b"application/json"));
        if response.status == 200 && json && response.headers.get("set-cookie").is_none() {
            self.cache.put(key.clone(), &response);
        }
        (Some(key), Ok(response))
    }

    /// The door handed a request with this cache key to the original ([`Cache::delegate`]):
    /// when it does, and again once the original's answer has ended.
    pub fn handed_back(&self, key: Key) {
        self.cache.delegate(key);
    }

    /// The route itself: `get_db`, the validation of the other parameters, the handler.
    pub fn route(&self, path: &str, raw_query: &str) -> Result<Response, Fallback> {
        let params = query::parse_qsl(raw_query, None).unwrap_or_default();
        let source = query::last(&params, "source");
        let Some(found) = self.sources.source(source) else {
            let shown = source.map_or_else(|| "None".to_string(), py_text::repr);
            return http_exception(404, &format!("Джерело {shown} не знайдено"));
        };
        let group = query::last(&params, "group");
        let day = if path == "/api/v1/schedule" {
            match query::day(query::last(&params, "day")) {
                Ok(day) => day,
                Err(error) => return invalid(path, &[error]),
            }
        } else {
            None
        };
        let Some(snap) = self.store.latest_snapshot(&found.id)? else {
            return http_exception(503, "Дані ще не отримано, спробуйте пізніше");
        };
        let outcome = match path {
            "/api/v1/today" => routes::today(&snap, &found.provider, group)?,
            "/api/v1/schedule" => routes::schedule(&snap, &found.provider, day, group)?,
            "/api/v1/groups" => routes::groups(&snap)?,
            "/api/v1/messages" => routes::messages(&snap)?,
            _ => return Err(Fallback("not a route of this unit")),
        };
        match outcome {
            Outcome::Data(value) => {
                let body = json::dump(&value).ok_or(Fallback("pydantic would refuse the body"))?;
                json_response(200, body)
            }
            Outcome::Error(status, detail) => http_exception(status, &detail),
        }
    }
}
