//! The Rust API beyond the bindings: typed results, `FallbackSnapshot::snapshot`, the compact
//! `json.dumps`, and the cache on a multi-threaded runtime (its futures are `Send`), with a
//! request dropped mid-flight finishing its reservation as cancelled. The behaviour itself is
//! proved against the original by the recorded `script` cases (tests/cases.rs).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use config_rs::port::api::Settings;
use db_rs::port::api::{DEFAULT_SOURCE, Database};
use proxy_rs::port::api::{BoxFuture, ProxyError, Request, Response, Transport};
use py_value::PyValue;
use py_value::bridge::from_bridge;
use schedule_fallback_rs::port::api::{self, CacheEnv, FetchEnv, ScheduleFallbackCache, Tz, When};
use serde_json::{Value, json};

const TODAY: i64 = 1_792_098_000;
/// 2026-10-16T16:30+03:00.
const NOW: f64 = 1_792_157_400.0;

fn hours() -> Value {
    let mut map = serde_json::Map::new();
    for h in 1..=24 {
        map.insert(h.to_string(), json!(if h == 9 { "no" } else { "yes" }));
    }
    Value::Object(map)
}

fn payload_json() -> Value {
    json!({
        "regionId": "kyiv", "lastUpdated": "2026-10-16T13:11:14.254Z",
        "lastUpdateStatus": {"status": "parsed", "ok": true, "code": 200},
        "fact": {"today": TODAY, "update": "16.10.2026 15:59",
                 "data": {TODAY.to_string(): {"GPV1.1": hours()}}},
    })
}

fn py(value: &Value) -> PyValue {
    from_bridge(value).unwrap_or(PyValue::Null)
}

fn settings() -> Arc<Settings> {
    let vars: std::collections::BTreeMap<String, String> = Default::default();
    let settings = Settings::from_vars(&vars, std::path::Path::new("."));
    Arc::new(settings.unwrap_or_else(|e| panic!("{e:?}")))
}

fn now() -> When {
    When::from_timestamp(NOW).unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn parse_gives_the_typed_snapshot() {
    let previous = py(&json!({"flags": {"showCurOutage": true}, "messages": ["m"]}));
    let payload = py(&payload_json());
    let parsed = api::parse_schedule(&payload, "dtek-kyiv", Some(&previous), Some(now()), 86400.0);
    let snap = parsed.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(snap.source_update, "2026-10-16T15:59:00+03:00");
    assert_eq!(snap.fetched_at.iso(), "2026-10-16T13:30:00+00:00");
    let typed = snap.snapshot().unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(typed.today_timestamp(), Ok(Some(TODAY)));
    assert!(typed.streets.is_empty() && typed.address_catalog == PyValue::Null);
    assert_eq!(typed.flags.get("showCurOutage"), Some(&PyValue::Bool(true)));
    let odd = py(&json!({"flags": [1]}));
    let parsed = api::parse_schedule(&payload, "dtek-kyiv", Some(&odd), Some(now()), 86400.0);
    let snap = parsed.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(snap.flags, py(&json!([1])));
    assert_eq!(snap.snapshot().map_err(|e| e.class), Err("TypeError"));
}

#[test]
fn timestamps_keep_their_zone() {
    let at = |t: &str| api::timestamp(Some(&PyValue::Str(t.into()))).map(|w| (w.iso(), w.tz));
    let kyiv = ("2026-10-16T15:59:00+03:00".to_string(), Tz::Kyiv);
    assert_eq!(at("16.10.2026 15:59"), Some(kyiv));
    let utc = ("2026-10-16T13:11:14+00:00".to_string(), Tz::Utc);
    assert_eq!(at("2026-10-16T13:11:14Z"), Some(utc));
    let fixed = ("2026-10-16T13:11:00+05:30".to_string(), Tz::Fixed);
    assert_eq!(at("2026-10-16T13:11+05:30"), Some(fixed));
    assert_eq!(at("2026-10-16"), None);
    // Two Kyiv times subtract by wall time across the autumn change, as datetime does.
    let when = |t: &str| api::timestamp(Some(&PyValue::Str(t.into()))).unwrap_or_else(|| panic!());
    assert_eq!(
        when("25.10.2026 04:30").minus(&when("25.10.2026 02:30")),
        7_200_000_000
    );
    let utc = when("2026-10-25T02:30:00Z");
    assert_eq!(utc.minus(&when("25.10.2026 02:30")), 3 * 3_600_000_000);
}

#[test]
fn dumps_is_compact_and_keeps_order() {
    let value = py(
        &json!({"a": [1, 2.5, null, true, "\u{fc}\n\u{1}"], "b": {"$num": "NaN"},
        "c": {"d": {"$num": "-0"}, "e": 1e300, "f": {"$int": "1000000000000000000000000000000"},
              "g": {"$num": "Infinity"}}}),
    );
    assert_eq!(
        api::dumps(&value).as_deref(),
        Ok(
            r#"{"a":[1,2.5,null,true,"ü\n\u0001"],"b":NaN,"c":{"d":-0.0,"e":1e+300,"f":1000000000000000000000000000000,"g":Infinity}}"#
        )
    );
}

/// Answers every request with the payload, or never (`hang`), counting the requests.
struct Fixed {
    body: Vec<u8>,
    hang: bool,
    count: AtomicUsize,
}

impl Transport for Fixed {
    fn handle(&self, _request: Request) -> BoxFuture<'_, Result<Response, ProxyError>> {
        self.count.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if self.hang {
                std::future::pending::<()>().await;
            }
            Ok(Response::new(200, Vec::new(), self.body.clone()))
        })
    }
}

fn cache(transport: Arc<Fixed>) -> Arc<ScheduleFallbackCache> {
    let db = Database::open(":memory:", DEFAULT_SOURCE).unwrap_or_else(|e| panic!("{e}"));
    let env = CacheEnv {
        clock: Arc::new(|| NOW),
        token: Arc::new(api::uuid4_hex),
        fetch: FetchEnv {
            transport: Some(transport),
            ssl_env: Arc::new(|_: &str| None),
            blocking: Default::default(),
        },
    };
    ScheduleFallbackCache::with_env(Arc::new(db), env).unwrap_or_else(|e| panic!("{e}"))
}

fn row(cache: &ScheduleFallbackCache) -> api::Row {
    let row = cache
        .database()
        .read(|conn| api::select_row(conn, "dtek-kyiv"));
    row.unwrap_or_else(|e| panic!("{e}"))
        .unwrap_or_else(|| panic!("no row"))
}

#[test]
fn the_cache_runs_on_a_multi_threaded_runtime() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build();
    let runtime = runtime.unwrap_or_else(|e| panic!("{e}"));
    let body = serde_json::to_vec(&payload_json()).unwrap_or_default();
    let transport = Arc::new(Fixed {
        body,
        hang: false,
        count: AtomicUsize::new(0),
    });
    let cache = cache(Arc::clone(&transport));
    let spawned = Arc::clone(&cache);
    let task = runtime.spawn(async move { spawned.fetch("dtek-kyiv", settings(), None).await });
    let first = runtime.block_on(task).unwrap_or_else(|e| panic!("{e}"));
    let first = first.unwrap_or_else(|e| panic!("{e}"));
    let again = runtime.block_on(cache.fetch("dtek-kyiv", settings(), None));
    assert_eq!(Ok(first), again);
    assert_eq!(transport.count.load(Ordering::SeqCst), 1);
    assert_eq!(cache.tasks(), 0);
    runtime.block_on(cache.aclose());
    let stored = row(&cache);
    assert!(matches!(
        stored.get("payload"),
        Some(rusqlite::types::Value::Text(_))
    ));
}

#[test]
fn a_dropped_request_keeps_its_cooldown_and_says_cancelled() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let runtime = runtime.unwrap_or_else(|e| panic!("{e}"));
    let transport = Arc::new(Fixed {
        body: Vec::new(),
        hang: true,
        count: AtomicUsize::new(0),
    });
    let cache = cache(Arc::clone(&transport));
    let limit = std::time::Duration::from_millis(200);
    let fetch = cache.fetch("dtek-kyiv", settings(), None);
    let waited = runtime.block_on(async { tokio::time::timeout(limit, fetch).await });
    assert!(waited.is_err());
    let cancelled = rusqlite::types::Value::Text(api::CANCELLED.into());
    assert_eq!(row(&cache).get("last_error"), Some(&cancelled));
    let again = runtime.block_on(cache.fetch("dtek-kyiv", settings(), None));
    assert_eq!(
        again.map_err(|e| e.message),
        Err(api::NOT_LOADED.to_string())
    );
    assert_eq!(transport.count.load(Ordering::SeqCst), 1);
}

#[test]
fn unsupported_sources_reach_no_cache() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let runtime = runtime.unwrap_or_else(|e| panic!("{e}"));
    let result = runtime.block_on(api::fetch_schedule("dtek-donetsk", settings(), None));
    let expected = ("ScheduleFallbackError", api::NO_FALLBACK.to_string());
    assert_eq!(result.map_err(|e| (e.class, e.message)), Err(expected));
}
