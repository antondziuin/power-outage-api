//! `GET /api/v1/snapshot`, `/snapshots`, `/streets`, `/changes`, `/diff`, `/history/fact` and
//! `/history/{group}` (`app/main.py:695-1060`), slice 5 of rust/notes/p3-plan.md (section 4.4).
//!
//! Every route has `dependencies=ADMIN` (`require_admin`): the door's edge has admitted the
//! request through its admin gate (`AdminGate`, with `token_allows`, which lets the read-only
//! API token read `/api/v1/*`) before [`AdminData::answer`] runs. Then, as FastAPI does:
//!
//! 1. `get_db` (`source`, the last one given; `''` is the default source): an unknown source is
//!    404 `Джерело '<repr>' не знайдено`, before any other validation;
//! 2. the validation of the route's own query parameters ([`params`]): a 422 with the body of
//!    the app's `invalid_request`;
//! 3. the handler ([`routes`]) over the door's read-only connection ([`store`]); the clock of
//!    `hours`/`since` is the door's (`POWER_TEST_NOW` under the harness, ADR-020);
//! 4. the dict, written by pydantic's `dump_json` (`public_data_rs::port::api::json::dump`).
//!
//! Every place where the original raises (a 500 and its log line) is a [`Fallback`]: the glue
//! hands the request to the original. None of these routes is behind the public response cache
//! or the public limiter, and none of them reads or writes Python memory other than the
//! catalogue cache of `app/db.py` (see [`catalog`]).

pub mod catalog;
pub mod params;
pub mod routes;
pub mod store;

use std::path::Path;

use public_data_rs::port::api::{Fallback, Outcome, Sources, json, query};
use starlette_compat::Response;

use params::{Absent, MAX_SQL_INT, Params};
pub use store::Store;

/// The routes as wired (`rust-anything app wire --route 'GET <path>'`).
pub const ROUTES: [&str; 7] = [
    "/api/v1/snapshot",
    "/api/v1/snapshots",
    "/api/v1/streets",
    "/api/v1/changes",
    "/api/v1/diff",
    "/api/v1/history/fact",
    "/api/v1/history/{group}",
];

/// The route Starlette matches for a path (the decoded `scope["path"]`); the literal
/// `/api/v1/history/fact` is registered before `/api/v1/history/{group}`, whose `str`
/// convertor takes `[^/]+`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Snapshot,
    Snapshots,
    Streets,
    Changes,
    Diff,
    HistoryFact,
    HistoryGroup(String),
}

/// The route of `path` (Starlette's `route_path`), if it is one of this unit's.
pub fn route(path: &str) -> Option<Route> {
    Some(match path {
        "/api/v1/snapshot" => Route::Snapshot,
        "/api/v1/snapshots" => Route::Snapshots,
        "/api/v1/streets" => Route::Streets,
        "/api/v1/changes" => Route::Changes,
        "/api/v1/diff" => Route::Diff,
        "/api/v1/history/fact" => Route::HistoryFact,
        _ => {
            let group = path.strip_prefix("/api/v1/history/")?;
            if group.is_empty() || group.contains('/') {
                return None;
            }
            Route::HistoryGroup(group.to_string())
        }
    })
}

/// `iso(utcnow() - timedelta(hours=hours))` (`app/db.py:116-123`): whole seconds of UTC, as
/// `isoformat(timespec="seconds")` writes them; `now_ns` is the door's `time.time_ns()`.
pub fn iso_since(now_ns: i64, hours: i64) -> Result<String, Fallback> {
    let overflow = || Fallback("a date out of datetime's range");
    let seconds = now_ns
        .div_euclid(1_000_000_000)
        .checked_sub(hours.checked_mul(3600).ok_or_else(overflow)?)
        .ok_or_else(overflow)?;
    let (days, of_day) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    if !(1..=9999).contains(&year) {
        return Err(overflow());
    }
    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}+00:00",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60
    ))
}

/// The state of the seven routes: the door's read-only connection and the source catalogue.
#[derive(Debug)]
pub struct AdminData {
    pub store: Store,
    pub sources: Sources,
}

fn respond(outcome: Outcome) -> Result<Response, Fallback> {
    let not_latin1 = |_| Fallback("a head that is not latin-1");
    match outcome {
        Outcome::Data(value) => {
            let body = json::dump(&value).ok_or(Fallback("pydantic would refuse the body"))?;
            starlette_compat::response::response(200, body, &[], Some("application/json"))
                .map_err(not_latin1)
        }
        Outcome::Error(status, detail) => {
            starlette_compat::response::http_exception(status, &detail, &[]).map_err(not_latin1)
        }
    }
}

impl AdminData {
    pub fn new(store: Store, sources: Sources) -> AdminData {
        AdminData { store, sources }
    }

    /// Opens the database read-only.
    pub fn open(db_path: &Path, sources: Sources) -> Result<AdminData, String> {
        Ok(AdminData::new(Store::open(db_path)?, sources))
    }

    /// The original's answer to an admitted GET of `path` (the decoded route path) with this
    /// raw query, at the instant `now_ns`.
    pub fn answer(&self, path: &str, raw_query: &str, now_ns: i64) -> Result<Response, Fallback> {
        let route = route(path).ok_or(Fallback("not a route of this unit"))?;
        if !raw_query.is_ascii() {
            return Err(Fallback("a query that is not ASCII"));
        }
        let pairs = query::parse_qsl(raw_query, None).unwrap_or_default();
        let source = query::last(&pairs, "source");
        let Some(found) = self.sources.source(source) else {
            let shown = source.map_or_else(|| "None".to_string(), py_text::repr);
            return respond(Outcome::Error(404, format!("Джерело {shown} не знайдено")));
        };
        let (store, source) = (&self.store, found.id.as_str());
        let mut params = Params::new(&pairs);
        let p = &mut params;
        // Each arm validates the parameters in the handler's order, then runs it when they
        // are all valid.
        let run: Box<dyn FnOnce() -> Result<Outcome, Fallback> + '_> = match route {
            Route::Snapshot => {
                let id = p.int("id", Absent::None, 1, MAX_SQL_INT);
                Box::new(move || routes::snapshot(store, source, id))
            }
            Route::Streets => {
                let q = p.text("q");
                let limit = p.int("limit", Absent::Default(200), 1, 5000);
                let offset = p.int("offset", Absent::Default(0), 0, MAX_SQL_INT);
                Box::new(move || {
                    routes::streets(store, source, q, limit.unwrap_or(0), offset.unwrap_or(0))
                })
            }
            Route::Changes => {
                let (section, entity) = (p.text("section"), p.text("entity"));
                let hours = p.int("hours", Absent::None, 1, 24 * 30);
                let limit = p.int("limit", Absent::Default(200), 1, 2000);
                Box::new(move || {
                    let since = hours.map(|hours| iso_since(now_ns, hours)).transpose()?;
                    routes::changes(store, source, section, entity, since, limit.unwrap_or(0))
                })
            }
            Route::HistoryFact => {
                let group = p.text("group");
                let hours = p.int("hours", Absent::Default(24), 1, 24 * 30);
                let limit = p.int("limit", Absent::Default(100), 1, 1000);
                Box::new(move || {
                    let since = iso_since(now_ns, hours.unwrap_or(0))?;
                    routes::fact_history(store, source, group, since, limit.unwrap_or(0))
                })
            }
            Route::HistoryGroup(group) => {
                let day = p.int("day", Absent::None, 1, 7);
                let limit = p.int("limit", Absent::Default(100), 1, 1000);
                Box::new(move || {
                    routes::group_history(store, source, &group, day, limit.unwrap_or(0))
                })
            }
            Route::Snapshots => {
                let hours = p.int("hours", Absent::None, 1, 24 * 30);
                let only_changed = p.bool("only_changed", false);
                let limit = p.int("limit", Absent::Default(100), 1, 2000);
                Box::new(move || {
                    let since = iso_since(now_ns, hours.unwrap_or(24))?;
                    routes::snapshots(store, source, &since, only_changed, limit.unwrap_or(0))
                })
            }
            Route::Diff => {
                let from = p.int("from", Absent::Required, 1, MAX_SQL_INT);
                let to = p.int("to", Absent::Required, 1, MAX_SQL_INT);
                Box::new(move || routes::diff(store, source, from.unwrap_or(0), to.unwrap_or(0)))
            }
        };
        if !params.errors.is_empty() {
            return public_data_rs::port::api::invalid(path, &params.errors);
        }
        respond(run()?)
    }
}
