//! The production wiring of the service, which the recorded cases reach only through the
//! harness's seams: the sweeps (`attach_sweeps`) over the default seams on a multi-thread runtime
//! (their futures are `Send`), their weak hold on the service, and the production client factory
//! (`ProviderClients`) without a shared browser pool. Nothing here opens a connection.

use address_service_rs::port::api::{
    AddressClient, AddressService, Env, Parent, Parts, ProviderClient, ProviderClients, RefsFn,
};
use config_rs::port::api::Settings;
use db_rs::port::api::Database;
use group_lookup_rs::port::api::{
    KyivGroupLookup, LookupBody, LookupHttp, LookupRequest, LookupResponse, LookupSettings,
};
use indexmap::IndexMap;
use py_value::PyValue;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The YASNO proxy is never asked here.
struct NoHttp;

struct NoBody;

impl LookupBody for NoBody {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, (String, String)> {
        Ok(None)
    }
}

impl LookupHttp for NoHttp {
    type Body = NoBody;

    async fn get(&self, _: LookupRequest) -> Result<LookupResponse<NoBody>, (String, String)> {
        Err(("ConnectError".into(), "no network in the tests".into()))
    }
}

fn folder(name: &str) -> PathBuf {
    let stamp = jiff::Timestamp::now().as_nanosecond();
    let path = std::env::temp_dir().join(format!(
        "address-service-{name}-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).expect("temporary folder");
    path
}

fn settings() -> Settings {
    let vars: HashMap<String, String> = HashMap::new();
    let mut settings = Settings::from_vars(&vars, Path::new(".")).expect("default settings");
    settings.street_sweep_enabled = true;
    settings
}

type Lookup = KyivGroupLookup<NoHttp>;

fn service(path: &Path) -> (Arc<AddressService>, Arc<Lookup>, Arc<Database>) {
    service_with_env(path, Env::default())
}

fn service_with_env(path: &Path, env: Env) -> (Arc<AddressService>, Arc<Lookup>, Arc<Database>) {
    let db = Arc::new(Database::open(path.join("dtek.db"), "dtek-kyiv").expect("database"));
    let sources: IndexMap<_, _> = sources_rs::port::api::builtin_sources()
        .into_iter()
        .map(|s| (s.id.clone(), s))
        .collect();
    let parent = Arc::new(Parent::new(Arc::clone(&db), sources, "dtek-kyiv"));
    let lookup_env = group_lookup_rs::port::api::Env::default();
    let lookup = KyivGroupLookup::new(
        Arc::clone(&db),
        LookupSettings::default(),
        NoHttp,
        lookup_env,
    );
    let lookup = Arc::new(lookup.expect("lookup tables"));
    let parts = Parts {
        clients: IndexMap::new(),
        factory: Arc::new(ProviderClients {
            project_root: PathBuf::from("."),
            ..ProviderClients::default()
        }),
        group_lookup: Arc::clone(&lookup) as Arc<dyn address_service_rs::port::api::GroupResolver>,
        env,
        integration_env: integration_db_rs::port::api::Env::default(),
    };
    let service = AddressService::new(parent, settings(), parts).expect("service");
    (service, lookup, db)
}

static NULL: PyValue = PyValue::Null;

fn field<'a>(value: &'a PyValue, key: &str) -> &'a PyValue {
    match value {
        PyValue::Dict(map) => map.get(key).unwrap_or(&NULL),
        _ => &NULL,
    }
}

#[test]
fn sweeps_run_with_the_default_seams_on_a_multi_thread_runtime() {
    let path = folder("sweeps");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let (service, lookup, db) = service(&path);
        let sweeps = service
            .attach_sweeps(lookup, Default::default(), Default::default())
            .expect("sweeps");
        let street = Arc::clone(&sweeps.street);
        let step = tokio::spawn(async move { street.step("dtek-kyiv").await });
        assert_eq!(step.await.expect("task").expect("step"), None);
        let overview = sweeps.street.overview().expect("overview");
        assert_eq!(field(&overview, "enabled"), &PyValue::Bool(true));
        let group = Arc::clone(&sweeps.group);
        let settings = tokio::spawn(async move { group.settings() })
            .await
            .expect("task");
        assert!(settings.expect("settings").enabled);
        let (patch, restart) = (Default::default(), PyValue::Bool(false));
        let started = sweeps
            .street
            .start("dtek-kyiv", "missing", &patch, &restart)
            .await;
        let started = started.expect("a missing job starts");
        assert_eq!(
            field(field(field(&started, "jobs"), "missing"), "state"),
            &PyValue::Str("running".into())
        );
        service.start().await.expect("start");
        service.stop().await.expect("stop");
        db.close();
    });
    drop(runtime);
    let _ = std::fs::remove_dir_all(&path);
}

#[test]
fn the_sweeps_hold_the_service_weakly() {
    let path = folder("weak");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let (service, lookup, db) = service(&path);
        let sweeps = service
            .attach_sweeps(lookup, Default::default(), Default::default())
            .expect("sweeps");
        let weak = Arc::downgrade(&service);
        drop(service);
        // No reference cycle: the service is gone although its sweeps are still held here.
        assert!(weak.upgrade().is_none());
        let overview = sweeps.street.overview().expect("overview");
        assert_eq!(field(&overview, "sources"), &PyValue::List(Vec::new()));
        let (patch, restart) = (Default::default(), PyValue::Bool(false));
        let refused = sweeps
            .street
            .start("dtek-kyiv", "missing", &patch, &restart)
            .await;
        assert!(refused.is_err());
        db.close();
    });
    drop(runtime);
    let _ = std::fs::remove_dir_all(&path);
}

#[test]
fn the_production_factory_builds_each_kind_from_the_source_settings() {
    let factory = ProviderClients {
        project_root: PathBuf::from("."),
        ..ProviderClients::default()
    };
    let sources = sources_rs::port::api::builtin_sources();
    let source = |id: &str| {
        sources
            .iter()
            .find(|s| s.id == id)
            .expect("builtin")
            .clone()
    };
    let refs: RefsFn = Arc::new(|_: &str, _: &str| Ok(Some(vec!["17".to_string()])));
    let kyiv = source("dtek-kyiv-oblast");
    match factory.build(&kyiv, &settings(), Arc::clone(&refs)) {
        Ok(ProviderClient::Dtek(client)) => {
            assert_eq!(client.settings().source_url, kyiv.url);
            assert!(Arc::ptr_eq(
                &client.fetcher().settings.get(),
                &client.settings()
            ));
            assert!(!client.using_proxy());
            // `client.settings = s; _apply_settings_to_fetcher(client._fetcher, s)`.
            let edited = Arc::new(Settings {
                proxy_host: "10.1.2.3".into(),
                ..settings()
            });
            let dynamic: Arc<dyn AddressClient> = client.clone();
            dynamic.set_settings(Arc::clone(&edited));
            let [own, fetcher] = dynamic.settings();
            assert!(own.is_some_and(|s| Arc::ptr_eq(&s, &edited)));
            assert!(fetcher.is_some_and(|s| Arc::ptr_eq(&s, &edited)));
            assert_eq!(client.fetcher().settings.get().proxy_host, "10.1.2.3");
        }
        _ => panic!("dtek-kyiv-oblast is a DTEK client"),
    }
    let mykolaiv = source("mykolaiv");
    match factory.build(&mykolaiv, &settings(), Arc::clone(&refs)) {
        Ok(ProviderClient::Regional(client)) => {
            assert_eq!(client.provider.class_name(), "MykolaivAddressClient");
            assert_eq!(client.source_id, "mykolaiv");
            assert_eq!(client.settings.get().source_url, mykolaiv.url);
            assert_eq!(client.settings.get().fetcher, "http");
            let edited = Arc::new(Settings {
                proxy_host: "10.1.2.3".into(),
                ..(*client.settings.get()).clone()
            });
            let dynamic: Arc<dyn AddressClient> = client.clone();
            dynamic.set_settings(Arc::clone(&edited));
            let [own, fetcher] = dynamic.settings();
            assert!(own.is_some_and(|s| Arc::ptr_eq(&s, &edited)));
            assert!(fetcher.is_none(), "a regional client has no _fetcher");
            assert_eq!(client.settings.get().proxy_host, "10.1.2.3");
        }
        _ => panic!("mykolaiv is a regional client"),
    }
    let mut broken = settings();
    broken.request_timeout = -1.0;
    match factory.build(&kyiv, &broken, refs) {
        Err(error) => assert_eq!(error.class, "ValueError"),
        Ok(_) => panic!("settings_for checks the settings again"),
    }
}

struct ScriptedClient {
    catalog: PyValue,
    raw: std::sync::Mutex<PyValue>,
    context: PyValue,
    lookups: std::sync::atomic::AtomicUsize,
    offline: std::sync::atomic::AtomicBool,
    refusal: std::sync::atomic::AtomicBool,
}

impl ScriptedClient {
    fn new(street: &str, buildings: &[&str], group: &str) -> Self {
        let catalog = PyValue::Dict(IndexMap::from([(
            String::new(),
            PyValue::List(vec![PyValue::Str(street.into())]),
        )]));
        let raw = raw_houses_py(buildings, group);
        let preset = py_value::loads(
            r#"{"days":{"1":"Понеділок"},"days_mini":{"1":"Пн"},"sch_names":{"GPV1.1":"Черга 1.1","GPV2.1":"Черга 2.1","GPV5.1":"Черга 5.1"},"time_zone":{"1":["01-02","01:00","02:00"]},"time_type":{"yes":"Світло є","no":"Світла немає"},"data":{"GPV1.1":{"1":{"1":"yes","2":"no"}},"GPV2.1":{"1":{"1":"yes","2":"no"}},"GPV5.1":{"1":{"1":"yes","2":"no"}}},"updateFact":"20.11.2026 06:50"}"#,
        )
        .expect("preset json");
        let fact = py_value::loads(
            r#"{"data":{"1795125600":{"GPV1.1":{"1":"yes","2":"no"},"GPV2.1":{"1":"yes","2":"no"},"GPV5.1":{"1":"yes","2":"no"}}},"update":"20.11.2026 06:50","today":1795125600}"#,
        )
        .expect("fact json");
        let context = PyValue::Dict(IndexMap::from([
            ("preset".into(), preset),
            ("fact".into(), fact),
            ("messages".into(), PyValue::Dict(IndexMap::new())),
            (
                "flags".into(),
                PyValue::Dict(IndexMap::from([(
                    "showCurOutage".into(),
                    PyValue::Bool(true),
                )])),
            ),
        ]));
        Self {
            catalog,
            raw: std::sync::Mutex::new(raw),
            context,
            lookups: std::sync::atomic::AtomicUsize::new(0),
            offline: std::sync::atomic::AtomicBool::new(false),
            refusal: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

fn raw_houses_py(buildings: &[&str], group: &str) -> PyValue {
    let mut data = IndexMap::new();
    for b in buildings {
        data.insert(
            (*b).to_string(),
            PyValue::Dict(IndexMap::from([
                ("type".into(), PyValue::Str(String::new())),
                ("sub_type".into(), PyValue::Str(String::new())),
                ("start_date".into(), PyValue::Str(String::new())),
                ("end_date".into(), PyValue::Str(String::new())),
                (
                    "sub_type_reason".into(),
                    PyValue::List(vec![PyValue::Str(group.into())]),
                ),
                ("voluntarily".into(), PyValue::Null),
                ("cek".into(), PyValue::Null),
            ])),
        );
    }
    PyValue::Dict(IndexMap::from([
        ("result".into(), PyValue::Bool(true)),
        ("data".into(), PyValue::Dict(data)),
        ("showCurOutageParam".into(), PyValue::Bool(true)),
        ("showCurSchedule".into(), PyValue::Bool(true)),
        (
            "updateTimestamp".into(),
            PyValue::Str("11:32 20.11.2026".into()),
        ),
    ]))
}

impl AddressClient for ScriptedClient {
    fn catalog(
        &self,
    ) -> address_service_rs::port::api::BoxFuture<
        '_,
        Result<PyValue, address_service_rs::port::api::Error>,
    > {
        let cat = self.catalog.clone();
        Box::pin(async move { Ok(cat) })
    }

    fn lookup<'a>(
        &'a self,
        settlement: &'a str,
        street: &'a str,
        _: address_service_rs::port::api::LookupOptions,
    ) -> address_service_rs::port::api::BoxFuture<
        'a,
        Result<address_service_rs::port::api::Answer, address_service_rs::port::api::Error>,
    > {
        self.lookups
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.refusal.load(std::sync::atomic::Ordering::SeqCst) {
            return Box::pin(async {
                let mut e = address_service_rs::port::api::Error::new("FetchError", "HTTP 403");
                e.kind = Some("http_refusal");
                Err(e)
            });
        }
        if self.offline.load(std::sync::atomic::Ordering::SeqCst) {
            return Box::pin(async {
                Err(address_service_rs::port::api::Error::new(
                    "FetchError",
                    "HTTP 503",
                ))
            });
        }
        let raw = self.raw.lock().expect("raw").clone();
        let context = self.context.clone();
        let request_data = PyValue::List(vec![
            PyValue::Dict(IndexMap::from([
                ("name".into(), PyValue::Str("city".into())),
                ("value".into(), PyValue::Str(settlement.into())),
            ])),
            PyValue::Dict(IndexMap::from([
                ("name".into(), PyValue::Str("street".into())),
                ("value".into(), PyValue::Str(street.into())),
            ])),
        ]);
        Box::pin(async move {
            Ok(address_service_rs::port::api::Answer {
                raw,
                context,
                fetched_at: Some(address_service_rs::port::api::Fetched::Time(
                    jiff::Timestamp::now(),
                )),
                request_data,
                invalid_json: false,
            })
        })
    }

    fn aclose(
        &self,
    ) -> address_service_rs::port::api::BoxFuture<
        '_,
        Result<(), address_service_rs::port::api::Error>,
    > {
        Box::pin(async move { Ok(()) })
    }
}

#[test]
fn subscriptions_only_f1_f2_f3_and_f5_blocking_offload_work_on_multi_thread_runtime() {
    let path = folder("subonly-f1-f2-f3-f5");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let street = "вул. Виговського Івана";
        let db = Arc::new(Database::open(path.join("dtek.db"), "dtek-kyiv").expect("db"));
        let sources: IndexMap<_, _> = sources_rs::port::api::builtin_sources()
            .into_iter()
            .map(|s| (s.id.clone(), s))
            .collect();
        let parent = Arc::new(Parent::new(Arc::clone(&db), sources, "dtek-kyiv"));
        let lookup = Arc::new(
            KyivGroupLookup::new(
                Arc::clone(&db),
                LookupSettings::default(),
                NoHttp,
                group_lookup_rs::port::api::Env::default(),
            )
            .expect("lookup"),
        );
        let client = Arc::new(ScriptedClient::new(street, &["1", "6"], "GPV2.1"));
        let mut clients: IndexMap<String, Arc<dyn AddressClient>> = IndexMap::new();
        clients.insert(
            "dtek-kyiv".into(),
            Arc::clone(&client) as Arc<dyn AddressClient>,
        );
        let vars: HashMap<String, String> = HashMap::new();
        let mut cfg = Settings::from_vars(&vars, Path::new(".")).expect("settings");
        cfg.address_subscriptions_only = true;
        cfg.street_sweep_enabled = false;
        cfg.group_lookup_enabled = true;
        cfg.address_min_delay = 0.0;
        cfg.address_refresh_interval = 3600.0;
        let parts = Parts {
            clients,
            factory: Arc::new(ProviderClients {
                project_root: PathBuf::from("."),
                ..ProviderClients::default()
            }),
            group_lookup: Arc::clone(&lookup) as Arc<dyn address_service_rs::port::api::GroupResolver>,
            env: Env::default(), // offload_store_work = true (F5!)
            integration_env: integration_db_rs::port::api::Env::default(),
        };
        assert!(parts.env.offload_store_work);
        let svc = AddressService::new(parent, cfg, parts).expect("service");
        let cat = db_rs::port::api::Catalog::normalize(&PyValue::Dict(IndexMap::from([
            ("streets".into(), PyValue::List(vec![PyValue::Str(street.into())])),
            (
                "address_catalog".into(),
                PyValue::List(vec![PyValue::Str(street.into())]),
            ),
        ])))
        .expect("catalog");
        svc.parent
            .database("dtek-kyiv")
            .expect("db")
            .save_catalog(&cat, None)
            .expect("save catalog");

        // F2: Insert unconfirmed reference candidate "8" into address_group_lookup_cache.
        db.transaction(|conn| {
            conn.execute(
                "INSERT INTO address_group_lookup_cache \
                 (source_id,settlement,street,building,group_code,checked_at,expires_at,last_attempted_at,next_allowed_at) \
                 VALUES ('dtek-kyiv',?,?,'8','GPV1.1','2026-11-20T07:00:00+00:00','2099-12-20T07:00:00+00:00','2026-11-20T07:00:00+00:00','2026-11-20T07:00:00+00:00')",
                ["", street],
            )
            .map_err(db_rs::port::api::sqlite_error)?;
            Ok(())
        })
        .expect("seed reference");

        let houses = svc
            .street_buildings("dtek-kyiv", "", street)
            .await
            .expect("street_buildings");
        assert_eq!(houses, vec!["1".to_string(), "6".to_string()]);
        assert_eq!(
            svc.discovered_building_state("dtek-kyiv", "", street, "8")
                .await
                .expect("unconfirmed returns None, not 503"),
            None
        );

        // F1: discover_building_for_subscription reuses the picker request (0 extra lookups)
        // and persist_discovered_subscription persists only "6" under source_lock.
        let rec = svc
            .discover_building_for_subscription("dtek-kyiv", "", street, "6")
            .await
            .expect("discover 6")
            .expect("6 confirmed");
        assert_eq!(client.lookups.load(std::sync::atomic::Ordering::SeqCst), 1);
        let sub = svc
            .store("dtek-kyiv")
            .expect("store")
            .upsert_subscription("", street, "6", "Home", true)
            .expect("upsert");
        let phys_id = match sub.get("id") {
            Some(PyValue::Int(py_value::PyInt::Small(id))) => *id,
            other => panic!("expected int id, got {other:?}"),
        };
        svc.persist_discovered_subscription("dtek-kyiv", phys_id, &rec)
            .await
            .expect("persist");
        let heads = svc
            .store("dtek-kyiv")
            .expect("store")
            .building_responses("", street)
            .expect("heads");
        assert_eq!(heads.keys().cloned().collect::<Vec<_>>(), vec!["6".to_string()]);

        // F3a: unknown building "99" on a 0-subscriber street returns UnknownBuilding, not TemporaryAddressUnavailable.
        let street_empty = "вул. Нова";
        let cat2 = db_rs::port::api::Catalog::normalize(&PyValue::Dict(IndexMap::from([
            (
                "streets".into(),
                PyValue::List(vec![PyValue::Str(street.into()), PyValue::Str(street_empty.into())]),
            ),
            (
                "address_catalog".into(),
                PyValue::List(vec![PyValue::Str(street.into()), PyValue::Str(street_empty.into())]),
            ),
        ])))
        .expect("cat2");
        svc.parent
            .database("dtek-kyiv")
            .expect("db")
            .save_catalog(&cat2, None)
            .expect("save cat2");
        let err = svc
            .subscribe("dtek-kyiv", "", street_empty, "99", "")
            .await
            .expect_err("unknown building must fail");
        assert_eq!(err.class, "UnknownBuilding");

        // F3b: migrated fresh street cache without building head for "1" still allows subscribing to "1".
        let raw_all = raw_houses_py(&["1", "6"], "GPV2.1");
        svc.store("dtek-kyiv")
            .expect("store")
            .save_street_response(
                "",
                street,
                &raw_all,
                Some(db_rs::port::api::ObservedAt::Time(jiff::Timestamp::now())),
                &PyValue::Dict(IndexMap::new()),
                Some(&["6".to_string()]),
            )
            .expect("legacy fresh cache");
        let detail = svc
            .subscribe("dtek-kyiv", "", street, "1", "Migrated")
            .await
            .expect("subscribe 1 from migrated fresh street cache");
        assert!(detail.get("snapshot").is_some_and(|v| !matches!(v, PyValue::Null)));

        // F5: poll_once and maintain_feed_once succeed cleanly on multi-thread runtime with offload enabled.
        let _ = svc.poll_once().await.expect("poll_once");
        svc.maintain_feed_once(true).await.expect("maintain_feed_once");
        svc.stop().await.expect("stop");
        db.close();
    });
    drop(runtime);
    let _ = std::fs::remove_dir_all(&path);
}

#[test]
fn provider_pause_and_gradual_recovery_share_the_manual_and_automatic_budget() {
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
    let path = folder("recovery");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let time = Arc::new(AtomicU64::new(1000));
        let clock = time.clone();
        let timer = time.clone();
        let env = Env {
            clock: Arc::new(move || clock.load(SeqCst) as f64),
            sleep: Arc::new(move |seconds| {
                timer.fetch_add(seconds as u64, SeqCst);
                Box::pin(async {})
            }),
            ..Env::default()
        };
        let (svc, _, db) = service_with_env(&path, env);
        let mut cfg = settings();
        cfg.address_min_delay = 1.0;
        cfg.address_refresh_interval = 0.0;
        cfg.retry_backoff_max = 300.0;
        cfg.group_lookup_enabled = false;
        cfg.street_sweep_enabled = false;
        svc.set_settings(cfg);
        let id = "dtek-kyiv";
        let street = "вул. А";
        let client = add_street(&svc, id, street);
        client.offline.store(true, SeqCst);
        for (step, pause) in [60, 120, 240, 300, 300].into_iter().enumerate() {
            svc.poll_once().await.unwrap();
            assert_eq!(svc.paused_for(id), pause as f64);
            for (error, deferred) in [
                (
                    "Постачальник тимчасово не відповідає; перевірку адреси відкладено",
                    true,
                ),
                ("Адресний запит постачальника не вдався (HTTP 403)", false),
            ] {
                let health = address_service_rs::port::api::Health {
                    enabled: true,
                    archived: false,
                    last_error: Some(error),
                    connection: None,
                };
                let status = svc
                    .polling_health(id, "", street, &IndexMap::new(), &health)
                    .unwrap();
                assert_eq!(
                    status["reason_code"],
                    PyValue::Str("provider_backoff".into())
                );
                assert_eq!(
                    status.get("check_deferred").is_some_and(PyValue::truthy),
                    deferred
                );
            }
            assert_eq!(svc.paused_for("dtek-kyiv-oblast"), 0.0);
            time.fetch_add(pause - 1, SeqCst);
            let _ = svc.refresh_subscription(id, 1).await;
            svc.poll_once().await.unwrap();
            assert_eq!(client.lookups.load(SeqCst), step + 1);
            assert_eq!(svc.paused_for(id), 1.0);
            time.fetch_add(1, SeqCst);
        }
        client.offline.store(false, SeqCst);
        svc.poll_once().await.unwrap();
        for delay in [10, 10, 10, 5, 5, 5, 5, 5, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1] {
            let start = time.load(SeqCst);
            svc.refresh_subscription(id, 1)
                .await
                .expect("successful refresh");
            assert_eq!(time.load(SeqCst) - start, delay);
        }
        assert_eq!(client.lookups.load(SeqCst), 25);
        svc.stop().await.unwrap();
        db.close();
    });
    drop(runtime);
    let _ = std::fs::remove_dir_all(&path);
}

fn add_street(svc: &AddressService, id: &str, street: &str) -> Arc<ScriptedClient> {
    let client = Arc::new(ScriptedClient::new(street, &["1"], "GPV2.1"));
    svc.set_client(id, client.clone());
    let catalog = db_rs::port::api::Catalog::normalize(&PyValue::Dict(IndexMap::from([
        (
            "streets".into(),
            PyValue::List(vec![PyValue::Str(street.into())]),
        ),
        (
            "address_catalog".into(),
            PyValue::List(vec![PyValue::Str(street.into())]),
        ),
    ])))
    .expect("catalog");
    svc.parent
        .database(id)
        .unwrap()
        .save_catalog(&catalog, None)
        .unwrap();
    svc.store(id)
        .unwrap()
        .upsert_subscription("", street, "1", "", true)
        .unwrap();
    client
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_refusals_add_half_a_second_to_recovery_only_after_an_hour() {
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
    let path = folder("adaptive");
    let time = Arc::new(AtomicU64::new(0));
    let clock = time.clone();
    let timer = time.clone();
    let env = Env {
        clock: Arc::new(move || clock.load(SeqCst) as f64 / 1000.0),
        sleep: Arc::new(move |seconds| {
            timer.fetch_add((seconds * 1000.0).round() as u64, SeqCst);
            Box::pin(async {})
        }),
        ..Env::default()
    };
    let (svc, _, db) = service_with_env(&path, env);
    let mut cfg = settings();
    cfg.street_sweep_enabled = false;
    cfg.group_lookup_enabled = false;
    cfg.address_refresh_interval = 300.0;
    svc.set_settings(cfg);
    let id = "dtek-kyiv";
    let client = add_street(&svc, id, "вул. А");
    svc.poll_once().await.unwrap();
    for i in 1..=40 {
        time.store(i * 90_000, SeqCst);
        client.refusal.store(i % 5 == 4, SeqCst);
        let _ = svc.refresh_subscription(id, 1).await;
        if i % 5 == 4 {
            assert_eq!(svc.paused_for(id), 60.0);
        }
        if i == 35 || i == 40 {
            svc.refresh_subscription(id, 1).await.unwrap();
            assert_eq!(
                time.load(SeqCst) - i * 90_000,
                if i == 35 { 10_000 } else { 10_500 }
            );
        }
    }
    assert_eq!(client.lookups.load(SeqCst), 43);
    svc.stop().await.unwrap();
    db.close();
    drop(svc);
    let _ = std::fs::remove_dir_all(&path);
}
