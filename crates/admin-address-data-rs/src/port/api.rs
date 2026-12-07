//! `GET /api/admin/address-data/summary` and `GET /api/admin/address-data/streets`
//! (`app/admin_address_api.py:84-114`), slice S1 of rust/notes/p5-routes-plan.md.
//!
//! Both routes are mounted with `dependencies=ADMIN` (`require_admin`, app/main.py:216): the
//! door's edge has admitted the request through its admin gate before
//! [`AdminAddressData::answer`] runs (the read-only API token is refused there with 403,
//! `token_allows` lets it read `/api/v1/*` only). Then, as FastAPI does:
//!
//! 1. `/streets` only: the validation of `source: str = Query(..., min_length=1)` (the last
//!    value of the name), a 422 with the body of the app's `invalid_request` (`missing`,
//!    `string_too_short`); then `parent.source(source)`, an unknown one FastAPI's 404
//!    `Постачальника не знайдено`;
//! 2. the handler: each source's `stored_address_inventory()` (address-db-rs, over a read-only
//!    [`AddressStore`] of the door's own connection: the original stays the only writer,
//!    ADR-013), its counts (`_counts`), the groups of each house (`_groups`) and the source's
//!    fields (`_source_info`, with `AddressService.supported`);
//! 3. the body as FastAPI 0.135 writes a `response_model`: pydantic's `dump_json` of the
//!    model's fields in the model's order (`AddressDataSourceCounts` puts the counts of its
//!    second base first, as pydantic collects fields over the reversed MRO).
//!
//! Every place where the original raises (a 500 and its log line), and every stored response
//! this port's JSON reader could read otherwise than CPython's `json.loads` ([`readable`]), is a
//! [`Fallback`]: the glue hands the request to the original. Neither route reads or writes
//! Python memory: `AddressService` is only the holder of the stores and the source catalogue.

use std::path::Path;
use std::sync::Arc;

use address_db_rs::port::api::{AddressStore, Inventory, InventoryBuilding, InventoryStreet};
use db_rs::port::api::Database;
use indexmap::IndexMap;
use public_data_rs::port::api::query::{self, Invalid};
use public_data_rs::port::api::{Fallback, Sources, json};
use py_value::{PyInt, PyValue};
use rusqlite::types::ValueRef;
use sources_rs::port::api::Source;
use starlette_compat::Response;

/// The routes as wired (`rust-anything app wire --route 'GET <path>'`).
pub const ROUTES: [&str; 2] = [
    "/api/admin/address-data/summary",
    "/api/admin/address-data/streets",
];

/// The `HTTPException(404, ...)` of `/streets` for a source the catalogue does not hold.
pub const NOT_FOUND: &str = "Постачальника не знайдено";

/// `AddressDataCounts.model_fields`, in the model's order.
pub const COUNTS: [&str; 5] = [
    "addresses_count",
    "active_addresses_count",
    "archived_addresses_count",
    "streets_count",
    "buildings_count",
];

/// The deepest nesting of a stored raw response this port reads itself. CPython's `json.loads`
/// raises `RecursionError` (the original's 500) somewhere below 3000 levels, depending on the C
/// stack of the thread; py-value stops at 2998. A response nested deeper than this goes to the
/// original, so the two limits never have to agree.
pub const MAX_RAW_DEPTH: usize = 2900;

/// The route Starlette matches for a path (the decoded `scope["path"]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Summary,
    Streets,
}

/// The route of `path` (Starlette's `route_path`), if it is one of this unit's.
pub fn route(path: &str) -> Option<Route> {
    if path == ROUTES[0] {
        Some(Route::Summary)
    } else if path == ROUTES[1] {
        Some(Route::Streets)
    } else {
        None
    }
}

/// `AddressService.supported(source.id)`: the DTEK adapter, or a region with a regional
/// address client (`regional_address.client_class`).
pub fn supported(source: &Source) -> bool {
    source.adapter == "dtek"
        || regional_address_rs::port::api::client_class(&source.adapter, &source.region).is_some()
}

/// `_groups(entry)`: `sub_type_reason` when it is a list of str only, each stripped
/// (`str.strip`), the empty ones dropped, duplicates removed in first-seen order; else `[]`.
pub fn groups(entry: &PyValue) -> Vec<String> {
    let Some(PyValue::List(values)) = entry.get("sub_type_reason") else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for value in values {
        let PyValue::Str(text) = value else {
            return Vec::new();
        };
        let stripped = py_text::strip(text);
        if !stripped.is_empty() && !out.iter().any(|seen| seen == stripped) {
            out.push(stripped.to_string());
        }
    }
    out
}

/// `_counts(inventory)`: the three subscription counts, the streets and their houses, in the
/// order of [`COUNTS`].
pub fn counts(inventory: &Inventory) -> [i64; 5] {
    let houses = inventory
        .streets
        .iter()
        .map(|s| s.buildings.len())
        .sum::<usize>();
    [
        inventory.addresses_count,
        inventory.active_addresses_count,
        inventory.archived_addresses_count,
        inventory.streets.len() as i64,
        houses as i64,
    ]
}

/// Whether py-value reads a stored `raw_json` as CPython's `json.loads` does: no TEXT that is
/// not UTF-8, no escape of a lone surrogate (py-value refuses what CPython keeps in a str), and
/// no nesting past [`MAX_RAW_DEPTH`]. Anything else (bad JSON, a value that is not a dict) both
/// readers turn into `{}` alike.
pub fn readable(raw_json: &[u8]) -> bool {
    if std::str::from_utf8(raw_json).is_err() {
        return false;
    }
    let hex = |at: usize| -> Option<u32> {
        let digits = std::str::from_utf8(raw_json.get(at..at + 4)?).ok()?;
        u32::from_str_radix(digits, 16).ok()
    };
    let (mut depth, mut in_string, mut at) = (0usize, false, 0usize);
    while let Some(&byte) = raw_json.get(at) {
        at += 1;
        match (in_string, byte) {
            (true, b'"') => in_string = false,
            (true, b'\\') => {
                if raw_json.get(at) == Some(&b'u') {
                    match hex(at + 1) {
                        Some(0xD800..=0xDBFF) => {
                            let low = raw_json.get(at + 5..at + 7) == Some(b"\\u".as_slice())
                                && matches!(hex(at + 7), Some(0xDC00..=0xDFFF));
                            if !low {
                                return false;
                            }
                            at += 10;
                        }
                        Some(0xDC00..=0xDFFF) => return false,
                        _ => at += 1,
                    }
                } else {
                    at += 1;
                }
            }
            (false, b'"') => in_string = true,
            (false, b'[' | b'{') => {
                depth += 1;
                if depth > MAX_RAW_DEPTH {
                    return false;
                }
            }
            (false, b']' | b'}') => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    true
}

fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_string())
}

fn int(value: i64) -> PyValue {
    PyValue::Int(PyInt::Small(value))
}

fn dict(items: Vec<(&str, PyValue)>) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// `_source_info(manager, source)`, in `AddressDataSource`'s field order.
fn source_info(source: &Source) -> Vec<(&'static str, PyValue)> {
    vec![
        ("source_id", s(&source.id)),
        ("name", s(&source.name)),
        ("provider", s(&source.provider)),
        ("region", s(&source.region)),
        ("enabled", PyValue::Bool(source.enabled)),
        (
            "address_collection_supported",
            PyValue::Bool(supported(source)),
        ),
    ]
}

/// One `StoredBuilding`.
fn building(house: &InventoryBuilding) -> PyValue {
    dict(vec![
        ("building", s(&house.building)),
        (
            "groups",
            PyValue::List(groups(&house.raw).iter().map(|g| s(g)).collect()),
        ),
        ("response_id", int(house.response_id)),
        ("last_checked_at", s(&house.last_checked_at)),
    ])
}

/// One `StoredStreet`.
fn street(street: &InventoryStreet) -> PyValue {
    dict(vec![
        ("settlement", s(&street.settlement)),
        ("street", s(&street.street)),
        ("buildings_count", int(street.buildings.len() as i64)),
        (
            "buildings",
            PyValue::List(street.buildings.iter().map(building).collect()),
        ),
    ])
}

fn ok(value: &PyValue) -> Result<Response, Fallback> {
    let body = json::dump(value).ok_or(Fallback("pydantic would refuse the body"))?;
    starlette_compat::response::response(200, body, &[], Some("application/json"))
        .map_err(|_| Fallback("a head that is not latin-1"))
}

/// The state of the two routes: the door's read-only connection, the source catalogue the
/// original read at import, and one read-only store per source (`AddressService.stores`, over
/// `SourceService.databases`: every source of the catalogue, enabled or not).
pub struct AdminAddressData {
    pub db: Arc<Database>,
    pub sources: Sources,
    stores: IndexMap<String, AddressStore>,
}

impl std::fmt::Debug for AdminAddressData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminAddressData")
            .field("path", &self.db.path)
            .field("sources", &self.sources)
            .finish_non_exhaustive()
    }
}

impl AdminAddressData {
    /// The routes' state over `db`, a [`Database::open_read_only`] database.
    pub fn new(db: Database, sources: Sources) -> AdminAddressData {
        let stores = sources
            .sources
            .keys()
            .map(|id| {
                let scope = Arc::new(db.for_source(id));
                (id.clone(), AddressStore::open_read_only(scope))
            })
            .collect();
        AdminAddressData {
            db: Arc::new(db),
            sources,
            stores,
        }
    }

    /// Opens the original's database read-only. The original created the file and the address
    /// tables at import, before the door opens it (ADR-025 start order).
    pub fn open(db_path: &Path, sources: Sources) -> Result<AdminAddressData, String> {
        let db = Database::open_read_only(db_path, &sources.default_source)
            .map_err(|e| e.to_string())?;
        Ok(AdminAddressData::new(db, sources))
    }

    /// The original's answer to an admitted GET of `path` (the decoded route path) with this
    /// raw query.
    pub fn answer(&self, path: &str, raw_query: &str) -> Result<Response, Fallback> {
        let route = route(path).ok_or(Fallback("not a route of this unit"))?;
        if !raw_query.is_ascii() {
            return Err(Fallback("a query that is not ASCII"));
        }
        match route {
            Route::Summary => self.summary(),
            Route::Streets => {
                let pairs = query::parse_qsl(raw_query, None).unwrap_or_default();
                let invalid = |kind| {
                    let errors = [Invalid {
                        kind,
                        name: "source",
                    }];
                    public_data_rs::port::api::invalid(path, &errors)
                };
                match query::last(&pairs, "source") {
                    None => invalid("missing"),
                    Some("") => invalid("string_too_short"),
                    Some(source) => self.streets(source),
                }
            }
        }
    }

    /// `manager.store(source_id).stored_address_inventory()`, or [`Fallback`] where the
    /// original raises or where its JSON reader could differ from this port's ([`readable`]).
    pub fn inventory(&self, source_id: &str) -> Result<Inventory, Fallback> {
        let store = self
            .stores
            .get(source_id)
            .ok_or(Fallback("a source without a store"))?;
        let sql = "SELECT raw_json FROM address_street_responses WHERE source_id=?";
        let all_readable = store.db.read(|conn| {
            let failed = |e| db_rs::port::api::sqlite_error(e);
            let mut statement = conn.prepare(sql).map_err(failed)?;
            let mut rows = statement.query([source_id]).map_err(failed)?;
            while let Some(row) = rows.next().map_err(failed)? {
                let readable = match row.get_ref(0).map_err(failed)? {
                    ValueRef::Text(text) => readable(text),
                    ValueRef::Blob(_) => false,
                    _ => true,
                };
                if !readable {
                    return Ok(false);
                }
            }
            Ok(true)
        });
        match all_readable {
            Ok(true) => store
                .stored_address_inventory()
                .map_err(|_| Fallback("the original raises")),
            Ok(false) => Err(Fallback(
                "a stored response json.loads could read otherwise",
            )),
            Err(_) => Err(Fallback("a SQLite error")),
        }
    }

    /// `summary`: every configured source with its counts, their number and the totals.
    pub fn summary(&self) -> Result<Response, Fallback> {
        let mut sources = Vec::new();
        let mut totals = [0i64; 5];
        for source in self.sources.sources.values() {
            let counts = counts(&self.inventory(&source.id)?);
            for (total, count) in totals.iter_mut().zip(counts) {
                *total = total
                    .checked_add(count)
                    .ok_or(Fallback("a count past i64"))?;
            }
            let mut fields: Vec<(&str, PyValue)> = COUNTS
                .iter()
                .zip(counts)
                .map(|(n, c)| (*n, int(c)))
                .collect();
            fields.extend(source_info(source));
            sources.push(dict(fields));
        }
        let total = int(sources.len() as i64);
        let totals = dict(
            COUNTS
                .iter()
                .zip(totals)
                .map(|(n, c)| (*n, int(c)))
                .collect(),
        );
        ok(&dict(vec![
            ("sources", PyValue::List(sources)),
            ("total", total),
            ("totals", totals),
        ]))
    }

    /// `streets(source)`: the stored streets and houses of one source (`source` is not empty).
    pub fn streets(&self, source: &str) -> Result<Response, Fallback> {
        let Some(entry) = self.sources.sources.get(source) else {
            return starlette_compat::response::http_exception(404, NOT_FOUND, &[])
                .map_err(|_| Fallback("a head that is not latin-1"));
        };
        let inventory = self.inventory(&entry.id)?;
        let [.., streets_count, buildings_count] = counts(&inventory);
        let mut fields = source_info(entry);
        fields.push(("streets_count", int(streets_count)));
        fields.push(("buildings_count", int(buildings_count)));
        let streets = inventory.streets.iter().map(street).collect();
        fields.push(("streets", PyValue::List(streets)));
        ok(&dict(fields))
    }
}
