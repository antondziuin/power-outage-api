//! The harness export `script` (`src/port.rs`): the Rust twin of `record-env/kd_db_twin.py`,
//! which documents the steps and the encoding of results. Test scaffolding, like `tests/`: it
//! lives outside `src/` and is included with `#[path]`. The steps both stores share are run by
//! the shared driver `twin.rs`; the push steps are KD's own.

use super::api::{self, KdStore};
use super::twin::{self, Failure, Run, Step, TwinStore, id_of};
use py_value::{PyError, PyValue};
use rusqlite::Connection;
use serde_json::Value as Json;
use std::path::Path;

impl TwinStore for KdStore {
    fn open_hooked(
        path: &Path,
        clock: db_rs::port::api::Clock,
        hook: impl FnOnce(&Connection),
    ) -> Result<Self, PyError> {
        KdStore::open_hooked(path, clock, hook)
    }
}

fn int(i: i64) -> PyValue {
    api::store::int(i)
}

fn step(run: &mut Run<KdStore>, op: &str, args: &[PyValue]) -> Step {
    Ok(match (op, args) {
        ("count_pushes", [name]) => int(run.store(name)?.count_pushes()?),
        ("last_push_id", [name]) => int(run.store(name)?.last_push_id()?),
        ("add_push", [name, PyValue::Dict(push)]) => {
            let id = run.store(name)?.add_push(push)?;
            id.map_or(PyValue::Null, int)
        }
        ("list_pushes", [name, PyValue::Dict(kwargs)]) => {
            let store = run.store(name)?;
            let (mut since_id, mut limit) = (0, 50);
            for (key, value) in kwargs {
                match key.as_str() {
                    "since_id" => since_id = id_of(value)?,
                    "limit" => limit = id_of(value)?,
                    _ => return Err(Failure::Malformed),
                }
            }
            let pushes = store.list_pushes(since_id, limit)?;
            PyValue::List(pushes.iter().map(api::Push::to_py).collect())
        }
        _ => return Err(Failure::Malformed),
    })
}

/// Harness export `script(steps)`.
pub fn script(steps: &Json) -> Result<Json, String> {
    twin::script(steps, "kd-db-twin", api::MAX_PUSHES, step)
}
