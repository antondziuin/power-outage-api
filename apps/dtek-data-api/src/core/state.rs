//! The application state of core mode (routes plan slice C1, section 4.9): the objects
//! app/main.py makes at import (:55-77) and in its lifespan before the first `start`
//! (:149-153), made in the same order, each by one function here so its construction can change
//! without touching the others. Starting and stopping them is [`super::lifespan`]'s.
//!
//! At import (`build`): `configure_logging` (main.py:20, [`super::logging`]), `db`,
//! `_service_auth`, `service` (with the production HTTP layer of the Kyiv group lookup),
//! `kd_service`, `yasno_service`, `backups`, `admin` (`AdminAuth.from_settings`, which writes the
//! password file and the sessions file as the original does) and `request_security`.
//!
//! In the lifespan, before the first `start` (`lifespan_objects`): `request_security.clear()`,
//! `apply_bot_oe_defaults(service.addresses)`, then `get_client_store()`, `get_mcp_store()` and
//! `get_mqtt_service()`. `NotificationDelivery(...)` is made by the lifespan after
//! `mqtt.start()`, where main.py:155 makes it ([`notification_delivery`]).
//!
//! Every object gets the core's [`Wiring`]: the one wall clock (`POWER_TEST_NOW`, ADR-020) in
//! every clock seam of its Env or Options (section 4.10), and the tracked blocking pool
//! (`core_runtime::blocking::Blocking`) in every blocking seam (section 3.8), so the clean stop
//! waits for every blocking job the services start.
//!
//! `set_active_proxy_pool(pool)` of `SourceService.__init__` is a process global in the original;
//! here the pool is the state's field [`Module::proxy_pool`] (the service's `proxy_pool`), which
//! service-rs hands to every fetcher and address client it builds through their environments
//! (slice R2): the process global is never set in core mode.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use admin_auth_rs::port::api::{AdminAuth, PasswordLog, resolve_password};
use backup_rs::port::api::{BackupService, BackupSettings, Probes};
use client_db_rs::port::api::ClientStore;
use config_rs::port::api::Settings;
use core_runtime::blocking::Blocking;
use db_rs::port::api::Database;
use indexmap::IndexMap;
use kd_service_rs::port::api::{KdService, KdSettings};
use mcp_store_rs::port::api::{McpEnv, McpStore};
use mqtt_push_rs::port::api::{AddressSettings, Addresses, MqttService, MqttSettings};
use notification_delivery_rs::port::api::{NotificationDelivery, Options as DeliveryOptions};
use poller_rs::port::api::{PollEnv, SystemEnv};
use proxy_hub_rs::{ProxyHubClient, ProxyHubConfig, load_proxyhub_settings};
use proxy_pool_rs::port::api::UkrainianProxyPool;
use py_value::{PyError, PyValue};
use request_security_rs::port::api::Limiters;
use service_auth_rs::port::api::ServiceAuth;
use service_rs::port::api::{Options, SourceService};
use worker_coordinator::{
    RemoteFirstDtekAddressClient, RemoteFirstFetcher, WorkerAuth, WorkerCoordinator,
    WorkerServerConfig,
};
use yasno_service_rs::port::api::{YasnoService, YasnoSettings};

use super::clients::{KdIo, LookupClient, TelegramWire, YasnoHost};
use super::clocks;
use crate::edge::Clock;

/// The source service of core mode, over the production Kyiv group lookup client.
pub type Service = SourceService<LookupClient>;

/// What every object of the state is wired to: the core's wall clock and its tracked blocking
/// pool.
#[derive(Clone, Debug)]
pub struct Wiring {
    pub clock: Clock,
    pub blocking: Blocking,
}

impl Wiring {
    /// The tracked pool as the library crates take it.
    pub fn pool(&self) -> blocking_pool::BlockingPool {
        self.blocking.pool()
    }
}

/// The objects of app/main.py's import, in its order.
pub struct Module {
    pub settings: Arc<Settings>,
    pub db: Arc<Database>,
    pub service_auth: Arc<ServiceAuth>,
    pub service: Arc<Service>,
    /// `set_active_proxy_pool(self.proxy_pool)`: the pool every proxy route and the fetchers
    /// read, held by the state instead of a process global (routes plan section 4.10).
    #[expect(
        dead_code,
        reason = "the service's `proxy_pool` is the same pool, which the proxy routes (slice R2) \
                  and the fetchers reach through the service; this is the state's handle on it"
    )]
    pub proxy_pool: UkrainianProxyPool,
    pub kd_service: KdService<KdIo>,
    pub yasno_service: YasnoService<YasnoHost>,
    pub backups: Arc<BackupService>,
    /// `admin`: the one `AdminAuth` of core mode, the writer of `admin_sessions.json`; the
    /// admin gate, login and logout use it (slice R1).
    pub admin: Arc<AdminAuth>,
    /// `request_security`: the public and the login limiters.
    pub request_security: Arc<Limiters>,
    /// app/client_api.py's `_identity_limiter` (made at its import) and the `limiter`s of
    /// `create_client_router` and `create_mqtt_router` (made when main.py includes them), on the
    /// monotonic clock (slice R5).
    pub client_limiters: Arc<client_api_rs::port::api::Limiters>,
    /// `shared_store` of `create_bot_router` (`lru_cache(maxsize=1)`): the bot router's one bot
    /// store, made by its first request (slice R7).
    pub bot_store: Arc<bot_api_rs::port::api::Shared>,
    /// `McpGateway(app, ...)` (app/main.py:210): its `WindowLimiter()` on the monotonic clock,
    /// made once with the middleware stack (slice R8).
    pub mcp_gateway: Arc<mcp_gateway_rs::port::api::Gateway>,
    /// External ProxyHub (`proxy.example.invalid`) client, metrics, and fallback reporter.
    pub proxy_hub: Arc<ProxyHubClient>,
    /// Whether the legacy 5-list UA proxy pool scanner is enabled.
    pub legacy_proxy_pool_enabled: bool,
    /// Remote worker WSS coordinator & adaptive memory-aware job dispatcher.
    pub worker_coordinator: Arc<WorkerCoordinator>,
}

/// The objects the lifespan makes before it starts anything.
pub struct LifespanObjects {
    pub client_store: Arc<ClientStore>,
    /// `get_mcp_store()`: the gateway's and the MCP admin routes' store (slice R8).
    pub mcp_store: Arc<McpStore>,
    pub mqtt: Arc<MqttService>,
}

/// The whole application state.
pub struct State {
    pub module: Module,
    pub lifespan: LifespanObjects,
    pub wiring: Wiring,
}

/// The problem that stops core mode at start-up, as the original's import or lifespan would
/// fail: `<what>: <class>: <message>`.
fn failed(what: &str, error: impl std::fmt::Display) -> String {
    format!("{what}: {error}")
}

fn py(what: &str) -> impl Fn(PyError) -> String + '_ {
    move |e| failed(what, format_args!("{}: {}", e.class, e.message))
}

/// `settings` of app/config.py, read from the process's environment with `project_root` as
/// `PROJECT_ROOT`.
pub fn settings(project_root: &Path) -> Result<Settings, String> {
    let vars = config_rs::port::api::process_vars();
    Settings::from_vars(&vars, project_root).map_err(|e| failed("settings", e.0))
}

/// Everything, in the original's order: the import, then the lifespan's objects.
pub fn build(settings: Settings, project_root: PathBuf, wiring: Wiring) -> Result<State, String> {
    let module = build_module(settings, project_root, &wiring)?;
    let lifespan = lifespan_objects(&module, &wiring)?;
    Ok(State {
        module,
        lifespan,
        wiring,
    })
}

/// app/main.py:20 and :55-77.
pub fn build_module(
    settings: Settings,
    project_root: PathBuf,
    wiring: &Wiring,
) -> Result<Module, String> {
    super::logging::configure(&settings, wiring.clock)
        .map_err(|e| failed("configure_logging", e))?;
    let settings = Arc::new(settings);
    let db = database(&settings, wiring)?;
    let service_auth = service_auth(&db, wiring)?;
    let (proxy_hub, legacy_proxy_pool_enabled) = build_proxy_hub(&settings, wiring);
    let worker_coordinator = build_worker_coordinator(wiring)?;
    let service = source_service(
        &db,
        &settings,
        project_root,
        wiring,
        Arc::clone(&proxy_hub),
        legacy_proxy_pool_enabled,
        Arc::clone(&worker_coordinator),
    )?;
    let proxy_pool = service.proxy_pool.clone();
    let kd_service = kd_service(&settings, wiring);
    let yasno_service = yasno_service(&settings, wiring);
    let backups = backup_service(&settings, wiring);
    let admin = admin_auth(&settings, wiring)?;
    let request_security = limiters(&settings)?;
    let clock = request_security_rs::port::api::monotonic_clock();
    let client_limiters = Arc::new(client_api_rs::port::api::Limiters::new(clock));
    let subscriptions_only = settings.address_subscriptions_only;
    Ok(Module {
        settings,
        db,
        service_auth,
        service,
        proxy_pool,
        kd_service,
        yasno_service,
        backups,
        admin,
        request_security,
        client_limiters,
        bot_store: Arc::default(),
        mcp_gateway: Arc::new(
            mcp_gateway_rs::port::api::Gateway::new(
                request_security_rs::port::api::monotonic_clock(),
            )
            .with_subscriptions_only(subscriptions_only),
        ),
        proxy_hub,
        legacy_proxy_pool_enabled,
        worker_coordinator,
    })
}

fn build_proxy_hub(settings: &Settings, wiring: &Wiring) -> (Arc<ProxyHubClient>, bool) {
    let env_cfg = ProxyHubConfig::from_env();
    let cfg = if settings.provider_proxy_required {
        env_cfg
    } else {
        load_proxyhub_settings(Path::new(&settings.db_path), &env_cfg).unwrap_or(env_cfg)
    };
    let unix_clock = clocks::seconds(wiring.clock);
    let hub = ProxyHubClient::with_options(
        cfg,
        proxy_rs::port::api::Verify::Default,
        Arc::new(move || unix_clock() as i64),
    );
    if hub.is_active() {
        http_client_rs::port::api::set_active_proxyhub(Some(Arc::clone(&hub)));
    } else {
        http_client_rs::port::api::set_active_proxyhub(None);
    }
    let legacy_pool = match std::env::var("POWER_LEGACY_PROXY_POOL_ENABLED") {
        Ok(v) if !v.trim().is_empty() => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => !hub.is_active(),
    };
    (hub, legacy_pool)
}

fn build_worker_coordinator(wiring: &Wiring) -> Result<Arc<WorkerCoordinator>, String> {
    let cfg = WorkerServerConfig::from_env();
    let auth = WorkerAuth::from_config(cfg.tokens_file.as_deref(), &cfg.single_token)
        .map_err(|e| failed("WorkerAuth", e))?;
    let unix_clock = clocks::seconds(wiring.clock);
    Ok(WorkerCoordinator::new(
        cfg,
        Arc::new(auth),
        Arc::new(move || unix_clock() as i64),
    ))
}

/// app/main.py:149-153, up to `get_mqtt_service()`; nothing is started here.
pub fn lifespan_objects(module: &Module, wiring: &Wiring) -> Result<LifespanObjects, String> {
    module.request_security.clear();
    apply_bot_oe_defaults(module)?;
    let client_store = client_store(&module.db, wiring)?;
    let mcp_store = mcp_store(&module.db, &module.settings, wiring)?;
    let mqtt = mqtt_service(&client_store, &module.service, &module.settings, wiring)?;
    Ok(LifespanObjects {
        client_store,
        mcp_store,
        mqtt,
    })
}

/// `db = Database(settings.db_path)`.
pub fn database(settings: &Settings, wiring: &Wiring) -> Result<Arc<Database>, String> {
    let source = db_rs::port::api::DEFAULT_SOURCE;
    let clock = super::clients::utc_clock(wiring.clock);
    Database::open_with(&settings.db_path, source, clock)
        .map(Arc::new)
        .map_err(py("Database"))
}

/// The clocks and tokens of the stores over notifications-rs's `Env` (`time.time`,
/// `datetime.now(timezone.utc)`, `secrets.token_urlsafe`).
pub fn store_env(wiring: &Wiring) -> notifications_rs::port::api::Env {
    notifications_rs::port::api::Env {
        clock: clocks::seconds(wiring.clock),
        utcnow: super::clients::utc_clock(wiring.clock),
        tokens: Arc::new(notifications_rs::port::api::token_urlsafe),
    }
}

/// `_service_auth = ServiceAuth(db)`.
pub fn service_auth(db: &Arc<Database>, wiring: &Wiring) -> Result<Arc<ServiceAuth>, String> {
    let limiter = service_auth_rs::port::api::monotonic();
    ServiceAuth::with_env(Arc::clone(db), store_env(wiring), limiter)
        .map(Arc::new)
        .map_err(py("ServiceAuth"))
}

/// The pollers' environment: poller-rs's `SystemEnv` (monotonic time, the OS random generator,
/// tokio's sleep, the provider log, logger `dtek.poller`) with the core's wall clock and its
/// tracked blocking pool.
struct PollClock {
    system: SystemEnv,
    wiring: Wiring,
}

impl PollEnv for PollClock {
    fn perf_counter(&self) -> f64 {
        self.system.perf_counter()
    }
    fn time(&self) -> f64 {
        self.wiring.clock.now()
    }
    fn utcnow(&self) -> jiff::Timestamp {
        clocks::timestamp(self.wiring.clock)
    }
    fn random(&self) -> f64 {
        self.system.random()
    }
    fn sleep(
        &self,
        seconds: f64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>> {
        self.system.sleep(seconds)
    }
    fn blocking(&self) -> blocking_pool::BlockingPool {
        self.wiring.pool()
    }
    fn record(&self, request: logs_rs::port::api::ProviderRequest) {
        self.system.record(request);
    }
    fn log(&self, level: &'static str, message: String) {
        self.system.log(level, message);
    }
}

/// `service = SourceService(db, settings)`, with the production HTTP layer of the Kyiv group
/// lookup ([`LookupClient`], over http-client-rs and proxy-rs), the core's clock in every clock
/// seam the service graph takes, its tracked blocking pool in every blocking seam, and the proxy
/// pool in a slot of the state instead of the process global.
pub fn source_service(
    db: &Arc<Database>,
    settings: &Arc<Settings>,
    project_root: PathBuf,
    wiring: &Wiring,
    proxy_hub: Arc<ProxyHubClient>,
    legacy_proxy_pool_enabled: bool,
    worker_coordinator: Arc<WorkerCoordinator>,
) -> Result<Arc<Service>, String> {
    let lookup = LookupClient::new(Arc::clone(settings), wiring.clock);
    let mut o = source_options(lookup.clone(), project_root, wiring);
    o.legacy_proxy_pool_enabled = legacy_proxy_pool_enabled;
    o.phase_by_adapter = true;
    if worker_coordinator.is_enabled() {
        let coord_f = Arc::clone(&worker_coordinator);
        o.wrap_fetcher = Some(Arc::new(move |source_id, fetcher| {
            if source_id.starts_with("dtek-") {
                Arc::new(RemoteFirstFetcher::new(
                    source_id,
                    Arc::clone(&coord_f),
                    fetcher,
                ))
            } else {
                fetcher
            }
        }));
        let coord_a = Arc::clone(&worker_coordinator);
        o.wrap_address_client = Some(Arc::new(move |source_id, source_url, client| {
            if source_id.starts_with("dtek-") {
                Arc::new(RemoteFirstDtekAddressClient::new(
                    source_id,
                    source_url,
                    Arc::clone(&coord_a),
                    client,
                ))
            } else {
                client
            }
        }));
    }
    let service = SourceService::new(Arc::clone(db), (**settings).clone(), o)
        .map_err(|e| failed("SourceService", e))?;
    if proxy_hub.is_active() {
        service.browsers.set_proxy_hub(Some(proxy_hub));
    }
    lookup.attach(&service);
    Ok(service)
}

/// proxy-rs's hooks of a proxy health check (`check_proxy_health`) with the core's `utcnow`.
fn proxy_hooks(clock: Clock) -> proxy_rs::port::api::Hooks {
    proxy_rs::port::api::Hooks {
        utcnow: super::clients::utc_clock(clock),
        ..Default::default()
    }
}

/// The `Options` of [`source_service`]: every clock seam on the core's clock, every blocking
/// seam on its tracked pool, the proxy pool in a slot of the state.
pub fn source_options(
    lookup: LookupClient,
    project_root: PathBuf,
    wiring: &Wiring,
) -> Options<LookupClient> {
    let mut o = Options::new(lookup, project_root);
    let (clock, pool) = (wiring.clock, wiring.pool());
    let utc = || super::clients::utc_clock(clock);
    o.lookup_env.clock = clocks::naive(clock);
    o.address_env.now = utc();
    let address_pool = wiring.blocking.clone();
    o.address_env.spawn_blocking = Arc::new(move |job| address_pool.spawn(job));
    o.integration_env.clock = utc();
    o.street.now = Some(utc());
    o.street.utcnow = Some(utc());
    o.group.now = clocks::naive(clock);
    o.poll_env = Some(Arc::new(PollClock {
        system: SystemEnv::default(),
        wiring: wiring.clone(),
    }));
    o.fetch_env.proxy_hooks.utcnow = utc();
    o.fetch_env.blocking = pool.clone();
    o.browser_env.blocking = pool.clone();
    o.pool.env.utcnow = utc();
    o.pool.env.blocking = pool.clone();
    o.pool.env.to_thread = {
        let pool = pool.clone();
        Arc::new(move |_, job| {
            let pool = pool.clone();
            Box::pin(async move {
                let _ = pool.spawn(job).await;
            })
        })
    };
    o.cache.clock = clocks::seconds(clock);
    o.cache.fetch.blocking = pool.clone();
    o.notifications = store_env(wiring);
    o.health = Some(Arc::new(move |config| {
        Box::pin(async move {
            let options = proxy_rs::port::api::HealthOptions::default();
            let hooks = proxy_hooks(clock);
            let result = proxy_rs::port::api::check_proxy_health(&config, options, &hooks);
            Ok(result.await?.to_py())
        })
    }));
    // The pool's own checks (`_verify_candidate`, the import checks): proxy-pool-rs's default
    // checker (`check_proxy_health(config, retries=0)`), with the core's clock in its hooks.
    o.pool.health_checker = Some(Arc::new(move |config| {
        Box::pin(async move {
            let options = proxy_rs::port::api::HealthOptions {
                retries: 0,
                ..Default::default()
            };
            let hooks = proxy_hooks(clock);
            let result = proxy_rs::port::api::check_proxy_health(&config, options, &hooks);
            Ok(proxy_pool_rs::port::api::HealthCheck::from(&result.await?))
        })
    }));
    o.now = utc();
    o.blocking = pool.clone();
    o.provider_clients.address_env.now = clocks::system_time(clock);
    o.provider_clients.regional_env.now = utc();
    o.provider_clients.regional_env.blocking = pool;
    o
}

/// `kd_service = KdService(settings)`; the store opens on first use.
pub fn kd_service(settings: &Arc<Settings>, wiring: &Wiring) -> KdService<KdIo> {
    KdService::new(KdSettings::from(&**settings), kd_io(settings, wiring))
}

/// The I/O of [`kd_service`] on the core's clock.
fn kd_io(settings: &Arc<Settings>, wiring: &Wiring) -> Arc<KdIo> {
    Arc::new(KdIo::new(Arc::clone(settings), wiring.clock))
}

/// `yasno_service = YasnoService(settings)`; the store opens on first use.
pub fn yasno_service(settings: &Arc<Settings>, wiring: &Wiring) -> YasnoService<YasnoHost> {
    YasnoService::new(
        YasnoSettings::from(&**settings),
        yasno_host(settings, wiring),
    )
}

/// The host of [`yasno_service`] on the core's clock.
fn yasno_host(settings: &Arc<Settings>, wiring: &Wiring) -> Arc<YasnoHost> {
    Arc::new(YasnoHost::new(Arc::clone(settings), wiring.clock))
}

/// `backups = BackupService(settings, {"dtek": db_path, "kd": kd_db_path, "yasno":
/// yasno_db_path})`.
pub fn backup_service(settings: &Settings, wiring: &Wiring) -> Arc<BackupService> {
    let backup = BackupSettings {
        backup_dir: PathBuf::from(&settings.backup_dir),
        backup_interval_hours: settings.backup_interval_hours,
        backup_keep: settings.backup_keep,
        backup_compress: settings.backup_compress,
        backup_gzip_level: Some(settings.backup_gzip_level),
    };
    let databases: IndexMap<String, String> = [
        ("dtek", &settings.db_path),
        ("kd", &settings.kd_db_path),
        ("yasno", &settings.yasno_db_path),
    ]
    .into_iter()
    .map(|(prefix, path)| (prefix.to_string(), path.clone()))
    .collect();
    let probes = Probes {
        now: clocks::seconds(wiring.clock),
        blocking: wiring.pool(),
        ..Probes::default()
    };
    Arc::new(BackupService::new(backup, databases, probes))
}

/// The logger of app/admin.py.
const ADMIN_LOGGER: &str = "power.admin";

/// One record of `resolve_password` through the `power.admin` logger (`log.exception` with its
/// exception line).
fn log_password(log: &PasswordLog) {
    match &log.exception {
        Some(exception) => super::logging::exception(ADMIN_LOGGER, &log.message, exception),
        None if log.level >= admin_auth_rs::port::api::ERROR => {
            log_facade::error!(target: ADMIN_LOGGER, "{}", log.message);
        }
        None => log_facade::warn!(target: ADMIN_LOGGER, "{}", log.message),
    }
}

/// `Path(settings.admin_password_file).with_name("admin_sessions.json")` as pathlib spells it:
/// the sessions writer names this path in its log lines and `OSError` texts.
fn sessions_file(password_file: &str) -> PathBuf {
    // py-io's `str(Path(...))`; `with_name` replaces the last part, `..` included.
    let path = PathBuf::from(py_io::path_str(password_file));
    let folder = path.parent().unwrap_or(Path::new(""));
    folder.join(admin_auth_rs::port::api::SESSIONS_FILE)
}

/// `admin = AdminAuth.from_settings(settings)`: the password, the API token and, with a
/// password, `admin_sessions.json` next to the password file, loaded, pruned, created or
/// replaced (admin-auth-rs's writer), with the original's log lines.
pub fn admin_auth(settings: &Settings, wiring: &Wiring) -> Result<Arc<AdminAuth>, String> {
    // `resolve_password(settings)` (app/admin.py:83-127, admin-auth-rs): the variable, the file,
    // or a new random password written into a new file; its `ValueError` stops the start.
    let random = admin_auth_rs::port::api::system_random();
    let resolved = resolve_password(
        &settings.admin_password,
        &settings.admin_password_file,
        &random,
    )
    .map_err(|e| failed("AdminAuth", e))?;
    resolved.logs.iter().for_each(log_password);
    let password = resolved.password;
    let token = py_text::strip(&settings.api_token);
    let token = (!token.is_empty()).then_some(token);
    let sessions = sessions_file(&settings.admin_password_file);
    let (auth, opened) = AdminAuth::open(
        password.as_deref(),
        token,
        password.is_some().then_some(sessions.as_path()),
        clocks::seconds(wiring.clock),
        random,
    )
    .map_err(|e| failed("AdminAuth", e))?;
    if let Some(message) = opened.warning_message(&sessions) {
        log_facade::warn!(target: ADMIN_LOGGER, "{message}");
    }
    for error in &opened.save_errors {
        log_facade::error!(target: ADMIN_LOGGER, "{}", error.log_message());
    }
    Ok(Arc::new(auth))
}

/// `request_security = RequestSecurityState(rate_limit=settings.public_rate_limit, ...)`: its
/// two limiters on the monotonic clock (the public cache is the public data routes').
pub fn limiters(settings: &Settings) -> Result<Arc<Limiters>, String> {
    let clock = request_security_rs::port::api::monotonic_clock();
    Limiters::new(settings.public_rate_limit, clock)
        .map(Arc::new)
        .map_err(|e| failed("RequestSecurityState", e))
}

/// `get_service_auth().apply_bot_oe_defaults(service.addresses)`.
pub fn apply_bot_oe_defaults(module: &Module) -> Result<(), String> {
    let addresses = &module.service.addresses;
    let sources = addresses.parent.sources();
    let supported = |id: &str| addresses.supported(id).unwrap_or(false);
    module
        .service_auth
        .apply_bot_oe_defaults(&sources, &supported)
        .map_err(py("apply_bot_oe_defaults"))
}

/// `get_client_store()`: `ClientStore(db)`.
pub fn client_store(db: &Arc<Database>, wiring: &Wiring) -> Result<Arc<ClientStore>, String> {
    ClientStore::with_env(Arc::clone(db), store_env(wiring))
        .map(Arc::new)
        .map_err(py("ClientStore"))
}

/// `get_mcp_store()`: `McpStore(db, endpoint=f"https://{settings.mcp_host}/mcp" if
/// settings.mcp_host else None)`.
pub fn mcp_store(
    db: &Arc<Database>,
    settings: &Settings,
    wiring: &Wiring,
) -> Result<Arc<McpStore>, String> {
    let endpoint =
        (!settings.mcp_host.is_empty()).then(|| format!("https://{}/mcp", settings.mcp_host));
    let env = McpEnv {
        clock: clocks::seconds(wiring.clock),
        ..McpEnv::system()
    };
    McpStore::with_env(Arc::clone(db), env, endpoint)
        .map(Arc::new)
        .map_err(py("McpStore"))
}

/// `service.addresses` as `MQTTService` reads it: `parent.source(id).enabled` and
/// `getattr(addresses, "settings", None)`.
struct AddressesView(Arc<address_service_rs::port::api::AddressService>);

impl Addresses for AddressesView {
    fn source_enabled(&self, source_id: &str) -> Option<bool> {
        self.0
            .parent
            .source(source_id)
            .ok()
            .map(|source| source.enabled)
    }

    fn settings(&self) -> AddressSettings {
        let settings = self.0.settings();
        AddressSettings {
            maximum_age: PyValue::Float(settings.integration_state_max_age_seconds),
            reference: address_state_view_rs::port::api::ReferenceSettings::from(&*settings),
        }
    }
}

/// `get_mqtt_service()`: `MQTTService(store, service.addresses, settings)`; its broker
/// connection (mqtt-push-rs's `BrokerTransport`, through net-guard) is made by `start`.
pub fn mqtt_service(
    store: &Arc<ClientStore>,
    service: &Arc<Service>,
    settings: &Settings,
    wiring: &Wiring,
) -> Result<Arc<MqttService>, String> {
    let mqtt = MqttSettings {
        host: settings.mqtt_host.clone(),
        port: settings.mqtt_port,
        username: settings.mqtt_username.clone(),
        password: settings.mqtt_password.clone(),
        ca_file: settings.mqtt_ca_file.clone(),
        topic_prefix: settings.mqtt_topic_prefix.clone(),
        scan_interval: settings.mqtt_scan_interval,
    };
    let mut env = mqtt_push_rs::port::api::Env::system();
    env.clock = clocks::seconds(wiring.clock);
    env.now = super::clients::utc_clock(wiring.clock);
    let pool = wiring.blocking.clone();
    env.spawn_blocking = Arc::new(move |job| pool.spawn(job));
    let addresses: Arc<dyn Addresses> = Arc::new(AddressesView(Arc::clone(&service.addresses)));
    MqttService::new(Arc::clone(store), Some(addresses), mqtt, None, env)
        .map(Arc::new)
        .map_err(py("MQTTService"))
}

/// The environment of [`notification_delivery`]: notification-delivery-rs's `Env::system()`
/// (monotonic time, tokio's sleep, the warning log) with the core's wall clock and tracked
/// blocking pool.
fn delivery_env(wiring: &Wiring) -> notification_delivery_rs::port::api::Env {
    let mut env = notification_delivery_rs::port::api::Env::system();
    env.clock = clocks::seconds(wiring.clock);
    let pool = wiring.blocking.clone();
    env.spawn_blocking = Arc::new(move |job| pool.spawn(job));
    env
}

/// `NotificationDelivery(service.notifications, settings, mqtt, enable_telegram=False)`: the
/// Telegram channel stays off (ADR-014); its sender would be `TelegramSender` over
/// [`TelegramWire`].
pub fn notification_delivery(
    service: &Arc<Service>,
    settings: &Arc<Settings>,
    mqtt: &Arc<MqttService>,
    wiring: &Wiring,
) -> Arc<NotificationDelivery> {
    let token = {
        let settings = Arc::clone(settings);
        Arc::new(move || settings.telegram_bot_token.clone())
    };
    let options = DeliveryOptions {
        telegram_sender: None,
        factory: notification_delivery_rs::port::api::sender_factory(TelegramWire::new),
        enable_telegram: false,
        env: delivery_env(wiring),
        scan_interval: 5.0,
    };
    let mqtt: Arc<dyn notification_delivery_rs::port::api::Mqtt> = Arc::clone(mqtt) as _;
    Arc::new(NotificationDelivery::new(
        Arc::clone(&service.notifications),
        token,
        Some(mqtt),
        options,
    ))
}

#[cfg(test)]
mod tests;
