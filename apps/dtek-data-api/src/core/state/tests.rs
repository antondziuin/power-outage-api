//! The state's clocks: every object [`build`] makes, and every seam of the service's `Options`,
//! reads the core's clock (routes plan sections 3.9 and 4.10). tests/test_rust_wall_clock.py
//! finds real-clock reads in the source and rust/app's calls of a real-clock default;
//! tests/core_mode.rs checks what a started core writes; this test reads each seam of the state
//! itself, so a seam left on its real-clock default fails here even when nothing it would write
//! is reached at start-up (the poll records, a store's tokens, the proxy pool's own checks).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::*;
use py_value::PyInt;

/// An instant years away from any real now (with microseconds, as `utcnow()` has them).
const NOW: &str = "2031-05-06T07:08:09.123456+00:00";
/// How the stores write it (`datetime.isoformat()`) up to the seconds.
const WRITTEN: &str = "2031-05-06T07:08:09";

fn frozen() -> Clock {
    Clock::from_test_now(Some(NOW)).expect("a frozen clock")
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dtek-core-state-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch folder");
    dir
}

/// The settings of a core on `dir`: every path in it, every worker off (as the harness gives
/// them), the seed's source catalogue.
fn settings_in(dir: &Path) -> Settings {
    let seed = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("core")
        .join("fixtures")
        .join("test_sources.json");
    std::fs::copy(seed, dir.join("sources.json")).expect("the seed's catalogue");
    let mut vars: HashMap<String, String> = HashMap::new();
    for (name, file) in [
        ("DTEK_DB_PATH", "dtek.db"),
        ("KD_DB_PATH", "kd.db"),
        ("YASNO_DB_PATH", "yasno.db"),
        ("POWER_ADMIN_PASSWORD_FILE", "admin_password"),
        ("POWER_BACKUP_DIR", "backups"),
        ("POWER_BROWSER_STATE_DIR", "browser"),
        ("POWER_SOURCES_FILE", "sources.json"),
    ] {
        vars.insert(name.into(), dir.join(file).to_string_lossy().into_owned());
    }
    for (name, value) in [
        ("POWER_ADMIN_PASSWORD", "state-test-password-2031"),
        ("POWER_LOG_FILE", ""),
        ("POWER_SHARED_PROBLEMS_FILE", ""),
        ("DTEK_POLL_ON_STARTUP", "0"),
        ("DTEK_POLL_INTERVAL", "31536000"),
        ("POWER_ADDRESS_POLL_INTERVAL", "31536000"),
        ("POWER_STREET_SWEEP_ENABLED", "0"),
        ("POWER_REGIONAL_CATALOG_INTERVAL", "0"),
        ("POWER_GROUP_LOOKUP_ENABLED", "0"),
        ("POWER_BACKUP_INTERVAL_HOURS", "0"),
        ("KD_ENABLED", "0"),
        ("YASNO_ENABLED", "0"),
        ("PROXY_ENABLED", "0"),
        ("POWER_MQTT_HOST", ""),
        ("TELEGRAM_BOT_TOKEN", ""),
        ("DTEK_FETCHER", "http"),
    ] {
        vars.insert(name.into(), value.into());
    }
    Settings::from_vars(&vars, dir).expect("settings")
}

fn wiring() -> Wiring {
    Wiring {
        clock: frozen(),
        blocking: Blocking::new(),
    }
}

/// The frozen instant in each shape the seams return.
fn at() -> jiff::Timestamp {
    clocks::timestamp(frozen())
}

fn seconds() -> f64 {
    frozen().now()
}

fn text(value: Option<&PyValue>) -> String {
    match value {
        Some(PyValue::Str(text)) => text.clone(),
        other => format!("{other:?}"),
    }
}

#[test]
fn every_object_of_the_state_reads_the_frozen_clock() {
    let dir = folder("objects");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let wiring = wiring();
    let state = runtime
        .block_on(async { build(settings_in(&dir), dir.clone(), wiring.clone()) })
        .expect("the state");
    let (module, lifespan) = (&state.module, &state.lifespan);

    // `db`: the poll records (`Database(settings.db_path)`'s clock).
    module.db.record_poll_start().expect("a poll run");
    let runs = module.db.recent_runs(1).expect("the poll runs");
    assert!(runs[0].started_at.starts_with(WRITTEN), "{runs:?}");

    // `_service_auth`: a new client's `created_at`.
    let scopes = PyValue::List(vec![PyValue::Str("catalog:read".into())]);
    let issued = module
        .service_auth
        .create(
            &PyValue::Str("clock".into()),
            &scopes,
            &PyValue::List(vec![PyValue::Str("dtek-kyiv".into())]),
            &PyValue::Int(PyInt::Small(1)),
        )
        .expect("a client");
    let created = text(issued.client.get("created_at"));
    assert!(created.starts_with(WRITTEN), "{created}");

    // The service: its notification store and its address service.
    let service = &module.service;
    assert_eq!((service.notifications.env.clock)(), seconds());
    assert_eq!((service.notifications.env.utcnow)(), at());
    assert_eq!((service.addresses.env.now)(), at());

    // `backups`.
    assert_eq!((module.backups.probes.now)(), seconds());

    // The lifespan's objects.
    let client_store = &lifespan.client_store;
    assert_eq!((client_store.env.clock)(), seconds());
    assert_eq!((client_store.env.utcnow)(), at());
    assert_eq!((client_store.notifications.env.utcnow)(), at());
    assert_eq!((lifespan.mcp_store.env.clock)(), seconds());
    assert_eq!((lifespan.mqtt.env.clock)(), seconds());
    assert_eq!((lifespan.mqtt.env.now)(), at());
    assert_eq!((delivery_env(&wiring).clock)(), seconds());

    // KD and YASNO: the I/O their services are made with.
    let settings = Arc::clone(&module.settings);
    assert_eq!(
        kd_service_rs::port::api::Io::clock(&*kd_io(&settings, &wiring))(),
        at()
    );
    assert_eq!(
        yasno_service_rs::port::api::Host::clock(&*yasno_host(&settings, &wiring))(),
        at()
    );

    module.service.close();
    drop(state);
    runtime.shutdown_background();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_seam_of_the_service_options_reads_the_frozen_clock() {
    let dir = folder("options");
    let settings = Arc::new(settings_in(&dir));
    let wiring = wiring();
    let lookup = LookupClient::new(Arc::clone(&settings), wiring.clock);
    let o = source_options(lookup, dir.clone(), &wiring);
    let naive = group_lookup_rs::port::api::naive(at());
    assert_eq!((o.lookup_env.clock)(), naive);
    assert_eq!((o.address_env.now)(), at());
    assert_eq!((o.integration_env.clock)(), at());
    assert_eq!(o.street.now.as_ref().map(|now| now()), Some(at()));
    assert_eq!(o.street.utcnow.as_ref().map(|now| now()), Some(at()));
    assert_eq!((o.group.now)(), naive);
    let poll = o.poll_env.as_ref().expect("a poll env");
    assert_eq!(poll.time(), seconds());
    assert_eq!(poll.utcnow(), at());
    assert_eq!((o.fetch_env.proxy_hooks.utcnow)(), at());
    assert_eq!((o.pool.env.utcnow)(), at());
    assert_eq!((o.cache.clock)(), seconds());
    assert_eq!((o.notifications.clock)(), seconds());
    assert_eq!((o.notifications.utcnow)(), at());
    assert_eq!((o.now)(), at());
    assert_eq!(
        (o.provider_clients.address_env.now)(),
        clocks::system_time(frozen())()
    );
    assert_eq!((o.provider_clients.regional_env.now)(), at());
    assert_eq!((proxy_hooks(frozen()).utcnow)(), at());
    // Both health checks run with those hooks instead of proxy-rs's defaults (the service's,
    // and the pool's own `_verify_candidate` and import checks).
    assert!(o.health.is_some(), "the service's health check");
    assert!(o.pool.health_checker.is_some(), "the pool's health check");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `Path(admin_password_file).with_name("admin_sessions.json")` as CPython 3.13 writes it on
/// Windows (PureWindowsPath): the sessions writer's log lines name this path.
#[cfg(windows)]
#[test]
fn the_sessions_file_is_named_as_pathlib_names_it() {
    let cases = [
        (r"C:/data/./admin_password", r"C:\data\admin_sessions.json"),
        (r"C:\data\\admin_password", r"C:\data\admin_sessions.json"),
        (
            r"C:\data\sub\..\admin_password",
            r"C:\data\sub\..\admin_sessions.json",
        ),
        (r"C:\data\admin_password\", r"C:\data\admin_sessions.json"),
        (r"C:\data\admin_password\.", r"C:\data\admin_sessions.json"),
        (r"C:\data\..", r"C:\data\admin_sessions.json"),
        (
            r"//server/share/x/admin_password",
            r"\\server\share\x\admin_sessions.json",
        ),
        (r"C:admin_password", r"C:admin_sessions.json"),
        (r"admin_password", r"admin_sessions.json"),
    ];
    for (setting, expected) in cases {
        let named = sessions_file(setting);
        assert_eq!(named.display().to_string(), expected, "{setting}");
    }
}
