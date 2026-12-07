//! The typed API beyond what the recorded scripts reach: the text helpers, the prefix rules, the
//! delivery loop on tokio (start, stop, the one warning), and a service that enrolls a user and
//! delivers a state through a transport of its own. The recorded scripts (tests/cases.rs) prove
//! the service against the original; tests/transport.rs proves the broker connection.

use mqtt_push_rs::port::api::{
    Env, LOOP_WARNING, MqttService, MqttSettings, PREFIX_ERROR, Pending, PyError, PyValue,
    Transport, digest, iso_now, json, unavailable,
};
use std::sync::{Arc, Mutex};

fn settings(prefix: &str) -> MqttSettings {
    MqttSettings {
        host: "mqtt.example.com".into(),
        port: 8883,
        username: "service".into(),
        password: "service-secret".into(),
        ca_file: String::new(),
        topic_prefix: prefix.into(),
        scan_interval: 0.01,
    }
}

struct Folder(std::path::PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn store(name: &str) -> (Folder, Arc<client_db_rs::port::api::ClientStore>) {
    let folder = std::env::temp_dir().join(format!("mqtt-push-api-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).expect("folder");
    let db =
        db_rs::port::api::Database::open(folder.join("mqtt.db"), "dtek-kyiv").expect("database");
    let store = client_db_rs::port::api::ClientStore::new(Arc::new(db)).expect("store");
    (Folder(folder), Arc::new(store))
}

fn env(warnings: Arc<Mutex<Vec<String>>>) -> Env {
    Env {
        warn: Arc::new(move |m| warnings.lock().expect("warnings").push(m.to_string())),
        ..Env::system()
    }
}

#[derive(Default)]
struct Recorder {
    log: Mutex<Vec<String>>,
}

impl Transport for Recorder {
    fn connected(&self) -> bool {
        true
    }

    fn publish<'a>(
        &'a self,
        topic: &'a str,
        payload: &'a str,
        retain: bool,
    ) -> Pending<'a, Result<(), PyError>> {
        Box::pin(async move {
            self.log
                .lock()
                .expect("log")
                .push(format!("publish {topic} {retain} {payload}"));
            Ok(())
        })
    }

    fn control<'a>(
        &'a self,
        command: &'a PyValue,
        _: Option<&'a str>,
    ) -> Pending<'a, Result<PyValue, PyError>> {
        Box::pin(async move {
            let name = command
                .get("command")
                .map(PyValue::py_str)
                .unwrap_or_default();
            self.log
                .lock()
                .expect("log")
                .push(format!("control {name}"));
            Ok(PyValue::Dict(Default::default()))
        })
    }

    fn stop(&self) -> Pending<'_, ()> {
        Box::pin(async move { self.log.lock().expect("log").push("stop".into()) })
    }
}

#[test]
fn helpers_write_the_original_text() {
    let at = jiff::Timestamp::from_microsecond(1_700_000_000_000_001).expect("time");
    assert_eq!(iso_now(at), "2023-11-14T22:13:20.000001+00:00");
    let whole = jiff::Timestamp::from_second(1_700_000_000).expect("time");
    assert_eq!(iso_now(whole), "2023-11-14T22:13:20+00:00");
    assert_eq!(
        digest("dtek-data/production")[..12].to_string(),
        "8cbd30417fe7"
    );
    let value = PyValue::Dict(
        [
            ("b".to_string(), PyValue::Str("Дім".into())),
            ("a".to_string(), PyValue::Float(1.0)),
        ]
        .into(),
    );
    assert_eq!(json(&value), "{\"a\":1.0,\"b\":\"Дім\"}");
    assert_eq!(unavailable("x").to_string(), "MQTTUnavailable: x");
}

#[test]
fn prefixes_are_topic_namespaces() {
    let (_folder, store) = store("prefix");
    for bad in ["#", "a/+", "a//b", "", "/", &"x".repeat(129), "Київ", "a b"] {
        let made = MqttService::new(Arc::clone(&store), None, settings(bad), None, Env::system());
        assert_eq!(
            made.err().map(|e| e.to_string()),
            Some(format!("ValueError: {PREFIX_ERROR}")),
            "{bad:?}"
        );
    }
    let service = MqttService::new(
        store,
        None,
        settings("//dtek-data/production/"),
        None,
        Env::system(),
    )
    .expect("service");
    assert_eq!(service.prefix, "dtek-data/production");
    assert_eq!(service.username(7), "dtek-8cbd30417fe7-7");
    assert_eq!(
        service.topic(7, "+"),
        "dtek-data/production/users/7/addresses/+/state"
    );
    assert_eq!(
        service.notification_topic(7, 3),
        "dtek-data/production/users/7/addresses/3/notifications"
    );
    assert!(service.enabled() && !service.connected());
}

#[test]
fn the_loop_warns_once_and_stops_on_request() {
    let (_folder, store) = store("loop");
    let warnings = Arc::new(Mutex::new(Vec::new()));
    let mut service = MqttService::new(
        store,
        None,
        settings("dtek-data/test"),
        None,
        env(Arc::clone(&warnings)),
    )
    .expect("service");
    service.factory = Arc::new(|_, _| Err(PyError::new("OSError", "no broker")));
    let service = Arc::new(service);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let mut ticks = 0;
        service
            .run_with(|seconds| {
                assert_eq!(seconds, 0.01);
                ticks += 1;
                async move { ticks < 3 }
            })
            .await;
        assert_eq!(
            *warnings.lock().expect("warnings"),
            vec![LOOP_WARNING.to_string()]
        );
        let info = service.info(1).expect("info");
        assert_eq!(
            info.last_error,
            Some("MQTT temporarily unavailable; delivery will retry")
        );
        service.start();
        assert!(service.started());
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        service.stop().await;
        assert!(!service.started());
    });
    assert_eq!(warnings.lock().expect("warnings").len(), 1);
}

#[test]
fn enrollment_then_delivery_through_a_transport() {
    let (_folder, store) = store("deliver");
    let user: indexmap::IndexMap<String, PyValue> =
        [("id".to_string(), PyValue::Int(py_value::PyInt::Small(101)))].into();
    let (_, record) = store.login(&user).expect("login");
    let user_id = notifications_rs::port::api::int_field(&record, "id").expect("id");
    let link = store
        .link_address(user_id, "dtek-kyiv", "", "вул. Приклад", "1", "Дім")
        .expect("link");
    let physical =
        notifications_rs::port::api::int_field(&link, "address_subscription_id").expect("physical");
    store
        .db
        .transaction(|conn| {
            let state = r#"{"outage": {"kind": "none"}, "lines": []}"#;
            conn.execute_batch(&format!(
                "INSERT INTO address_street_responses(source_id,settlement,street,content_hash,raw_json,fetched_at,
                 last_checked_at,first_request_json,latest_request_json) VALUES('dtek-kyiv','','вул. Приклад','h','{{}}','t','t','{{}}','{{}}');
                 INSERT INTO address_snapshots(source_id,subscription_id,street_response_id,observed_at,content_hash,state_json)
                 VALUES('dtek-kyiv',{physical},1,'t','s','{state}');"
            ))
            .map_err(|e| PyError::new("OperationalError", e.to_string()))
        })
        .expect("snapshot");
    let transport = Arc::new(Recorder::default());
    let service = MqttService::new(
        Arc::clone(&store),
        None,
        settings("dtek-data/test"),
        Some(transport.clone()),
        Env::system(),
    )
    .expect("service");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let credentials = service.credentials(user_id).await.expect("credentials");
        assert_eq!(credentials.password.len(), 43);
        assert!(credentials.info.enrolled);
        service.tick().await.expect("tick");
        service.tick().await.expect("tick");
    });
    let log = transport.log.lock().expect("log").clone();
    let commands: Vec<&str> = log
        .iter()
        .filter_map(|l| l.strip_prefix("control "))
        .collect();
    assert_eq!(
        commands,
        [
            "createRole",
            "modifyRole",
            "createClient",
            "modifyClient",
            "enableClient"
        ]
    );
    let published: Vec<&String> = log.iter().filter(|l| l.starts_with("publish ")).collect();
    assert_eq!(published.len(), 1, "{log:?}");
    assert!(published[0].starts_with("publish dtek-data/test/users/1/addresses/1/state true {"));
    assert_eq!(service.info(user_id).expect("info").pending, 0);
}

#[test]
fn debug_redacts_mqtt_settings_and_credentials_passwords() {
    let cfg = settings("dtek-data/test");
    let cfg_dbg = format!("{cfg:?}");
    assert!(!cfg_dbg.contains("service-secret"), "{cfg_dbg}");
    assert!(cfg_dbg.contains("[redacted]"), "{cfg_dbg}");

    let (_folder, store) = store("redact-creds");
    let user: indexmap::IndexMap<String, PyValue> =
        [("id".to_string(), PyValue::Int(py_value::PyInt::Small(202)))].into();
    let (_, record) = store.login(&user).expect("login");
    let user_id = notifications_rs::port::api::int_field(&record, "id").expect("id");
    let transport = Arc::new(Recorder::default());
    let service = MqttService::new(
        Arc::clone(&store),
        None,
        cfg,
        Some(transport),
        Env::system(),
    )
    .expect("service");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let creds = service.credentials(user_id).await.expect("credentials");
        let creds_dbg = format!("{creds:?}");
        assert!(!creds_dbg.contains(&creds.password), "{creds_dbg}");
        assert!(creds_dbg.contains("[redacted]"), "{creds_dbg}");
        service.revoke(user_id).await.expect("revoke");
    });
}
