//! The typed API beyond what the recorded scripts reach: the 20 s limit of one send (tokio's
//! paused clock), the system clocks and sleep, the worker on a multi-thread runtime, and the
//! worker over a real `MqttService` (the adapter rust/app uses). The recorded scripts
//! (tests/cases.rs) prove the worker and the sender against the original.

use indexmap::IndexMap;
use mqtt_push_rs::port::api::{MqttService, MqttSettings, Transport};
use notification_delivery_rs::port::api::{
    self, ConnectionFailed, Env, Mqtt, NotificationDelivery, Options, Pending, ResponseBody,
    SendError, Sender, TelegramDeliveryError, TelegramHttp, TelegramRequest, TelegramResponse,
    TelegramSender,
};
use notifications_rs::port::api::{NotificationStore, Record, int_field};
use py_value::{PyError, PyInt, PyValue};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const BOT: &str = "123456789:test_bot_token_24chars_0";

struct Folder(std::path::PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn store(name: &str) -> (Folder, Arc<client_db_rs::port::api::ClientStore>) {
    let folder = std::env::temp_dir().join(format!(
        "notification-delivery-api-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).expect("folder");
    let db = db_rs::port::api::Database::open(folder.join("n.db"), "dtek-kyiv").expect("database");
    let store = client_db_rs::port::api::ClientStore::new(Arc::new(db)).expect("store");
    (Folder(folder), Arc::new(store))
}

/// A user with one link on a street the catalogue lost: one pending notice per channel.
fn notice(store: &client_db_rs::port::api::ClientStore) -> i64 {
    let user: IndexMap<String, PyValue> =
        [("id".to_string(), PyValue::Int(PyInt::Small(12345)))].into();
    let (_, record) = store.login(&user).expect("login");
    let user_id = int_field(&record, "id").expect("id");
    store
        .link_address(user_id, "dtek-kyiv", "", "вул. Приклад", "1", "Дім")
        .expect("link");
    let street = (String::new(), "вул. Приклад".to_string());
    store
        .notifications
        .sync_catalog("dtek-kyiv", &[street], &[], None)
        .expect("catalog");
    user_id
}

/// An HTTP layer that never answers.
struct Silent;

struct NoBody;

impl ResponseBody for NoBody {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, ConnectionFailed> {
        std::future::pending().await
    }
}

impl TelegramHttp for Silent {
    type Body = NoBody;

    async fn post(&self, _: TelegramRequest) -> Result<TelegramResponse<NoBody>, ConnectionFailed> {
        std::future::pending().await
    }

    async fn aclose(&self) {}
}

/// An HTTP layer whose body never ends after its head.
struct Stalled;

impl TelegramHttp for Stalled {
    type Body = NoBody;

    async fn post(&self, _: TelegramRequest) -> Result<TelegramResponse<NoBody>, ConnectionFailed> {
        Ok(TelegramResponse {
            status: 200,
            headers: py_httpx::Headers::default(),
            body: NoBody,
        })
    }

    async fn aclose(&self) {}
}

fn record(pairs: &[(&str, PyValue)]) -> Record {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn one_send_gives_up_after_twenty_seconds() {
    let notice = record(&[
        ("telegram_id", PyValue::Int(PyInt::Small(5))),
        ("message", PyValue::Str("m".into())),
    ]);
    let failed = Err(SendError::Delivery(TelegramDeliveryError::new(
        "Telegram connection failed",
    )));
    for sender in [
        Box::new(TelegramSender::new(BOT, Silent).expect("sender")) as Box<dyn Sender>,
        Box::new(TelegramSender::new(BOT, Stalled).expect("sender")),
    ] {
        let start = tokio::time::Instant::now();
        assert_eq!(sender.send(&notice).await, failed);
        assert_eq!(start.elapsed(), api::SEND_TIMEOUT);
    }
}

#[test]
fn the_request_is_httpx_json_with_the_bot_url() {
    let sender = TelegramSender::new(&format!(" {BOT} ,other"), Silent).expect("sender");
    let request = sender.request(12345, "Дім \"1\"");
    assert_eq!(
        request.url,
        format!("https://api.telegram.org/bot{BOT}/sendMessage")
    );
    let body = "{\"chat_id\":12345,\"text\":\"Дім \\\"1\\\"\",\"link_preview_options\":{\"is_disabled\":true}}";
    assert_eq!(String::from_utf8_lossy(&request.body), body);
    let names: Vec<&str> = request.headers.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        names,
        [
            "Host",
            "Accept",
            "Accept-Encoding",
            "Connection",
            "User-Agent",
            "Content-Length",
            "Content-Type"
        ]
    );
    assert_eq!(request.headers[5].1, body.len().to_string());
    // Debug keeps the credential (and the message) out of logs.
    let shown = format!("{request:?}");
    assert!(!shown.contains("token_for") && !shown.contains("123456789") && !shown.contains("Дім"));
    assert!(shown.contains("url: \"https://api.telegram.org/[redacted]\""));
    assert!(shown.contains(&format!("body: {} bytes", body.len())));
    for url in ["bot123456789:secret", "https://u:p@host/x", "https://host"] {
        let other = TelegramRequest {
            url: url.to_string(),
            ..request.clone()
        };
        let shown = format!("{other:?}");
        assert!(
            !shown.contains("secret") && !shown.contains("u:p") && shown.contains("[redacted]")
        );
    }
    let error = TelegramSender::new("", Silent).err().map(|e| e.to_string());
    assert_eq!(
        error.as_deref(),
        Some("ValueError: Telegram bot credential is not configured correctly")
    );
}

#[tokio::test(start_paused = true)]
async fn the_system_sleep_takes_any_float() {
    let env = Env::system();
    let start = tokio::time::Instant::now();
    (env.sleep)(-1.0).await;
    (env.sleep)(f64::NAN).await;
    assert_eq!(start.elapsed(), Duration::ZERO);
    (env.sleep)(1.5).await;
    assert_eq!(start.elapsed(), Duration::from_millis(1500));
    let forever = tokio::time::timeout(Duration::from_secs(3600), (env.sleep)(f64::INFINITY));
    assert!(forever.await.is_err());
    assert!((env.clock)() > 1.7e9);
    let before = (env.monotonic)();
    assert!(before >= 0.0 && (env.monotonic)() >= before);
}

/// A sender that records the notices and closes once.
#[derive(Default)]
struct Recorder {
    sent: Mutex<Vec<Record>>,
    closed: Mutex<u32>,
}

impl Sender for Recorder {
    fn send<'a>(&'a self, notice: &'a Record) -> Pending<'a, Result<(), SendError>> {
        Box::pin(async move {
            self.sent.lock().expect("sent").push(notice.clone());
            Ok(())
        })
    }

    fn aclose(&self) -> Pending<'_, ()> {
        Box::pin(async move { *self.closed.lock().expect("closed") += 1 })
    }
}

fn options(sender: Option<Arc<dyn Sender>>, made: Arc<Recorder>, env: Env) -> Options {
    Options {
        telegram_sender: sender,
        factory: Arc::new(move |token: &str| {
            assert_eq!(token, BOT);
            Ok(Arc::clone(&made) as Arc<dyn Sender>)
        }),
        enable_telegram: true,
        env,
        scan_interval: 0.01,
    }
}

#[test]
fn the_loops_run_on_a_multi_thread_runtime_and_stop_closes_the_own_sender() {
    let (_folder, clients) = store("loops");
    notice(&clients);
    let made = Arc::new(Recorder::default());
    let warnings = Arc::new(Mutex::new(Vec::new()));
    let warned = Arc::clone(&warnings);
    let env = Env {
        warn: Arc::new(move |m| warned.lock().expect("warnings").push(m.to_string())),
        ..Env::system()
    };
    let store = Arc::clone(&clients.notifications);
    let worker = Arc::new(NotificationDelivery::new(
        store,
        Arc::new(|| BOT.to_string()),
        None,
        options(None, Arc::clone(&made), env),
    ));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        worker.start();
        let first = worker.task_handle().map(|t| t.id());
        worker.start();
        assert_eq!(worker.task_handle().map(|t| t.id()), first);
        for _ in 0..500 {
            if !made.sent.lock().expect("sent").is_empty() && worker.has_sender() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(api::current_task_name(), None);
        worker.stop().await;
    });
    assert_eq!(made.sent.lock().expect("sent").len(), 1);
    assert_eq!(*made.closed.lock().expect("closed"), 1);
    assert!(!worker.has_task() && !worker.has_sender());
    assert!(warnings.lock().expect("warnings").is_empty());
}

/// A broker that takes every command and message.
#[derive(Default)]
struct Broker {
    log: Mutex<Vec<String>>,
}

impl Transport for Broker {
    fn connected(&self) -> bool {
        true
    }

    fn publish<'a>(
        &'a self,
        topic: &'a str,
        payload: &'a str,
        retain: bool,
    ) -> mqtt_push_rs::port::api::Pending<'a, Result<(), PyError>> {
        Box::pin(async move {
            let entry = format!("publish {topic} {retain} {payload}");
            self.log.lock().expect("log").push(entry);
            Ok(())
        })
    }

    fn control<'a>(
        &'a self,
        _: &'a PyValue,
        _: Option<&'a str>,
    ) -> mqtt_push_rs::port::api::Pending<'a, Result<PyValue, PyError>> {
        Box::pin(async move { Ok(PyValue::Dict(Default::default())) })
    }

    fn stop(&self) -> mqtt_push_rs::port::api::Pending<'_, ()> {
        Box::pin(async {})
    }
}

#[test]
fn the_worker_publishes_through_a_real_mqtt_service() {
    let (_folder, clients) = store("mqtt");
    let user_id = notice(&clients);
    let broker = Arc::new(Broker::default());
    let settings = MqttSettings {
        host: "mqtt.example.com".into(),
        port: 8883,
        username: "service".into(),
        password: "service-secret".into(),
        ca_file: String::new(),
        topic_prefix: "dtek-data/test".into(),
        scan_interval: 5.0,
    };
    let service = MqttService::new(
        Arc::clone(&clients),
        None,
        settings,
        Some(broker.clone()),
        mqtt_push_rs::port::api::Env::system(),
    )
    .expect("service");
    let service = Arc::new(service);
    let made = Arc::new(Recorder::default());
    let store: Arc<NotificationStore> = Arc::clone(&clients.notifications);
    let worker = NotificationDelivery::new(
        Arc::clone(&store),
        Arc::new(String::new),
        Some(Arc::clone(&service) as Arc<dyn Mqtt>),
        options(None, made, Env::system()),
    );
    assert!(worker.mqtt_enabled() && !worker.telegram_enabled());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        service.credentials(user_id).await.expect("credentials");
        worker.tick().await;
        worker.tick().await;
    });
    let log = broker.log.lock().expect("log").clone();
    let published: Vec<&String> = log
        .iter()
        .filter(|l| l.contains("/notifications "))
        .collect();
    assert_eq!(published.len(), 1, "{log:?}");
    assert!(
        published[0]
            .starts_with("publish dtek-data/test/users/1/addresses/1/notifications false {")
    );
    assert!(
        store
            .pending_delivery("mqtt", 20)
            .expect("pending")
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_ticks_offload_sqlite_cleanly_on_multithread_runtime() {
    let (_folder, clients) = store("mt-blocking");
    let user_id = notice(&clients);
    let broker = Arc::new(Broker::default());
    let settings = MqttSettings {
        host: "mqtt.example.com".into(),
        port: 8883,
        username: "service".into(),
        password: "service-secret".into(),
        ca_file: String::new(),
        topic_prefix: "dtek-data/test".into(),
        scan_interval: 5.0,
    };
    let service = Arc::new(
        MqttService::new(
            Arc::clone(&clients),
            None,
            settings,
            Some(broker.clone()),
            mqtt_push_rs::port::api::Env::system(),
        )
        .expect("service"),
    );
    let made = Arc::new(Recorder::default());
    let store: Arc<NotificationStore> = Arc::clone(&clients.notifications);
    let worker = NotificationDelivery::new(
        Arc::clone(&store),
        Arc::new(|| BOT.to_string()),
        Some(Arc::clone(&service) as Arc<dyn Mqtt>),
        options(None, made, Env::system()),
    );
    service.credentials(user_id).await.expect("credentials");
    worker.tick().await;
    assert!(
        store
            .pending_delivery("mqtt", 20)
            .expect("pending")
            .is_empty()
    );
    worker.stop().await;
}
