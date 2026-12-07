//! The Rust API where the harness does not reach: the sweep over group-lookup-rs's own
//! `KyivGroupLookup` (the `GroupLookup` implementation rust/app uses) with the default seams
//! (wall clock, random tokens, tokio timers) on a multi-thread runtime, an `eligible()` error
//! raised once the lookup returns, and the default `run_store_work`. The recorded scripts
//! (tests/cases.rs, `diff`) prove the behaviour against the original.

use db_rs::port::api::Database;
use group_lookup_rs::port::api::{
    Env, KyivGroupLookup, Limits, LookupBody, LookupHttp, LookupRequest, LookupResponse,
    LookupSettings,
};
use indexmap::IndexMap;
use kyiv_group_sweep_rs::port::api::{
    Dict, GroupSweepManager, GroupSweepSettings, Key, KyivGroupSweep, KyivSource, Membership,
    Options, ProxyTask, SleepFuture, StoreWork, SweepContext, SweepJob, purpose,
};
use py_datetime::Naive;
use py_httpx::Headers;
use py_value::{PyError, PyValue};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use street_sweep_coordination_rs::port::api::StreetSweepCoordination;

const STREET: &str = "вул. Красицького";
const PASS: &str = "2026-11-10T23:59:00+00:00";

struct Body(Vec<u8>);

impl LookupBody for Body {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, (String, String)> {
        Ok((!self.0.is_empty()).then(|| std::mem::take(&mut self.0)))
    }
}

/// The proxy: one street with two houses, and the group of every house.
#[derive(Default)]
struct Proxy(Mutex<Vec<String>>);

impl LookupHttp for Proxy {
    type Body = Body;

    async fn get(&self, request: LookupRequest) -> Result<LookupResponse<Body>, (String, String)> {
        let url = request.url.clone();
        self.0
            .lock()
            .map_err(|e| ("PoisonError".into(), e.to_string()))?
            .push(url.clone());
        let body = if url.contains("/api/streets") {
            format!(r#"[{{"id": 449, "name": "{STREET}"}}]"#)
        } else if url.contains("/api/houses") {
            r#"[{"id": 19932, "name": "58"}, {"id": 19933, "name": "60"}]"#.to_string()
        } else {
            let (house, id) = match url.ends_with("house=58") {
                true => ("58", 19932),
                false => ("60", 19933),
            };
            format!(
                r#"{{"ok": true, "street": "{STREET}", "house": "{house}", "streetId": 449,
                "houseId": {id}, "group": 4, "subgroup": 1}}"#
            )
        };
        Ok(LookupResponse {
            status: 200,
            reason: None,
            headers: Headers::from_pairs(&[("Content-Type", "application/json")]),
            body: Body(body.into_bytes()),
        })
    }
}

/// The address service as far as the sweep reads it: one running `missing` job and one street.
struct Service {
    lookup: KyivGroupLookup<Proxy>,
    coordination: StreetSweepCoordination,
    tasks: Mutex<Vec<ProxyTask>>,
    clock: Mutex<f64>,
    stopping: AtomicBool,
    /// `street_covered` raises from this call on (`usize::MAX`: never).
    covered_fails_after: AtomicUsize,
    covered_calls: AtomicUsize,
    materialized: Mutex<Vec<Key>>,
}

impl GroupSweepManager for Service {
    type Lookup = KyivGroupLookup<Proxy>;

    fn source(&self) -> Option<KyivSource> {
        Some(KyivSource {
            enabled: true,
            adapter: "dtek".into(),
        })
    }

    fn settings(&self) -> GroupSweepSettings {
        GroupSweepSettings {
            group_lookup_enabled: true,
            street_sweep_startup_delay: 0.0,
        }
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    fn backfill_pending(&self) -> bool {
        false
    }

    fn sweep_enabled(&self) -> bool {
        true
    }

    fn jobs(&self) -> Result<IndexMap<String, SweepJob>, PyError> {
        let job = SweepJob {
            mode: "missing".into(),
            state: "running".into(),
            paused_reason: None,
            generation: 1,
            pass_started_at: Some(PASS.into()),
            last_pass: None,
            next_pass_at: None,
        };
        Ok([("missing".to_string(), job)].into_iter().collect())
    }

    fn params(&self, job: &SweepJob, _now: Naive) -> Result<SweepContext, PyError> {
        Ok(SweepContext {
            mode: job.mode.clone(),
            generation: job.generation,
            pass: job.pass_started_at.clone(),
            receipt_after: PASS.into(),
        })
    }

    fn proxy_task(&self) -> Result<Option<ProxyTask>, PyError> {
        Ok(self.tasks.lock().map_or(None, |mut t| t.pop()))
    }

    fn coordination(&self) -> &StreetSweepCoordination {
        &self.coordination
    }

    fn catalog_membership(&self) -> Result<Option<Membership>, PyError> {
        let keys = [(String::new(), STREET.to_string())].into_iter().collect();
        Ok(Some(Membership { keys: Some(keys) }))
    }

    fn street_covered(&self, _settlement: &str, _street: &str) -> Result<bool, PyError> {
        let call = self.covered_calls.fetch_add(1, Ordering::SeqCst);
        match call >= self.covered_fails_after.load(Ordering::SeqCst) {
            true => Err(PyError::new("OperationalError", "database is locked")),
            false => Ok(false),
        }
    }

    fn cached_building_keys(&self, _: &str, _: &str) -> Result<Vec<String>, PyError> {
        Ok(Vec::new())
    }

    fn building_responses(&self, _: &str, _: &str) -> Result<Dict, PyError> {
        Ok(Dict::new())
    }

    fn street_checked_at(&self, _: &str, _: &str) -> Result<Option<String>, PyError> {
        Ok(None)
    }

    fn materialize_reference(&self, key: &Key) -> Result<(), PyError> {
        self.materialized
            .lock()
            .map(|mut m| m.push(key.clone()))
            .map_err(|_| PyError::new("RuntimeError", "poisoned"))
    }

    fn group_lookup(&self) -> &Self::Lookup {
        &self.lookup
    }

    fn monotonic(&self) -> f64 {
        self.clock.lock().map_or(0.0, |c| *c)
    }

    fn sleep(&self, seconds: f64) -> SleepFuture {
        if let Ok(mut clock) = self.clock.lock() {
            *clock += seconds;
        }
        Box::pin(async {})
    }
}

fn service(name: &str, fails_after: usize) -> (Arc<Service>, Arc<Database>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "kyiv-group-sweep-rs-api-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("folder");
    let db = Arc::new(Database::open(dir.join("sweep.db"), "dtek-kyiv").expect("db"));
    // The address service's tables the sweep reads (app/address_db.py, app/integration_db.py).
    let tables = "CREATE TABLE address_subscriptions (source_id TEXT, settlement TEXT, street TEXT, building TEXT);
        CREATE TABLE integration_addresses (source_id TEXT, settlement TEXT, street TEXT, building TEXT);";
    db.transaction(|conn| {
        conn.execute_batch(tables)
            .map_err(db_rs::port::api::sqlite_error)
    })
    .expect("tables");
    let env = Env {
        limits: Limits {
            request_interval: 0.0,
            ..Limits::default()
        },
        ..Env::default()
    };
    let lookup = KyivGroupLookup::new(
        Arc::clone(&db),
        LookupSettings::default(),
        Proxy::default(),
        env,
    )
    .expect("lookup");
    let coordination = StreetSweepCoordination::new(Arc::clone(&db), None).expect("coordination");
    let task = ProxyTask {
        mode: "missing".into(),
        generation: 1,
        pass_started_at: PASS.into(),
        settlement: String::new(),
        street: STREET.into(),
        token: None,
    };
    let service = Service {
        lookup,
        coordination,
        tasks: Mutex::new(vec![task]),
        clock: Mutex::new(1000.0),
        stopping: AtomicBool::new(false),
        covered_fails_after: AtomicUsize::new(fails_after),
        covered_calls: AtomicUsize::new(0),
        materialized: Mutex::default(),
    };
    (Arc::new(service), db, dir)
}

fn action(decision: &Option<kyiv_group_sweep_rs::port::api::Decision>) -> &'static str {
    decision.as_ref().map_or("none", |d| d.action)
}

#[test]
fn a_street_through_group_lookup_rs_on_a_multi_thread_runtime() {
    let (service, db, dir) = service("street", usize::MAX);
    let sweep = KyivGroupSweep::new(Arc::clone(&service), Arc::clone(&db), Options::default())
        .expect("sweep");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_time()
        .build()
        .expect("runtime");
    let worker = Arc::clone(&sweep);
    // The step futures are Send: rust/app can spawn them.
    let task = rt.spawn(async move {
        let mut actions = Vec::new();
        for _ in 0..6 {
            let decision = worker.step().await.map_err(|e| e.to_string())?;
            actions.push(action(&decision));
            if action(&decision) == "street_finished" {
                break;
            }
        }
        Ok::<_, String>(actions)
    });
    let actions = rt.block_on(task).expect("join").expect("steps");
    assert_eq!(
        actions,
        [
            "discovered",
            "house_checked",
            "house_checked",
            "street_finished"
        ]
    );
    let materialized = service
        .materialized
        .lock()
        .map(|m| m.clone())
        .unwrap_or_default();
    assert_eq!(
        materialized
            .iter()
            .map(|k| k[3].as_str())
            .collect::<Vec<_>>(),
        ["58", "60"]
    );
    let state = sweep.read_state().expect("state");
    assert_eq!(
        state["groups_found"],
        PyValue::Int(py_value::PyInt::Small(2))
    );
    assert_eq!(purpose(), None);
    let receipts = db
        .read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM address_sweep_completed_tasks WHERE succeeded=1",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map_err(db_rs::port::api::sqlite_error)
        })
        .expect("receipts");
    assert_eq!(receipts, 1);
    db.close();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_eligible_error_is_raised_once_the_lookup_returns() {
    // `street_covered` raises from its third call on, inside the checks around the discovery:
    // the step backs off and logs, as the original does when `eligible()` raises.
    let (service, db, dir) = service("eligible", 2);
    let logged = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&logged);
    let options = Options {
        log: Arc::new(move |m| log.lock().map(|mut l| l.push(m.to_string())).unwrap_or(())),
        ..Options::default()
    };
    let sweep = KyivGroupSweep::new(Arc::clone(&service), Arc::clone(&db), options).expect("sweep");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("runtime");
    let decision = rt.block_on(sweep.step()).expect("step");
    let decision = decision.expect("a decision");
    assert_eq!(
        (decision.action, decision.seconds),
        ("wait", Some(PyValue::Int(py_value::PyInt::Small(60))))
    );
    assert_eq!(
        logged.lock().map(|l| l.clone()).unwrap_or_default(),
        ["Не вдалося оновити довідкові черги Києва"]
    );
    let state = sweep.read_state().expect("state");
    assert_eq!(state["phase"], PyValue::Str("backoff".into()));
    db.close();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn store_work_is_cancelled_while_the_service_stops() {
    let (service, db, dir) = service("stopping", usize::MAX);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let work = Box::new(|| 5);
    assert_eq!(
        rt.block_on(service.run_store_work(StoreWork::Completion, work))
            .map_err(|e| e.class),
        Ok(5)
    );
    service.stopping.store(true, Ordering::SeqCst);
    let work = Box::new(|| 5);
    let cancelled = rt.block_on(service.run_store_work(StoreWork::Completion, work));
    assert_eq!(cancelled.map_err(|e| e.class), Err("CancelledError"));
    db.close();
    let _ = std::fs::remove_dir_all(&dir);
}
