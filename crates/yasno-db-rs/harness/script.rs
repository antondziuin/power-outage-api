//! The harness export `script` (`src/port.rs`): the Rust twin of `record-env/yasno_db_twin.py`,
//! which documents the steps and the encoding of results. Test scaffolding, like `tests/`: it
//! lives outside `src/` and is included with `#[path]`. The steps the KD and YASNO stores share
//! are run by kd-db-rs's driver (`kd_db_rs::port::twin`); the push steps are YASNO's own.

use super::api::{self, YasnoStore};
use kd_db_rs::port::twin::{self, Failure, Malformed, Run, Step, TwinStore, id_of, key_of};
use py_value::{PyError, PyValue};
use rusqlite::Connection;
use serde_json::Value as Json;
use std::path::Path;

impl TwinStore for YasnoStore {
    fn open_hooked(
        path: &Path,
        clock: db_rs::port::api::Clock,
        hook: impl FnOnce(&Connection),
    ) -> Result<Self, PyError> {
        YasnoStore::open_hooked(path, clock, hook)
    }
}

fn int(i: i64) -> PyValue {
    kd_db_rs::port::api::store::int(i)
}

fn flag(value: &PyValue) -> Result<bool, Malformed> {
    match value {
        PyValue::Bool(b) => Ok(*b),
        _ => Err(Malformed),
    }
}

/// The keyword arguments of `list_pushes` or `count_pushes`: since_id, limit, only_outages.
fn kwargs(given: &PyValue, list: bool) -> Result<(i64, i64, bool), Malformed> {
    let PyValue::Dict(given) = given else {
        return Err(Malformed);
    };
    let (mut since_id, mut limit, mut only_outages) = (0, 50, false);
    for (key, value) in given {
        match key.as_str() {
            "since_id" if list => since_id = id_of(value)?,
            "limit" if list => limit = id_of(value)?,
            "only_outages" => only_outages = flag(value)?,
            _ => return Err(Malformed),
        }
    }
    Ok((since_id, limit, only_outages))
}

fn step(run: &mut Run<YasnoStore>, op: &str, args: &[PyValue]) -> Step {
    Ok(match (op, args) {
        ("count_pushes", [name, given @ ..]) if given.len() <= 1 => {
            let only_outages = match given {
                [given] => kwargs(given, false)?.2,
                _ => false,
            };
            int(run.store(name)?.count_pushes(only_outages)?)
        }
        ("last_push_id", [name]) => int(run.store(name)?.last_push_id()?),
        ("has_push", [name, pid]) => PyValue::Bool(run.store(name)?.has_push(key_of(pid)?)?),
        ("add_push", [name, PyValue::Dict(push)]) => {
            let id = run.store(name)?.add_push(push)?;
            id.map_or(PyValue::Null, int)
        }
        ("list_pushes", [name, given]) => {
            let store = run.store(name)?;
            let (since_id, limit, only_outages) = kwargs(given, true)?;
            let pushes = store.list_pushes(since_id, limit, only_outages)?;
            PyValue::List(pushes.iter().map(api::Push::to_py).collect())
        }
        _ => return Err(Failure::Malformed),
    })
}

/// Harness export `script(steps)`.
pub fn script(steps: &Json) -> Result<Json, String> {
    twin::script(steps, "yasno-db-twin", api::MAX_PUSHES, step)
}
