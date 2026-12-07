//! The harness export `script` (`src/port.rs`): the Rust twin of
//! `record-env/kyiv_group_sweep_twin.py`, which documents the case, the fake address service, the
//! scripted lookups and what the result holds. Test scaffolding, like `tests/`: it lives outside
//! `src/` and is included with `#[path]`.

use super::api::{
    self, Dict, GroupLookup, GroupSweepManager, Key, KyivGroupSweep, KyivSource, Membership,
    ProxyTask, StoreWork, SweepContext, SweepJob,
};
use db_rs::port::api::{Clock, DEFAULT_SOURCE, Database};
use group_lookup_rs::port::api::{
    DiscoverOptions, GroupHint, House, LookupError, RequestPacer, ResolveOptions, iso_of,
};
use indexmap::IndexMap;
use manual_group_override_rs::port::api::GroupOverride;
use py_datetime::Naive;
use py_value::bridge::{from_bridge, to_bridge, truthy};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::types::Value;
use serde_json::{Map, Value as Json, json};
use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use street_sweep_coordination_rs::port::api::{
    Assignment, Claim, StreetSweepCoordination, timedelta_us,
};
use tokio::sync::Notify;

const NOW: &str = "2026-11-11T00:00:00+00:00";
const SOURCE: &str = "dtek-kyiv";
const TABLES: [&str; 6] = [
    "kyiv_group_sweep",
    "kyiv_group_sweep_controls",
    "kyiv_group_sweep_settings",
    "address_sweep_task_claims",
    "address_sweep_completed_tasks",
    "address_group_lookup_cache",
];
const FIELDS: &str = "source sweep_enabled settings stopping backfill_pending jobs membership \
    covered building_keys responses checked tasks lookups after on_sleep fail";
const JOB: [&str; 7] = [
    "mode",
    "state",
    "paused_reason",
    "generation",
    "pass_started_at",
    "last_pass",
    "next_pass_at",
];
const WORKS: [&str; 4] = [
    "_known_houses",
    "_completion",
    "_materialize",
    "_capture_controls",
];
const FAILS: &str = "jobs proxy_task membership materialize building_keys responses checked";
const RAISES: &str =
    "_NoExactMatch _LookupAborted GroupLookupError TimeoutError RuntimeError ValueError";
const NAMED: &str = "step status coverage settings read adoptable claim wake wake_async launch \
    shutdown settle";
const LOOKUP: &str = "eligible pace during cancel sql raise houses hint";

type Boxed<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type Sweep = Arc<KyivGroupSweep<Manager>>;

struct Malformed;

type Checked = Result<(), Malformed>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn ok(condition: bool) -> Checked {
    if condition { Ok(()) } else { Err(Malformed) }
}

// ---------- the checks of a case (the twin's `_ok` ...) ----------

fn is_str(v: &Json) -> bool {
    v.is_string()
}

fn opt_str(v: &Json) -> bool {
    v.is_null() || v.is_string()
}

/// A Python int of 64 bits (the bindings write ints past 2**53 as `{"$int": ...}`).
fn int_of(v: &Json) -> Option<i64> {
    match from_bridge(v) {
        Ok(PyValue::Int(PyInt::Small(i))) => Some(i),
        _ => None,
    }
}

/// `type(v) in (int, float) and -1e15 < v < 1e15`.
fn number_of(v: &Json) -> Option<f64> {
    let x = match from_bridge(v) {
        Ok(PyValue::Int(PyInt::Small(i))) => i as f64,
        Ok(PyValue::Float(x)) => x,
        _ => return None,
    };
    (-1e15 < x && x < 1e15).then_some(x)
}

fn list(v: &Json) -> Result<&Vec<Json>, Malformed> {
    v.as_array().ok_or(Malformed)
}

fn dict(v: &Json) -> Result<&Map<String, Json>, Malformed> {
    v.as_object().ok_or(Malformed)
}

/// An aware ISO time at UTC (`datetime.fromisoformat`), as a naive UTC time.
fn aware(v: &Json) -> Result<Naive, Malformed> {
    let text = v.as_str().ok_or(Malformed)?;
    match py_datetime::fromisoformat(text) {
        Some((at, Some(0))) => Ok(at),
        _ => Err(Malformed),
    }
}

fn strs(v: &Json) -> Checked {
    ok(list(v)?.iter().all(is_str))
}

fn pairs(v: &Json, extra: Option<fn(&Json) -> Checked>) -> Checked {
    for item in list(v)? {
        let item = list(item)?;
        ok(item.len() == if extra.is_none() { 2 } else { 3 })?;
        ok(is_str(&item[0]) && is_str(&item[1]))?;
        if let Some(extra) = extra {
            extra(&item[2])?;
        }
    }
    Ok(())
}

fn keys_within(map: &Map<String, Json>, names: &str) -> bool {
    map.keys().all(|k| names.split_whitespace().any(|n| n == k))
}

fn check_job(job: &Json) -> Checked {
    let job = dict(job)?;
    ok(JOB.iter().all(|k| job.contains_key(*k)))?;
    ok(job
        .keys()
        .all(|k| JOB.contains(&k.as_str()) || k == "receipt_after"))?;
    ok(is_str(&job["mode"]) && is_str(&job["state"]))?;
    ok(["paused_reason", "pass_started_at", "next_pass_at"]
        .iter()
        .all(|k| opt_str(&job[*k])))?;
    ok(int_of(&job["generation"]).is_some())?;
    if !job["last_pass"].is_null() {
        let last = dict(&job["last_pass"])?;
        ok(last.len() == 1 && last.get("started_at").is_some_and(opt_str))?;
    }
    ok(job.get("receipt_after").is_none_or(is_str))
}

fn check_lookup(answer: &Json) -> Checked {
    let answer = dict(answer)?;
    ok(keys_within(answer, LOOKUP))?;
    for key in ["eligible", "pace", "cancel"] {
        ok(answer.get(key).is_none_or(Json::is_boolean))?;
    }
    check_steps(answer.get("during").unwrap_or(&json!([])), true)?;
    strs(answer.get("sql").unwrap_or(&json!([])))?;
    if let Some(name) = answer.get("raise") {
        ok(name
            .as_str()
            .is_some_and(|n| RAISES.split(' ').any(|r| r == n)))?;
    }
    if let Some(houses) = answer.get("houses") {
        let houses = dict(houses)?;
        ok(houses.len() == 2 && houses.contains_key("street_id") && houses.contains_key("houses"))?;
        ok(int_of(&houses["street_id"]).is_some())?;
        for house in list(&houses["houses"])? {
            let house = list(house)?;
            ok(house.len() == 2 && int_of(&house[0]).is_some() && is_str(&house[1]))?;
        }
    }
    if let Some(hint) = answer.get("hint").filter(|h| !h.is_null()) {
        let hint = dict(hint)?;
        ok(keys_within(hint, "group checked_at manual"))?;
        ok(hint.get("group").is_some_and(is_str) && hint.get("checked_at").is_some_and(is_str))?;
        ok(hint.get("manual").is_none_or(Json::is_boolean))?;
    }
    Ok(())
}

fn check_field(key: &str, value: &Json) -> Checked {
    ok(FIELDS.split_whitespace().any(|f| f == key))?;
    match key {
        "source" if value.is_null() => Ok(()),
        "source" => {
            let source = dict(value)?;
            ok(source.len() == 2 && source.get("enabled").is_some_and(Json::is_boolean))?;
            ok(source.get("adapter").is_some_and(is_str))
        }
        "sweep_enabled" | "stopping" | "backfill_pending" => ok(value.is_boolean()),
        "settings" => {
            let settings = dict(value)?;
            ok(keys_within(
                settings,
                "group_lookup_enabled street_sweep_startup_delay",
            ))?;
            if let Some(delay) = settings.get("street_sweep_startup_delay") {
                ok(number_of(delay).is_some())?;
            }
            if let Some(on) = settings.get("group_lookup_enabled") {
                let small = int_of(on).is_some_and(|i| i.unsigned_abs() < 1 << 53);
                ok(on.is_boolean() || on.is_string() || on.is_null() || small)?;
            }
            Ok(())
        }
        "jobs" => {
            let jobs = list(value)?;
            for job in jobs {
                check_job(job)?;
            }
            let modes: HashSet<&str> = jobs.iter().filter_map(|j| j["mode"].as_str()).collect();
            ok(modes.len() == jobs.len())
        }
        "membership" if value.is_null() || value == "unusable" => Ok(()),
        "membership" | "covered" => pairs(value, None),
        "building_keys" => pairs(value, Some(strs)),
        "responses" => pairs(value, Some(|v| dict(v).map(drop))),
        "checked" => pairs(value, Some(|v| ok(is_str(v)))),
        "tasks" => {
            for task in list(value)? {
                let task = dict(task)?;
                let names = "mode generation pass_started_at settlement street token";
                ok(task.len() == 6 && keys_within(task, names))?;
                for name in ["mode", "pass_started_at", "settlement", "street"] {
                    ok(is_str(&task[name]))?;
                }
                ok(int_of(&task["generation"]).is_some())?;
                let token = &task["token"];
                ok(token.is_null() || *token == Json::Bool(true) || token.is_string())?;
            }
            Ok(())
        }
        "lookups" => list(value)?.iter().try_for_each(check_lookup),
        "after" => {
            for (name, steps) in dict(value)? {
                ok(WORKS.contains(&name.as_str()))?;
                check_steps(steps, true)?;
            }
            Ok(())
        }
        "on_sleep" => check_steps(value, true),
        _ => ok(list(value)?
            .iter()
            .all(|n| n.as_str().is_some_and(|n| FAILS.split(' ').any(|f| f == n)))),
    }
}

fn check_steps(steps: &Json, nested: bool) -> Checked {
    for (index, step) in list(steps)?.iter().enumerate() {
        let step = list(step)?;
        let op = step.first().and_then(Json::as_str).ok_or(Malformed)?;
        let args = &step[1..];
        if index == 0 && !nested {
            ok(op == "worker")?;
        }
        let named = op == "worker" || NAMED.split_whitespace().any(|n| n == op);
        match op {
            _ if named => ok(args.len() == 1 && is_str(&args[0]))?,
            "now" => ok(args.len() == 1 && aware(&args[0]).is_ok())?,
            "clock" | "advance" => ok(args.len() == 1 && number_of(&args[0]).is_some())?,
            "set" => {
                ok(args.len() == 2)?;
                check_field(args[0].as_str().ok_or(Malformed)?, &args[1])?;
            }
            "sql" => ok(args.len() == 1 && is_str(&args[0]))?,
            "drive" => {
                ok(args.len() == 3 && is_str(&args[0]))?;
                ok(int_of(&args[1]).is_some_and(|n| (1..=500).contains(&n)))?;
                strs(&args[2])?;
            }
            "configure" => {
                ok(args.len() == 2 && is_str(&args[0]))?;
                ok(keys_within(dict(&args[1])?, "enabled delay_seconds"))?;
            }
            "controls_mode" => ok(args.len() == 2 && is_str(&args[0]) && is_str(&args[1]))?,
            "release" => {
                ok(args.len() == 3 && is_str(&args[0]) && is_str(&args[1]))?;
                ok(args[2].is_null() || args[2].is_object())?;
            }
            "run" => {
                ok(args.len() == 2 && is_str(&args[0]))?;
                ok(int_of(&args[1]).is_some_and(|n| (1..=100).contains(&n)))?;
            }
            _ => return Err(Malformed),
        }
    }
    Ok(())
}

// ---------- the fake address service ----------

struct Harness {
    path: PathBuf,
    db: Arc<Database>,
    wall: Arc<Mutex<Naive>>,
    mono: Mutex<f64>,
    counter: Arc<AtomicU64>,
    coordination: StreetSweepCoordination,
    fields: Mutex<Map<String, Json>>,
    calls: Mutex<Vec<Json>>,
    logs: Arc<Mutex<Vec<Json>>>,
    workers: Mutex<IndexMap<String, Sweep>>,
    parked: AtomicUsize,
    timers: Mutex<Option<(i64, i64, Sweep)>>,
    frames: Mutex<Vec<Arc<Notify>>>,
}

impl Harness {
    fn call(&self, entry: Json) {
        lock(&self.calls).push(entry);
    }

    fn field(&self, key: &str) -> Json {
        lock(&self.fields).get(key).cloned().unwrap_or(Json::Null)
    }

    fn advance(&self, seconds: f64) -> Result<(), PyError> {
        *lock(&self.mono) += seconds;
        let us = i64::try_from(timedelta_us(seconds)?).unwrap_or(i64::MAX);
        let mut wall = lock(&self.wall);
        let later = wall.checked_add(us);
        *wall = later.ok_or_else(|| PyError::new("OverflowError", py_datetime::OUT_OF_RANGE))?;
        Ok(())
    }

    fn fail(&self, name: &str) -> Result<(), PyError> {
        let fails = self.field("fail");
        match fails
            .as_array()
            .is_some_and(|f| f.iter().any(|n| n == name))
        {
            true => Err(PyError::new("RuntimeError", format!("{name} failed"))),
            false => Ok(()),
        }
    }

    /// The value for `(settlement, street)` in a field of `[settlement, street, value]` items.
    fn place(&self, key: &str, settlement: &str, street: &str) -> Option<Json> {
        let items = self.field(key);
        let found = items.as_array()?.iter().find(|item| {
            item.get(0).and_then(Json::as_str) == Some(settlement)
                && item.get(1).and_then(Json::as_str) == Some(street)
        });
        found.and_then(|item| item.get(2).cloned())
    }

    fn pop(&self, key: &str) -> Option<Json> {
        let mut fields = lock(&self.fields);
        let queue = fields.get_mut(key)?.as_array_mut()?;
        (!queue.is_empty()).then(|| queue.remove(0))
    }
}

#[derive(Clone)]
struct Manager {
    h: Arc<Harness>,
    lookup: FakeLookup,
}

#[derive(Clone)]
struct FakeLookup(Arc<Harness>);

fn opt(v: &Json) -> Option<String> {
    v.as_str().map(str::to_string)
}

fn job_of(spec: &Json) -> SweepJob {
    SweepJob {
        mode: opt(&spec["mode"]).unwrap_or_default(),
        state: opt(&spec["state"]).unwrap_or_default(),
        paused_reason: opt(&spec["paused_reason"]),
        generation: int_of(&spec["generation"]).unwrap_or(0),
        pass_started_at: opt(&spec["pass_started_at"]),
        last_pass: (!spec["last_pass"].is_null()).then(|| opt(&spec["last_pass"]["started_at"])),
        next_pass_at: opt(&spec["next_pass_at"]),
    }
}

fn py(v: &Json) -> PyValue {
    from_bridge(v).unwrap_or(PyValue::Null)
}

impl GroupSweepManager for Manager {
    type Lookup = FakeLookup;

    fn source(&self) -> Option<KyivSource> {
        let source = self.h.field("source");
        source.is_object().then(|| KyivSource {
            enabled: source["enabled"] == Json::Bool(true),
            adapter: opt(&source["adapter"]).unwrap_or_default(),
        })
    }

    fn settings(&self) -> api::GroupSweepSettings {
        let settings = self.h.field("settings");
        api::GroupSweepSettings {
            group_lookup_enabled: settings.get("group_lookup_enabled").is_none_or(truthy),
            street_sweep_startup_delay: settings
                .get("street_sweep_startup_delay")
                .and_then(number_of)
                .unwrap_or(0.0),
        }
    }

    fn stopping(&self) -> bool {
        self.h.field("stopping") == Json::Bool(true)
    }

    fn backfill_pending(&self) -> bool {
        self.h.field("backfill_pending") == Json::Bool(true)
    }

    fn sweep_enabled(&self) -> bool {
        self.h.field("sweep_enabled") != Json::Bool(false)
    }

    fn jobs(&self) -> Result<IndexMap<String, SweepJob>, PyError> {
        self.h.fail("jobs")?;
        let jobs = self.h.field("jobs");
        let jobs = jobs.as_array().cloned().unwrap_or_default();
        Ok(jobs
            .iter()
            .map(job_of)
            .map(|j| (j.mode.clone(), j))
            .collect())
    }

    fn params(&self, job: &SweepJob, now: Naive) -> Result<SweepContext, PyError> {
        let jobs = self.h.field("jobs");
        let spec = jobs
            .as_array()
            .and_then(|j| j.iter().find(|s| s["mode"] == job.mode.as_str()));
        let receipt = spec.and_then(|s| s.get("receipt_after")).and_then(opt);
        let pass = job.pass_started_at.clone().filter(|p| !p.is_empty());
        let receipt_after = receipt
            .filter(|r| !r.is_empty())
            .or(pass)
            .unwrap_or(iso_of(now));
        Ok(SweepContext {
            mode: job.mode.clone(),
            generation: job.generation,
            pass: job.pass_started_at.clone(),
            receipt_after,
        })
    }

    fn proxy_task(&self) -> Result<Option<ProxyTask>, PyError> {
        self.h.call(json!(["proxy_task"]));
        self.h.fail("proxy_task")?;
        while let Some(spec) = self.h.pop("tasks") {
            let mut task = ProxyTask {
                mode: opt(&spec["mode"]).unwrap_or_default(),
                generation: int_of(&spec["generation"]).unwrap_or(0),
                pass_started_at: opt(&spec["pass_started_at"]).unwrap_or_default(),
                settlement: opt(&spec["settlement"]).unwrap_or_default(),
                street: opt(&spec["street"]).unwrap_or_default(),
                token: opt(&spec["token"]),
            };
            if spec["token"] == Json::Bool(true) {
                let assignment = Assignment {
                    provider: "proxy",
                    mode: &task.mode,
                    generation: task.generation,
                    pass_started_at: &task.pass_started_at,
                    lease_seconds: 120.0,
                    valid_after: None,
                };
                let claim = self.h.coordination.claim(
                    SOURCE,
                    &task.settlement,
                    &task.street,
                    &assignment,
                )?;
                let Claim::Claimed(token) = claim else {
                    continue;
                };
                task.token = Some(token);
            }
            return Ok(Some(task));
        }
        Ok(None)
    }

    fn coordination(&self) -> &StreetSweepCoordination {
        &self.h.coordination
    }

    fn catalog_membership(&self) -> Result<Option<Membership>, PyError> {
        self.h.fail("membership")?;
        let keys = self.h.field("membership");
        if keys.is_null() {
            return Ok(None);
        }
        let keys = keys.as_array().map(|items| {
            let pair = |i: &Json| {
                (
                    opt(&i[0]).unwrap_or_default(),
                    opt(&i[1]).unwrap_or_default(),
                )
            };
            items.iter().map(pair).collect()
        });
        Ok(Some(Membership { keys }))
    }

    fn street_covered(&self, settlement: &str, street: &str) -> Result<bool, PyError> {
        let covered = self.h.field("covered");
        let pair = json!([settlement, street]);
        Ok(covered.as_array().is_some_and(|c| c.contains(&pair)))
    }

    fn cached_building_keys(&self, settlement: &str, street: &str) -> Result<Vec<String>, PyError> {
        self.h.fail("building_keys")?;
        let keys = self.h.place("building_keys", settlement, street);
        let keys = keys.and_then(|k| k.as_array().cloned()).unwrap_or_default();
        Ok(keys.iter().filter_map(opt).collect())
    }

    fn building_responses(&self, settlement: &str, street: &str) -> Result<Dict, PyError> {
        self.h.fail("responses")?;
        let found = self.h.place("responses", settlement, street);
        let records = found.map(|r| py(&r)).and_then(|r| r.into_dict().ok());
        Ok(records.unwrap_or_default())
    }

    fn street_checked_at(&self, settlement: &str, street: &str) -> Result<Option<String>, PyError> {
        self.h.fail("checked")?;
        Ok(self
            .h
            .place("checked", settlement, street)
            .and_then(|c| opt(&c)))
    }

    fn materialize_reference(&self, key: &Key) -> Result<(), PyError> {
        self.h.call(json!(["materialize", key]));
        self.h.fail("materialize")
    }

    fn group_lookup(&self) -> &FakeLookup {
        &self.lookup
    }

    fn monotonic(&self) -> f64 {
        *lock(&self.h.mono)
    }

    fn sleep(&self, seconds: f64) -> api::SleepFuture {
        let h = Arc::clone(&self.h);
        Box::pin(async move {
            h.call(json!(["sleep", seconds]));
            // The twin's sleeper task swallows its own errors (asyncio.wait, then gather).
            if h.advance(seconds).is_ok() {
                let nested = h.field("on_sleep");
                if nested.as_array().is_some_and(|n| !n.is_empty()) {
                    let results = run_steps(Arc::clone(&h), nested).await;
                    h.call(json!(["during", results]));
                }
            }
        })
    }

    fn run_store_work<'a, R: Send + 'static>(
        &'a self,
        work: StoreWork,
        f: Box<dyn FnOnce() -> R + Send + 'static>,
    ) -> api::Boxed<'a, Result<R, PyError>> {
        let h = Arc::clone(&self.h);
        let stopping = self.stopping();
        Box::pin(async move {
            if stopping {
                return Err(PyError::new("CancelledError", ""));
            }
            let name = work_name(work);
            h.call(json!(["work", name]));
            let result = f();
            let after = lock(&h.fields)
                .get_mut("after")
                .and_then(Json::as_object_mut)
                .and_then(|a| a.remove(name));
            if let Some(steps) = after.filter(|s| s.as_array().is_some_and(|s| !s.is_empty())) {
                let results = run_steps(Arc::clone(&h), steps).await;
                h.call(json!(["during", results]));
            }
            Ok(result)
        })
    }
}

fn work_name(work: StoreWork) -> &'static str {
    match work {
        StoreWork::KnownHouses => WORKS[0],
        StoreWork::Completion => WORKS[1],
        StoreWork::Materialize => WORKS[2],
        StoreWork::CaptureControls => WORKS[3],
    }
}

/// Leaves the pacer when dropped (`async with request_pacer():` cancelled), or through `leave`
/// when the block ends, whose error is what the block raises.
struct Paced<'a>(Option<&'a dyn RequestPacer>);

impl Paced<'_> {
    fn leave(mut self) -> Result<(), LookupError> {
        self.0.take().map_or(Ok(()), |p| p.exit_checked())
    }
}

impl Drop for Paced<'_> {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            p.exit();
        }
    }
}

impl FakeLookup {
    /// The next answer of the queue, after the eligibility check and inside the pacer.
    async fn answer(
        &self,
        eligible: Option<&group_lookup_rs::port::api::Eligible>,
        pacer: Option<&dyn RequestPacer>,
    ) -> Result<Json, LookupError> {
        let h = &self.0;
        let Some(answer) = h.pop("lookups") else {
            return Err(LookupError::Py(PyError::new(
                "RuntimeError",
                "no scripted lookup",
            )));
        };
        if answer.get("eligible") != Some(&Json::Bool(false)) {
            let allowed = eligible.is_none_or(|e| e());
            h.call(json!(["eligible", allowed]));
        }
        if answer.get("pace") != Some(&Json::Bool(false))
            && let Some(pacer) = pacer
        {
            pacer.enter().await?;
            let paced = Paced(Some(pacer));
            h.call(json!(["request"]));
            if let Some(during) = answer
                .get("during")
                .filter(|d| d.as_array().is_some_and(|d| !d.is_empty()))
            {
                let results = run_steps(Arc::clone(h), during.clone()).await;
                h.call(json!(["during", results]));
            }
            if answer.get("cancel") == Some(&Json::Bool(true)) {
                let frame = lock(&h.frames).last().cloned();
                if let Some(frame) = frame {
                    frame.notify_one();
                }
                std::future::pending::<()>().await;
            }
            paced.leave()?;
        }
        if let Some(statements) = answer.get("sql").and_then(Json::as_array) {
            let conn = open(&h.path)?;
            for statement in statements.iter().filter_map(Json::as_str) {
                run_sql(&conn, statement)?;
            }
        }
        match answer.get("raise").and_then(Json::as_str) {
            None => Ok(answer),
            Some("TimeoutError") => Err(LookupError::Timeout),
            Some("_NoExactMatch") => Err(LookupError::Lookup("_NoExactMatch", "no exact match")),
            Some("_LookupAborted") => Err(LookupError::Lookup("_LookupAborted", "aborted")),
            Some("GroupLookupError") => {
                Err(LookupError::Lookup("GroupLookupError", "lookup failed"))
            }
            Some("RuntimeError") => Err(LookupError::Py(PyError::new("RuntimeError", "scripted"))),
            Some(_) => Err(LookupError::Py(PyError::new("ValueError", "scripted"))),
        }
    }
}

impl GroupLookup for FakeLookup {
    fn discover_houses<'a>(
        &'a self,
        settlement: &'a str,
        street: &'a str,
        options: DiscoverOptions<'a>,
    ) -> api::Boxed<'a, Result<(PyInt, Vec<House>), LookupError>> {
        Box::pin(async move {
            let delay = options.request_delay_seconds;
            let entry = json!([
                "discover",
                SOURCE,
                settlement,
                street,
                delay,
                api::purpose()
            ]);
            self.0.call(entry);
            let answer = self.answer(options.eligible, options.request_pacer).await?;
            let houses = answer
                .get("houses")
                .cloned()
                .unwrap_or(json!({"street_id": 0, "houses": []}));
            let street_id = PyInt::Small(int_of(&houses["street_id"]).unwrap_or(0));
            let list = houses["houses"].as_array().cloned().unwrap_or_default();
            let house = |h: &Json| House {
                id: PyInt::Small(int_of(&h[0]).unwrap_or(0)),
                name: opt(&h[1]).unwrap_or_default(),
            };
            Ok((street_id, list.iter().map(house).collect()))
        })
    }

    fn resolve<'a>(
        &'a self,
        key: &'a Key,
        options: ResolveOptions<'a>,
    ) -> api::Boxed<'a, api::Found> {
        Box::pin(async move {
            let ids = options.verified_ids.as_ref().map(|(a, b)| {
                json!([
                    to_bridge(&PyValue::Int(a.clone())),
                    to_bridge(&PyValue::Int(b.clone()))
                ])
            });
            let refresh = options.refresh_after_seconds;
            let delay = options.request_delay_seconds;
            let entry = json!(["resolve", key, refresh, ids, delay, api::purpose()]);
            self.0.call(entry);
            let answer = self.answer(options.eligible, options.request_pacer).await?;
            let Some(hint) = answer.get("hint").filter(|h| !h.is_null()) else {
                return Ok(None);
            };
            let (group, checked_at) = (
                opt(&hint["group"]).unwrap_or_default(),
                opt(&hint["checked_at"]).unwrap_or_default(),
            );
            Ok(Some(match hint.get("manual") == Some(&Json::Bool(true)) {
                true => GroupHint::Manual(GroupOverride { group, checked_at }),
                false => GroupHint::Proxy { group, checked_at },
            }))
        })
    }
}

// ---------- steps ----------

fn cell(value: Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Integer(i) => json!(i),
        Value::Real(x) => to_bridge(&PyValue::Float(x)),
        Value::Text(t) => json!(t),
        Value::Blob(b) => json!([
            "blob",
            b.iter().map(|x| format!("{x:02x}")).collect::<String>()
        ]),
    }
}

/// `sqlite3.connect(path)`: the bundled SQLite of rusqlite turns foreign keys on by default,
/// CPython's does not.
fn open(path: &PathBuf) -> Result<rusqlite::Connection, PyError> {
    let conn = rusqlite::Connection::open(path).map_err(|e| py_sqlite::error(&e))?;
    conn.execute_batch("PRAGMA foreign_keys=OFF")
        .map_err(|e| py_sqlite::error(&e))?;
    Ok(conn)
}

/// `conn.execute(statement).fetchall()`.
fn run_sql(conn: &rusqlite::Connection, statement: &str) -> Result<Json, PyError> {
    let mut prepared = py_sqlite::prepare(conn, statement)?;
    let mut cursor = prepared.execute(&PyValue::List(Vec::new()))?;
    let mut rows = Vec::new();
    while let Some(row) = cursor.next_row()? {
        rows.push(Json::Array(row.into_iter().map(cell).collect()));
    }
    Ok(Json::Array(rows))
}

fn dump(path: &PathBuf) -> Result<Json, PyError> {
    let conn = open(path)?;
    let mut tables = Map::new();
    for name in TABLES {
        let exists = run_sql(
            &conn,
            &format!("SELECT 1 FROM sqlite_master WHERE type='table' AND name='{name}'"),
        )?;
        if exists.as_array().is_some_and(Vec::is_empty) {
            continue;
        }
        let columns = run_sql(&conn, &format!("PRAGMA table_info(\"{name}\")"))?;
        let count = columns.as_array().map_or(0, Vec::len);
        let order: Vec<String> = (1..=count).map(|i| i.to_string()).collect();
        let rows = run_sql(
            &conn,
            &format!("SELECT * FROM \"{name}\" ORDER BY {}", order.join(",")),
        )?;
        tables.insert(name.into(), rows);
    }
    Ok(Json::Object(tables))
}

fn decision(d: Option<api::Decision>) -> Json {
    d.map_or(Json::Null, |d| {
        let mut out = Map::new();
        out.insert("action".into(), json!(d.action));
        if let Some(seconds) = &d.seconds {
            out.insert("seconds".into(), to_bridge(seconds));
        }
        Json::Object(out)
    })
}

fn dict_json(d: Dict) -> Json {
    to_bridge(&PyValue::Dict(d))
}

fn error(e: &PyError) -> Json {
    json!({"error": [e.class, e.message]})
}

fn run_steps(h: Arc<Harness>, steps: Json) -> Boxed<'static, Json> {
    Box::pin(async move {
        let mut results = Vec::new();
        for step in steps.as_array().cloned().unwrap_or_default() {
            results.push(match run_step(Arc::clone(&h), step).await {
                Ok(value) => json!({"ok": value}),
                Err(e) => error(&e),
            });
        }
        Json::Array(results)
    })
}

/// Runs an async operation of a worker; a scripted cancellation raises `CancelledError` here.
async fn cancellable<T>(
    h: &Harness,
    work: impl Future<Output = Result<T, PyError>>,
) -> Result<T, PyError> {
    let frame = Arc::new(Notify::new());
    lock(&h.frames).push(Arc::clone(&frame));
    let outcome = tokio::select! {
        biased;
        out = work => out,
        () = frame.notified() => Err(PyError::new("CancelledError", "")),
    };
    lock(&h.frames).pop();
    outcome
}

fn new_worker(h: &Arc<Harness>) -> Result<Sweep, PyError> {
    let manager = Manager {
        h: Arc::clone(h),
        lookup: FakeLookup(Arc::clone(h)),
    };
    let weak: Weak<Harness> = Arc::downgrade(h);
    let (clock, tokens, timers) = (weak.clone(), weak.clone(), weak);
    let logs = Arc::clone(&h.logs);
    let options = api::Options {
        now: Arc::new(move || clock.upgrade().map_or(Naive(0), |h| *lock(&h.wall))),
        token: Arc::new(move || {
            let n = tokens
                .upgrade()
                .map_or(0, |h| h.counter.fetch_add(1, Ordering::SeqCst) + 1);
            format!("{n:032x}")
        }),
        timer: Arc::new(move |seconds| {
            let h = timers.upgrade();
            Box::pin(async move {
                let Some(h) = h else {
                    return;
                };
                h.call(json!(["timer", seconds]));
                let running = lock(&h.timers).clone();
                if let Some((count, limit, worker)) = running {
                    let _ = h.advance(seconds);
                    if count + 1 >= limit {
                        worker.set_closing(true);
                    }
                    *lock(&h.timers) = Some((count + 1, limit, worker));
                    return;
                }
                h.parked.fetch_add(1, Ordering::SeqCst);
                let _parked = Parked(Arc::clone(&h));
                std::future::pending::<()>().await;
            })
        }),
        log: Arc::new(move |message| lock(&logs).push(json!(["ERROR", message]))),
    };
    KyivGroupSweep::new(Arc::new(manager), Arc::clone(&h.db), options)
}

/// One runner parked in its wait (the twin's `parked`).
struct Parked(Arc<Harness>);

impl Drop for Parked {
    fn drop(&mut self) {
        self.0.parked.fetch_sub(1, Ordering::SeqCst);
    }
}

fn run_step(h: Arc<Harness>, step: Json) -> Boxed<'static, Result<Json, PyError>> {
    Box::pin(async move {
        let op = step[0].as_str().unwrap_or_default().to_string();
        let arg = |i: usize| step.get(i).cloned().unwrap_or(Json::Null);
        match op.as_str() {
            "worker" => {
                let worker = new_worker(&h)?;
                lock(&h.workers).insert(opt(&arg(1)).unwrap_or_default(), worker);
                return Ok(Json::Null);
            }
            "now" => {
                *lock(&h.wall) = aware(&arg(1)).unwrap_or(Naive(0));
                return Ok(Json::Null);
            }
            "clock" => {
                *lock(&h.mono) = number_of(&arg(1)).unwrap_or(0.0);
                return Ok(Json::Null);
            }
            "advance" => {
                return h
                    .advance(number_of(&arg(1)).unwrap_or(0.0))
                    .map(|()| Json::Null);
            }
            "set" => {
                let key = opt(&arg(1)).unwrap_or_default();
                lock(&h.fields).insert(key, arg(2));
                return Ok(Json::Null);
            }
            "sql" => {
                let conn = open(&h.path)?;
                return run_sql(&conn, arg(1).as_str().unwrap_or_default());
            }
            _ => {}
        }
        let name = opt(&arg(1)).unwrap_or_default();
        let worker = lock(&h.workers).get(&name).cloned();
        let w = worker.ok_or_else(|| PyError::new("LookupError", format!("no worker {name}")))?;
        Ok(match op.as_str() {
            "step" => decision(cancellable(&h, w.step()).await?),
            "drive" => {
                let (limit, stop) = (int_of(&arg(2)).unwrap_or(0), arg(3));
                let drive = async {
                    let mut decisions = Vec::new();
                    for _ in 0..limit {
                        let next = w.step().await?;
                        let done = next.as_ref().is_none_or(|d| {
                            stop.as_array()
                                .is_some_and(|s| s.contains(&json!(d.action)))
                        });
                        let seconds = match next.as_ref().and_then(|d| d.seconds.clone()) {
                            Some(PyValue::Int(ref i)) => i.saturating_i64() as f64,
                            Some(PyValue::Float(x)) => x,
                            _ => 0.0,
                        };
                        decisions.push(decision(next));
                        if done {
                            break;
                        }
                        h.advance(if seconds > 1.0 { seconds } else { 1.0 })?;
                    }
                    Ok(Json::Array(decisions))
                };
                cancellable(&h, drive).await?
            }
            "status" => to_bridge(&w.status()?),
            "coverage" => dict_json(w.coverage()?),
            "settings" => to_bridge(&w.settings()?.to_py()),
            "read" => dict_json(w.read_state()?),
            "adoptable" => dict_json(w.adoptable_owners()?),
            "claim" => {
                let (token, state) = w.claim()?;
                json!([token, dict_json(state)])
            }
            "release" => {
                let token = opt(&arg(2)).unwrap_or_default();
                let mut state = py(&arg(3)).into_dict().ok();
                w.release(&token, state.as_mut())?;
                Json::Null
            }
            "configure" => {
                let kwargs = arg(2);
                let value = |k: &str| kwargs.get(k).map_or(PyValue::Null, py);
                w.configure(&value("enabled"), &value("delay_seconds"))?;
                Json::Null
            }
            "controls_mode" => json!(w.controls_mode(arg(2).as_str().unwrap_or_default())?),
            "wake" => w.wake().map(|()| Json::Null)?,
            "wake_async" => w.wake_async().await.map(|()| Json::Null)?,
            "launch" => w.launch().await.map(|()| Json::Null)?,
            "shutdown" => {
                w.shutdown().await;
                Json::Null
            }
            "settle" => {
                let mut settled = false;
                for _ in 0..2000 {
                    if !w.running() || h.parked.load(Ordering::SeqCst) > 0 {
                        settled = true;
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                if !settled {
                    return Err(PyError::new("RuntimeError", "the runner did not settle"));
                }
                json!(w.running())
            }
            _ => {
                let limit = int_of(&arg(2)).unwrap_or(1);
                *lock(&h.timers) = Some((0, limit, Arc::clone(&w)));
                let ran = cancellable(&h, w.run()).await;
                *lock(&h.timers) = None;
                w.set_closing(false);
                ran.map(|()| Json::Null)?
            }
        })
    })
}

fn seed(path: &PathBuf, setup: &[Json]) -> Result<(), String> {
    let text = include_str!("schema.json");
    let schemas: Map<String, Json> = serde_json::from_str(text).unwrap_or_default();
    let conn = open(path).map_err(|e| format!("OSError: {}", e.message))?;
    for item in setup.iter().filter_map(Json::as_str) {
        let statements = match schemas.get(item).and_then(Json::as_array) {
            Some(list) => list
                .iter()
                .filter_map(Json::as_str)
                .map(str::to_string)
                .collect(),
            None => vec![item.to_string()],
        };
        for statement in statements {
            run_sql(&conn, &statement)
                .map_err(|e| format!("ValueError: harness: setup failed: {}", e.message))?;
        }
    }
    Ok(())
}

fn validate(case: &Json) -> Result<(Naive, f64), Malformed> {
    let map = dict(case)?;
    ok(keys_within(map, "setup now clock manager steps"))?;
    strs(map.get("setup").unwrap_or(&json!([])))?;
    for (key, value) in dict(map.get("manager").unwrap_or(&json!({})))? {
        check_field(key, value)?;
    }
    let now = aware(map.get("now").unwrap_or(&json!(NOW)))?;
    let mono = number_of(map.get("clock").unwrap_or(&json!(1000.0))).ok_or(Malformed)?;
    let steps = map.get("steps").cloned().unwrap_or(json!([]));
    check_steps(&steps, false)?;
    ok(steps.as_array().is_some_and(|s| !s.is_empty()))?;
    Ok((now, mono))
}

/// `script(case)`: the result of the case's steps (the twin documents it).
pub fn script(case: &Json) -> Result<Json, String> {
    let (now, mono) =
        validate(case).map_err(|Malformed| "TypeError: harness: malformed case".to_string())?;
    static FOLDERS: AtomicU64 = AtomicU64::new(0);
    let n = FOLDERS.fetch_add(1, Ordering::SeqCst);
    let folder =
        std::env::temp_dir().join(format!("kyiv-group-sweep-rs-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&folder).map_err(|e| format!("OSError: {e}"))?;
    let path = folder.join("sweep.db");
    let outcome = run_case(&path, case, now, mono);
    let _ = std::fs::remove_dir_all(&folder);
    outcome
}

fn run_case(path: &PathBuf, case: &Json, now: Naive, mono: f64) -> Result<Json, String> {
    let setup = case
        .get("setup")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    seed(path, &setup)?;
    let text = |e: PyError| format!("{}: {}", e.class, e.message);
    let db = Arc::new(Database::open(path, DEFAULT_SOURCE).map_err(text)?);
    let wall = Arc::new(Mutex::new(now));
    let counter = Arc::new(AtomicU64::new(0));
    let clock_wall = Arc::clone(&wall);
    let clock: Clock = Arc::new(move || {
        jiff::Timestamp::from_microsecond(lock(&clock_wall).unix_us())
            .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
    });
    let token_counter = Arc::clone(&counter);
    let tokens =
        Arc::new(move || format!("{:032x}", token_counter.fetch_add(1, Ordering::SeqCst) + 1));
    let coordination =
        StreetSweepCoordination::with_tokens(Arc::clone(&db), Some(clock), tokens).map_err(text)?;
    let mut fields = Map::new();
    fields.insert("source".into(), json!({"enabled": true, "adapter": "dtek"}));
    for (key, value) in case
        .get("manager")
        .and_then(Json::as_object)
        .cloned()
        .unwrap_or_default()
    {
        fields.insert(key, value);
    }
    let h = Arc::new(Harness {
        path: path.clone(),
        db: Arc::clone(&db),
        wall,
        mono: Mutex::new(mono),
        counter,
        coordination,
        fields: Mutex::new(fields),
        calls: Mutex::default(),
        logs: Arc::default(),
        workers: Mutex::default(),
        parked: AtomicUsize::new(0),
        timers: Mutex::new(None),
        frames: Mutex::default(),
    });
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build();
    let rt = rt.map_err(|e| format!("OSError: {e}"))?;
    let steps = case.get("steps").cloned().unwrap_or(json!([]));
    let results = rt.block_on(async {
        let results = run_steps(Arc::clone(&h), steps).await;
        let workers: Vec<Sweep> = lock(&h.workers).values().cloned().collect();
        for worker in workers {
            if worker.running() {
                worker.shutdown().await;
            }
        }
        results
    });
    lock(&h.workers).clear();
    let tables = dump(path).map_err(text)?;
    db.close();
    let calls = Json::Array(lock(&h.calls).clone());
    let logs = Json::Array(lock(&h.logs).clone());
    Ok(json!({"steps": results, "calls": calls, "logs": logs, "tables": tables}))
}
