//! The production wiring of the service, which the recorded cases reach only through the
//! harness's seams: the fetchers the adapters really build in the shared browser pool, the weak
//! hold of the pollers' `after_save` on the service, `Send` futures for a multi-thread runtime, and
//! `update_proxy` and `start`/`stop` over the default seams. Nothing here opens a connection: the
//! fetchers are never asked, the pool's first scan comes 10 s after a start that is stopped at
//! once, and the Kyiv group lookup's HTTP layer refuses every request.

use config_rs::port::api::Settings;
use db_rs::port::api::Database;
use group_lookup_rs::port::api::{LookupBody, LookupHttp, LookupRequest, LookupResponse};
use service_rs::port::api::{Given, Options, ProxyUpdate, SourceService};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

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
    let path = std::env::temp_dir().join(format!("service-{name}-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&path).expect("temporary folder");
    path
}

fn settings() -> Settings {
    let vars: HashMap<String, String> = HashMap::new();
    let mut s = Settings::from_vars(&vars, Path::new(".")).expect("default settings");
    s.poll_on_startup = false;
    s.fetcher = "auto".into();
    s.regional_catalog_interval = 0.0;
    s.street_sweep_enabled = false;
    s.group_lookup_enabled = false;
    s.proxy_enabled = false;
    s
}

fn service(path: &Path) -> Arc<SourceService<NoHttp>> {
    let db = Arc::new(Database::open(path.join("dtek.db"), "dtek-kyiv").expect("database"));
    let options = Options::new(NoHttp, PathBuf::from("."));
    SourceService::new(db, settings(), options).expect("service")
}

fn assert_send<T: Send>(value: T) -> T {
    value
}

#[test]
fn adapters_build_real_fetchers_in_one_browser_pool() {
    let path = folder("wiring");
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let service = service(&path);
        assert_eq!(service.pollers.len(), 18);
        let names: Vec<String> = service
            .pollers
            .values()
            .map(|p| p.fetcher().name())
            .collect();
        assert_eq!(names.iter().filter(|n| *n == "browser->http").count(), 5);
        assert_eq!(names.iter().filter(|n| *n == "http").count(), 13);
        let fallbacks: Vec<&String> = service
            .pollers
            .iter()
            .filter(|(_, p)| p.has_fallback())
            .map(|(id, _)| id)
            .collect();
        assert_eq!(
            fallbacks,
            ["dtek-kyiv", "dtek-kyiv-oblast", "dtek-dnipro", "dtek-odesa"]
        );
        // The service, the production client factory and the five DTEK browser fetchers.
        assert_eq!(Arc::strong_count(&service.browsers), 7);
        let weak = Arc::downgrade(&service);
        service.close();
        drop(service);
        assert!(
            weak.upgrade().is_none(),
            "a poller or sweep keeps the service alive"
        );
    });
    drop(runtime);
    let _ = std::fs::remove_dir_all(&path);
}

/// The pools the probe adapter's sides gave (`BrowserSide::pool`), by scan interval.
static SIDES: std::sync::Mutex<Vec<Option<f64>>> = std::sync::Mutex::new(Vec::new());

/// `DtekAdapter`, recording the pool of the side it builds its fetchers beside.
struct Probe(adapters_rs::port::api::DtekAdapter);

impl adapters_rs::port::api::ProviderAdapter for Probe {
    fn class(&self) -> &'static str {
        "DtekAdapter"
    }
    fn build_fetcher(
        &mut self,
        settings: Arc<Settings>,
        browsers: &dyn fetchers_rs::port::api::BrowserSide,
    ) -> adapters_rs::port::api::Built {
        let pool = browsers.pool();
        let interval = pool.map(|p| p.status_dict(1).expect("status").scan_interval_seconds);
        SIDES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(interval);
        self.0.build_fetcher(settings, browsers)
    }
    fn parse_at(
        &self,
        fetched: &fetchers_rs::port::api::FetchResult,
        now: jiff::Timestamp,
    ) -> Result<scraper_rs::port::api::Snapshot, py_value::PyError> {
        self.0.parse_at(fetched, now)
    }
}

#[test]
fn the_pool_goes_to_the_fetchers_and_never_to_the_process_global() {
    use proxy_pool_rs::port::api::{UkrainianProxyPool, get_active_proxy_pool};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let probe: adapters_rs::port::api::Factory =
        Arc::new(|| Box::new(Probe(adapters_rs::port::api::DtekAdapter::default())));
    let dtek = adapters_rs::port::api::registry()
        .0
        .insert("dtek".into(), probe)
        .expect("the built-in dtek adapter");
    let path = folder("state-pool");
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let db = Arc::new(Database::open(path.join("dtek.db"), "dtek-kyiv").expect("database"));
        let mut options = Options::new(NoHttp, PathBuf::from("."));
        options.pool.scan_interval = 4321.0;
        let jobs = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&jobs);
        options.blocking = blocking_pool::BlockingPool::new(move |job| {
            counted.fetch_add(1, Ordering::SeqCst);
            tokio::task::spawn_blocking(job)
        });
        let service = SourceService::new(db, settings(), options).expect("service");
        let interval =
            |pool: UkrainianProxyPool| pool.status_dict(1).expect("status").scan_interval_seconds;
        // `set_active_proxy_pool` is the service's field: the process global never saw this pool,
        // and the adapters built their fetchers beside a side that gives it.
        assert_eq!(interval(service.proxy_pool.clone()), 4321.0);
        assert_ne!(interval(get_active_proxy_pool()), 4321.0);
        let sides = SIDES.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert!(sides.contains(&Some(4321.0)), "{sides:?}");
        assert!(!sides.contains(&None), "{sides:?}");
        let update = ProxyUpdate {
            host: Given::Value("10.2.0.9".into()),
            port: Given::Value(3128),
            proxy_type: Given::Value("http".into()),
            ..ProxyUpdate::default()
        };
        service.update_proxy(update).await.expect("update");
        // `update_proxy`'s save ran on the injected pool.
        assert_eq!(jobs.load(Ordering::SeqCst), 1);
        service.close();
    });
    adapters_rs::port::api::registry()
        .0
        .insert("dtek".into(), dtek);
    drop(runtime);
    let _ = std::fs::remove_dir_all(&path);
}

#[test]
fn update_proxy_and_the_lifecycle_run_on_a_multi_thread_runtime() {
    let path = folder("lifecycle");
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let service = service(&path);
        let dtek = service.addresses.client("dtek-kyiv").expect("DTEK client");
        let regional = service
            .addresses
            .client("oe-lviv")
            .expect("regional client");
        let update = ProxyUpdate {
            host: Given::Value("10.2.0.1".into()),
            port: Given::Value(3128),
            proxy_type: Given::Value("http".into()),
            ..ProxyUpdate::default()
        };
        let worker = Arc::clone(&service);
        let status = tokio::spawn(assert_send(
            async move { worker.update_proxy(update).await },
        ))
        .await
        .expect("task")
        .expect("update");
        assert_eq!(
            status.get("host"),
            Some(&py_value::PyValue::Str("10.2.0.1".into()))
        );
        assert!(
            service
                .pollers
                .values()
                .all(|p| p.settings().proxy_host == "10.2.0.1")
        );
        assert_eq!(service.addresses.settings().proxy_port, 3128);
        // `_apply_settings_to_fetcher`: the fetchers the adapters built and a fallback fetcher's
        // primary and secondary; the address clients and the DTEK client's own fetcher.
        fn hosts(fetcher: &dyn fetchers_rs::port::api::Fetcher, out: &mut Vec<String>) {
            if let Some(settings) = fetcher.settings() {
                out.push(settings.proxy_host.clone());
            }
            for child in fetcher.children() {
                hosts(&*child, out);
            }
        }
        let mut seen = Vec::new();
        for poller in service.pollers.values() {
            hosts(&**poller.fetcher(), &mut seen);
        }
        assert_eq!(seen.len(), 5 * 2 + 13);
        assert!(seen.iter().all(|h| h == "10.2.0.1"), "{seen:?}");
        for (client, with_fetcher) in [(dtek, true), (regional, false)] {
            let [own, fetcher] = client.settings();
            assert_eq!(
                own.map(|s| s.proxy_host.clone()).as_deref(),
                Some("10.2.0.1")
            );
            let fetcher = fetcher.map(|s| s.proxy_host.clone());
            assert_eq!(fetcher.as_deref(), with_fetcher.then_some("10.2.0.1"));
        }
        assert!(!service.group_lookup.settings().enabled);
        let worker = Arc::clone(&service);
        tokio::spawn(assert_send(async move { worker.start().await }))
            .await
            .expect("task")
            .expect("start");
        assert!(service.pollers.values().all(|p| p.running()));
        assert!(!service.proxy_pool.running());
        let worker = Arc::clone(&service);
        tokio::spawn(assert_send(async move { worker.stop().await }))
            .await
            .expect("task")
            .expect("stop");
        assert!(service.pollers.values().all(|p| !p.running()));
        service.close();
    });
    drop(runtime);
    let _ = std::fs::remove_dir_all(&path);
}
