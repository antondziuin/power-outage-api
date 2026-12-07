//! The Rust API where the harness does not reach: the default environment (wall clock, random
//! tokens, real `tokio` sleeps and timers), the `Send` futures rust/app needs, and `cached_group`
//! with the system clock. The recorded scripts (tests/cases.rs, `diff`) prove the behaviour.

use db_rs::port::api::Database;
use group_lookup_rs::port::api::{
    Env, KyivGroupLookup, Limits, LookupBody, LookupHttp, LookupRequest, LookupResponse,
    LookupSettings, ResolveOptions, cached_group, uuid4_hex,
};
use py_httpx::Headers;
use py_value::PyInt;
use std::sync::{Arc, Mutex};

struct Body(Vec<Vec<u8>>);

impl LookupBody for Body {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, (String, String)> {
        Ok(if self.0.is_empty() {
            None
        } else {
            Some(self.0.remove(0))
        })
    }
}

/// Answers every request with the group of the test address.
#[derive(Default)]
struct Proxy(Mutex<Vec<String>>);

impl LookupHttp for Proxy {
    type Body = Body;

    async fn get(&self, request: LookupRequest) -> Result<LookupResponse<Body>, (String, String)> {
        self.0
            .lock()
            .map_err(|e| ("PoisonError".into(), e.to_string()))?
            .push(request.url);
        let body = r#"{"ok": true, "street": "вул. Красицького", "house": "58", "streetId": 449,
            "houseId": 19932, "group": 4, "subgroup": 1}"#;
        Ok(LookupResponse {
            status: 200,
            reason: None,
            headers: Headers::from_pairs(&[("Content-Type", "application/json")]),
            body: Body(vec![body.as_bytes().to_vec()]),
        })
    }
}

fn key() -> [String; 4] {
    ["dtek-kyiv", "", "вул. Красицького", "58"].map(String::from)
}

fn folder(name: &str) -> std::path::PathBuf {
    let dir =
        std::env::temp_dir().join(format!("group-lookup-rs-api-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("folder");
    dir
}

#[test]
fn tokens_are_uuid4_hex() {
    let (a, b) = (uuid4_hex(), uuid4_hex());
    assert_ne!(a, b);
    assert_eq!(a.len(), 32);
    assert!(
        a.bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    assert_eq!(&a[12..13], "4");
    assert!("89ab".contains(&a[16..17]));
}

#[test]
fn resolve_with_the_default_environment_on_a_multi_thread_runtime() {
    let dir = folder("default");
    let db = Arc::new(Database::open(dir.join("lookup.db"), "dtek-kyiv").expect("db"));
    let env = Env {
        limits: Limits {
            request_interval: 0.05,
            ..Limits::default()
        },
        ..Env::default()
    };
    let lookup = Arc::new(
        KyivGroupLookup::new(
            Arc::clone(&db),
            LookupSettings::default(),
            Proxy::default(),
            env,
        )
        .expect("lookup"),
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_time()
        .build()
        .expect("runtime");
    let task = {
        let lookup = Arc::clone(&lookup);
        // The future is Send: rust/app can spawn it.
        rt.spawn(async move {
            let ids = Some((PyInt::Small(449), PyInt::Small(19932)));
            let options = ResolveOptions {
                verified_ids: ids,
                ..ResolveOptions::default()
            };
            lookup
                .resolve(&key(), options)
                .await
                .map_err(|e| e.to_text())
        })
    };
    let found = rt
        .block_on(task)
        .expect("join")
        .expect("resolve")
        .expect("a hint");
    assert_eq!(found.group(), "GPV4.1");
    let today = jiff::Timestamp::now().to_string();
    assert_eq!(&found.checked_at()[..10], &today[..10]);
    assert_eq!(
        lookup.cached(&key()).expect("cached").as_ref(),
        Some(&found)
    );
    let read = db
        .read(|conn| cached_group(conn, &key(), None))
        .expect("read");
    assert_eq!(read.as_ref(), Some(&found));
    // Two budget slots in a row: the second waits the interval on tokio's clock.
    let started = std::time::Instant::now();
    rt.block_on(async {
        lookup.request_slot().await.map_err(|e| e.to_text())?;
        lookup.request_slot().await.map_err(|e| e.to_text())
    })
    .expect("slots");
    assert!(started.elapsed() >= std::time::Duration::from_millis(40));
    db.close();
    let _ = std::fs::remove_dir_all(&dir);
}

/// `lookup.settings = settings` (`SourceService.update_proxy`): every read sees the new settings,
/// so a lookup switched off hides its cached hint and resolves nothing.
#[test]
fn new_settings_reach_the_next_read() {
    let dir = folder("settings");
    let db = Arc::new(Database::open(dir.join("lookup.db"), "dtek-kyiv").expect("db"));
    let env = Env {
        limits: Limits {
            request_interval: 0.0,
            ..Limits::default()
        },
        ..Env::default()
    };
    let proxy = Proxy::default();
    let lookup = KyivGroupLookup::new(Arc::clone(&db), LookupSettings::default(), proxy, env)
        .expect("lookup");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("runtime");
    let ids = Some((PyInt::Small(449), PyInt::Small(19932)));
    let options = || ResolveOptions {
        verified_ids: ids.clone(),
        ..ResolveOptions::default()
    };
    let found = rt.block_on(lookup.resolve(&key(), options()));
    let found = found
        .map_err(|e| e.to_text())
        .expect("resolve")
        .expect("a hint");
    assert_eq!(lookup.cached(&key()).expect("cached"), Some(found.clone()));
    let off = LookupSettings {
        enabled: false,
        ..lookup.settings()
    };
    lookup.set_settings(off);
    assert!(!lookup.settings().enabled);
    assert_eq!(lookup.cached(&key()).expect("cached"), None);
    let resolved = rt.block_on(lookup.resolve(&key(), options()));
    assert_eq!(resolved.map_err(|e| e.to_text()).expect("resolve"), None);
    lookup.set_settings(LookupSettings::default());
    assert_eq!(lookup.cached(&key()).expect("cached"), Some(found));
    drop(lookup);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
