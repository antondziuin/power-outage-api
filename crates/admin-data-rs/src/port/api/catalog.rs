//! The source's current address catalogue, as `Database.current_catalog()` reads it
//! (`app/db.py:871-882`): `unpack_json(row["data"])` checked and normalised by
//! `_normalize_catalog` (`app/db.py:143-174`). The routes show only `streets` and
//! `address_catalog`; `address_refs` is checked because the original raises on a bad one.
//!
//! The original keeps the last decoded catalogue per revision in memory (`_catalog_cache`) and
//! does not decode the row again while the revision stays. Its writer gives every changed
//! catalogue a new revision, so the cache only hides a catalogue rewritten in place under the
//! same revision; the door decodes the row every time.

use indexmap::IndexMap;
use public_data_rs::port::api::Fallback;
use py_value::PyValue;
use rusqlite::types::ValueRef;

use super::store::{Row, column};

/// What `snapshot_data` takes of the catalogue.
#[derive(Debug, Clone, PartialEq)]
pub struct Catalog {
    pub streets: Vec<String>,
    /// `catalog["address_catalog"]`, when the catalogue has one.
    pub address_catalog: Option<PyValue>,
}

impl Catalog {
    /// `{"streets": []}`: no catalogue row.
    pub fn empty() -> Catalog {
        Catalog {
            streets: Vec::new(),
            address_catalog: None,
        }
    }
}

fn invalid() -> Fallback {
    Fallback("a catalogue _normalize_catalog refuses")
}

/// `names(value)`: a list of str, as `sorted(set(value))`.
fn names(value: &PyValue) -> Result<Vec<String>, Fallback> {
    let PyValue::List(items) = value else {
        return Err(invalid());
    };
    let mut out = items
        .iter()
        .map(|item| match item {
            PyValue::Str(text) => Ok(text.clone()),
            _ => Err(invalid()),
        })
        .collect::<Result<Vec<String>, Fallback>>()?;
    out.sort();
    out.dedup();
    Ok(out)
}

fn list(names: Vec<String>) -> PyValue {
    PyValue::List(names.into_iter().map(PyValue::Str).collect())
}

/// `_normalize_catalog(catalog)`, the parts the routes show.
pub fn normalize(catalog: &PyValue) -> Result<Catalog, Fallback> {
    let PyValue::Dict(catalog) = catalog else {
        return Err(invalid());
    };
    let streets = names(catalog.get("streets").ok_or_else(invalid)?)?;
    let address_catalog = match catalog.get("address_catalog") {
        None => None,
        Some(PyValue::Dict(native)) => {
            let mut keys: Vec<&String> = native.keys().collect();
            keys.sort();
            let mut out = IndexMap::with_capacity(keys.len());
            for key in keys {
                out.insert(key.clone(), list(names(&native[key])?));
            }
            Some(PyValue::Dict(out))
        }
        Some(other) => Some(list(names(other)?)),
    };
    if let Some(refs) = catalog.get("address_refs") {
        let PyValue::Dict(refs) = refs else {
            return Err(invalid());
        };
        for streets in refs.values() {
            let PyValue::Dict(streets) = streets else {
                return Err(invalid());
            };
            for values in streets.values() {
                names(values)?;
            }
        }
    }
    Ok(Catalog {
        streets,
        address_catalog,
    })
}

/// `current_catalog()` of a fetched row (`None`: the source has none) and `snapshot_data`'s
/// `current if current is not None else {"streets": []}`.
pub fn current(row: Option<&Row>) -> Result<Catalog, Fallback> {
    let Some(row) = row else {
        return Ok(Catalog::empty());
    };
    let data = ValueRef::from(column(row, "data")?);
    let decoded = db_rs::port::api::unpack_json(data)
        .map_err(|_| Fallback("a catalogue that does not decode"))?;
    normalize(&decoded)
}
