//! The harness export `script` (`src/port.rs`): the Rust twin of `record-env/mqtt_push_twin.py`,
//! which documents the `["mqtt", name, db]` step and its methods. Test scaffolding, like
//! `tests/`: it lives outside `src/` and is included with `#[path]`. Every other step is
//! client-db-rs's script ([`Clients`]), which is notifications-rs's.

use super::api::{
    AddressSettings, Addresses, Env, Factory, MqttService, MqttSettings, Pending, PyError, PyInt,
    PyValue, Transport, unavailable,
};
use address_state_view_rs::port::api::ReferenceSettings;
use client_db_rs::port::api::ClientStore;
use client_db_rs::port::harness::Clients;
use db_rs::port::api::Database;
use indexmap::IndexMap;
use notifications_rs::port::api::Env as StoreEnv;
use notifications_rs::port::harness::{Args, Extension, Kind::*, Methods, Store, enc};
use rusqlite::types::Value as Cell;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

/// `MQTT_METHODS` of the twin.
#[rustfmt::skip]
const MQTT_METHODS: Methods = &[
    ("configure", &[("settings", Any, false), ("addresses", Any, false), ("transport", Any, false)], false),
    ("set_broker", &[("connected", Any, false), ("fail_publish", Any, false), ("fail_command", Any, false), ("hooks", Any, false)], false),
    ("log", &[], false),
    ("credentials", &[("user_id", Int, true)], false),
    ("revoke", &[("user_id", Int, true)], false),
    ("tick", &[], false),
    ("sync_accounts", &[], false),
    ("scan", &[], false),
    ("info", &[("user_id", Int, true)], false),
    ("username", &[("user_id", Int, true)], false),
    ("topic", &[("user_id", Int, true), ("subscription_id", Any, false)], false),
    ("notification_topic", &[("user_id", Int, true), ("subscription_id", Any, false)], false),
    ("enabled", &[], false),
    ("connected", &[], false),
    ("acls", &[("user_id", Int, true)], false),
    ("publish_notification", &[("notice", Dict, true)], false),
    ("publish_claimed", &[("notification_id", Int, true), ("lease_seconds", Any, false)], false),
    ("run", &[("ticks", Int, true)], false),
    ("lifecycle", &[], false),
    ("deliveries", &[], false),
];

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn bad() -> PyError {
    PyError::new("TypeError", "malformed harness argument")
}

fn check(condition: bool) -> Result<(), PyError> {
    if condition { Ok(()) } else { Err(bad()) }
}

fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_string())
}

fn int(i: i64) -> PyValue {
    PyValue::Int(PyInt::Small(i))
}

fn list(items: Vec<PyValue>) -> PyValue {
    PyValue::List(items)
}

/// `datetime.now(timezone.utc)` at `secs` seconds after the epoch, to the microsecond.
pub fn at(secs: f64) -> jiff::Timestamp {
    let us = (secs * 1e6).round() as i64;
    jiff::Timestamp::from_microsecond(us).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
}

/// A hook: the `nth` call of a kind first runs `sql` on a connection of its own.
struct Hook {
    on: String,
    nth: i64,
    sql: String,
    params: Vec<Cell>,
}

#[derive(Default)]
struct BrokerState {
    connected: bool,
    fail_publish: Option<String>,
    fail_command: Option<(String, String)>,
    hooks: Vec<Hook>,
    calls: [i64; 2],
    log: Vec<PyValue>,
}

/// The twin's `Broker`: the fake transport.
struct Broker {
    path: PathBuf,
    state: Mutex<BrokerState>,
}

impl Broker {
    fn hook(&self, kind: usize) -> Result<(), PyError> {
        let due: Vec<(String, Vec<Cell>)> = {
            let mut state = lock(&self.state);
            state.calls[kind] += 1;
            let (n, name) = (state.calls[kind], ["publish", "control"][kind]);
            let due = state.hooks.iter().filter(|h| h.on == name && h.nth == n);
            due.map(|h| (h.sql.clone(), h.params.clone())).collect()
        };
        for (sql, params) in due {
            let error = |e: rusqlite::Error| py_sqlite::error(&e);
            let conn = rusqlite::Connection::open(&self.path).map_err(error)?;
            conn.busy_timeout(std::time::Duration::from_secs(5))
                .map_err(error)?;
            conn.execute(&sql, rusqlite::params_from_iter(params.iter()))
                .map_err(error)?;
        }
        Ok(())
    }

    fn log(&self, entry: PyValue) {
        lock(&self.state).log.push(entry);
    }
}

impl Transport for Broker {
    fn connected(&self) -> bool {
        lock(&self.state).connected
    }

    fn publish<'a>(
        &'a self,
        topic: &'a str,
        payload: &'a str,
        retain: bool,
    ) -> Pending<'a, Result<(), PyError>> {
        Box::pin(async move {
            self.hook(0)?;
            let fail = lock(&self.state).fail_publish.clone();
            match fail.as_deref() {
                Some("unavailable") => return Err(unavailable("MQTT delivery failed")),
                Some("other") => return Err(PyError::new("ValueError", "broker detail")),
                _ => {}
            }
            self.log(list(vec![
                s("publish"),
                s(topic),
                s(payload),
                PyValue::Bool(retain),
            ]));
            if fail.as_deref() == Some("lost_ack") {
                return Err(unavailable(
                    "Acknowledgment was lost after broker received state",
                ));
            }
            Ok(())
        })
    }

    fn control<'a>(
        &'a self,
        command: &'a PyValue,
        allow_error: Option<&'a str>,
    ) -> Pending<'a, Result<PyValue, PyError>> {
        Box::pin(async move {
            self.hook(1)?;
            let allow = allow_error.map_or(PyValue::Null, s);
            self.log(list(vec![s("control"), command.clone(), allow]));
            let name = command.get("command").cloned().unwrap_or(PyValue::Null);
            let fail = lock(&self.state).fail_command.clone();
            if let Some((failing, kind)) = fail
                && name == PyValue::Str(failing)
            {
                if kind == "other" {
                    return Err(PyError::new("ValueError", "broker detail"));
                }
                return Err(unavailable("MQTT broker rejected configuration"));
            }
            Ok(PyValue::Dict(IndexMap::from([(
                "command".to_string(),
                name,
            )])))
        })
    }

    fn stop(&self) -> Pending<'_, ()> {
        Box::pin(async move { self.log(list(vec![s("stop")])) })
    }
}

/// `addresses` of `configure`: `parent.source(id).enabled` and the optional `settings`.
struct FakeAddresses {
    sources: IndexMap<String, bool>,
    settings: AddressSettings,
}

impl Addresses for FakeAddresses {
    fn source_enabled(&self, source_id: &str) -> Option<bool> {
        self.sources.get(source_id).copied()
    }

    fn settings(&self) -> AddressSettings {
        self.settings.clone()
    }
}

fn number(value: &PyValue) -> bool {
    matches!(value, PyValue::Int(_) | PyValue::Float(_))
}

/// `_settings`: the given keys over the base configuration of tests/test_mqtt_push.py.
fn settings(value: &PyValue) -> Result<MqttSettings, PyError> {
    let mut out = MqttSettings {
        host: "mqtt.example.com".into(),
        port: 8883,
        username: "service".into(),
        password: "service-secret".into(),
        ca_file: String::new(),
        topic_prefix: "dtek-data/production".into(),
        scan_interval: 5.0,
    };
    let empty = IndexMap::new();
    let map = match value {
        PyValue::Null => &empty,
        PyValue::Dict(map) => map,
        _ => return Err(bad()),
    };
    for (name, item) in map {
        match (name.as_str(), item) {
            ("mqtt_scan_interval", PyValue::Float(x)) => out.scan_interval = *x,
            ("mqtt_port", PyValue::Int(PyInt::Small(port))) => out.port = *port,
            ("mqtt_host", PyValue::Str(t)) => out.host = t.clone(),
            ("mqtt_username", PyValue::Str(t)) => out.username = t.clone(),
            ("mqtt_password", PyValue::Str(t)) => out.password = t.clone(),
            ("mqtt_ca_file", PyValue::Str(t)) => out.ca_file = t.clone(),
            ("mqtt_topic_prefix", PyValue::Str(t)) => out.topic_prefix = t.clone(),
            _ => return Err(bad()),
        }
    }
    Ok(out)
}

/// `_addresses`.
fn addresses(value: &PyValue) -> Result<Option<Arc<dyn Addresses>>, PyError> {
    let map = match value {
        PyValue::Null => return Ok(None),
        PyValue::Dict(map) => map,
        _ => return Err(bad()),
    };
    check(map.keys().all(|k| k == "sources" || k == "settings"))?;
    let mut sources = IndexMap::new();
    match map.get("sources") {
        None => {}
        Some(PyValue::Dict(given)) => {
            for (id, enabled) in given {
                let PyValue::Bool(enabled) = enabled else {
                    return Err(bad());
                };
                sources.insert(id.clone(), *enabled);
            }
        }
        Some(_) => return Err(bad()),
    }
    let mut settings = AddressSettings::default();
    match map.get("settings") {
        None | Some(PyValue::Null) => {}
        Some(PyValue::Dict(given)) => {
            let mut reference = ReferenceSettings::default();
            for (name, item) in given {
                match (name.as_str(), item) {
                    ("group_lookup_enabled", PyValue::Bool(b)) => {
                        reference.group_lookup_enabled = *b
                    }
                    ("integration_state_max_age_seconds", v) if number(v) => {
                        settings.maximum_age = v.clone()
                    }
                    ("schedule_fallback_max_age_seconds", PyValue::Int(PyInt::Small(i))) => {
                        reference.max_age_seconds = *i as f64;
                    }
                    ("schedule_fallback_max_age_seconds", PyValue::Float(x)) => {
                        reference.max_age_seconds = *x
                    }
                    _ => return Err(bad()),
                }
            }
            settings.reference = reference;
        }
        Some(_) => return Err(bad()),
    }
    Ok(Some(Arc::new(FakeAddresses { sources, settings })))
}

fn hooks(value: &PyValue) -> Result<Vec<Hook>, PyError> {
    let items = match value {
        PyValue::Null => return Ok(Vec::new()),
        PyValue::List(items) => items,
        _ => return Err(bad()),
    };
    let mut out = Vec::new();
    for item in items {
        let PyValue::Dict(map) = item else {
            return Err(bad());
        };
        check(map.len() == 4)?;
        let (
            Some(PyValue::Str(on)),
            Some(PyValue::Int(PyInt::Small(nth))),
            Some(PyValue::Str(sql)),
            Some(PyValue::List(params)),
        ) = (
            map.get("on"),
            map.get("nth"),
            map.get("sql"),
            map.get("params"),
        )
        else {
            return Err(bad());
        };
        check(on == "publish" || on == "control")?;
        let mut cells = Vec::new();
        for p in params {
            cells.push(match p {
                PyValue::Null => Cell::Null,
                PyValue::Int(PyInt::Small(i)) => Cell::Integer(*i),
                PyValue::Float(x) => Cell::Real(*x),
                PyValue::Str(t) => Cell::Text(t.clone()),
                _ => return Err(bad()),
            });
        }
        out.push(Hook {
            on: on.clone(),
            nth: *nth,
            sql: sql.clone(),
            params: cells,
        });
    }
    Ok(out)
}

/// The transport of the last `configure`: given (`None`), or made on demand in a mode.
type Lazy = Arc<Mutex<Option<(Arc<Broker>, Option<String>)>>>;

/// The store of `["mqtt", name, db]`.
struct Harness {
    db: Arc<Database>,
    env: StoreEnv,
    now: jiff::Timestamp,
    broker: Arc<Broker>,
    lazy: Lazy,
    service: Mutex<Option<Arc<MqttService>>>,
    warnings: Arc<Mutex<Vec<String>>>,
}

fn runtime() -> Result<tokio::runtime::Runtime, PyError> {
    let built = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    built.map_err(|e| PyError::new("RuntimeError", e.to_string()))
}

fn block_on<T>(future: impl std::future::Future<Output = T>) -> Result<T, PyError> {
    Ok(runtime()?.block_on(future))
}

/// A cell as the twin encodes `dict(row)` values.
fn cell(value: &Cell) -> PyValue {
    match value {
        Cell::Null => PyValue::Null,
        Cell::Integer(i) => int(*i),
        Cell::Real(x) => PyValue::Float(*x),
        Cell::Text(t) => s(t),
        Cell::Blob(b) => {
            let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
            PyValue::Dict(IndexMap::from([("$hex".to_string(), s(&hex))]))
        }
    }
}

impl Harness {
    fn service(&self) -> Result<Arc<MqttService>, PyError> {
        lock(&self.service).clone().ok_or_else(bad)
    }

    fn factory(&self) -> Factory {
        let lazy = Arc::clone(&self.lazy);
        Arc::new(move |_: &MqttSettings, namespace: &str| {
            let (broker, mode) = lock(&lazy).clone().ok_or_else(bad)?;
            broker.log(list(vec![s("create"), s(namespace)]));
            match mode.as_deref() {
                Some("fail") | Some("start_fail") => Err(PyError::new("OSError", "no broker")),
                _ => {
                    broker.log(list(vec![s("start")]));
                    Ok(broker as Arc<dyn Transport>)
                }
            }
        })
    }

    fn configure(&self, a: &Args<'_>) -> Result<PyValue, PyError> {
        let (given, addresses) = (settings(a.any("settings"))?, addresses(a.any("addresses"))?);
        let one =
            |key: &str, value: PyValue| PyValue::Dict(IndexMap::from([(key.to_string(), value)]));
        let modes = [
            (one("broker", PyValue::Bool(true)), None),
            (one("lazy", s("ok")), Some("ok")),
            (one("lazy", s("fail")), Some("fail")),
            (one("lazy", s("start_fail")), Some("start_fail")),
        ];
        let transport = match a.any("transport") {
            PyValue::Null => &modes[0].0,
            other => other,
        };
        let mode = modes
            .iter()
            .find(|(spec, _)| py_ops::py_eq(spec, transport))
            .ok_or_else(bad)?
            .1;
        *lock(&self.lazy) = Some((Arc::clone(&self.broker), mode.map(str::to_string)));
        let store = ClientStore::with_env(Arc::clone(&self.db), self.env.clone())?;
        let tokens = Arc::clone(&self.env.tokens);
        let warnings = Arc::clone(&self.warnings);
        let now = self.now;
        let env = Env {
            clock: Arc::clone(&self.env.clock),
            now: Arc::new(move || now),
            token_hex: Arc::new(move |n| Ok(format!("hex{}", tokens(n)?))),
            token_urlsafe: Arc::clone(&self.env.tokens),
            warn: Arc::new(move |message| lock(&warnings).push(message.to_string())),
            spawn_blocking: Arc::new(|job| tokio::task::spawn_blocking(job)),
        };
        let transport = mode
            .is_none()
            .then(|| Arc::clone(&self.broker) as Arc<dyn Transport>);
        let mut service = MqttService::new(Arc::new(store), addresses, given, transport, env)?;
        service.factory = self.factory();
        *lock(&self.service) = Some(Arc::new(service));
        Ok(PyValue::Null)
    }

    fn set_broker(&self, a: &Args<'_>) -> Result<PyValue, PyError> {
        let connected = match a.or("connected", &PyValue::Bool(true)) {
            PyValue::Bool(b) => *b,
            _ => return Err(bad()),
        };
        let fail_publish = match a.any("fail_publish") {
            PyValue::Null => None,
            PyValue::Str(t) if ["unavailable", "lost_ack", "other"].contains(&t.as_str()) => {
                Some(t.clone())
            }
            _ => return Err(bad()),
        };
        let fail_command = match a.any("fail_command") {
            PyValue::Null => None,
            PyValue::List(pair) => match pair.as_slice() {
                [PyValue::Str(name), PyValue::Str(kind)]
                    if kind == "unavailable" || kind == "other" =>
                {
                    Some((name.clone(), kind.clone()))
                }
                _ => return Err(bad()),
            },
            _ => return Err(bad()),
        };
        let hooks = hooks(a.any("hooks"))?;
        let mut state = lock(&self.broker.state);
        (
            state.connected,
            state.fail_publish,
            state.fail_command,
            state.hooks,
        ) = (connected, fail_publish, fail_command, hooks);
        Ok(PyValue::Null)
    }

    fn topic(&self, a: &Args<'_>, notification: bool) -> Result<PyValue, PyError> {
        let id = match a.or("subscription_id", &s("+")) {
            PyValue::Int(PyInt::Small(i)) => i.to_string(),
            PyValue::Int(PyInt::Big(digits)) => digits.clone(),
            PyValue::Str(t) => t.clone(),
            _ => return Err(bad()),
        };
        let service = self.service()?;
        let user = a.int("user_id");
        Ok(s(&if notification {
            service.notification_topic(user, id)
        } else {
            service.topic(user, id)
        }))
    }

    fn run(&self, ticks: i64) -> Result<PyValue, PyError> {
        check((1..=5).contains(&ticks))?;
        let service = self.service()?;
        lock(&self.warnings).clear();
        let sleeps = Mutex::new(Vec::new());
        block_on(service.run_with(|seconds| {
            let mut slept = lock(&sleeps);
            slept.push(PyValue::Float(seconds));
            let more = (slept.len() as i64) < ticks;
            async move { more }
        }))?;
        let warnings = lock(&self.warnings).drain(..).map(|w| s(&w)).collect();
        let sleeps = sleeps.into_inner().unwrap_or_else(PoisonError::into_inner);
        Ok(PyValue::Dict(IndexMap::from([
            ("sleeps".to_string(), list(sleeps)),
            ("warnings".to_string(), list(warnings)),
        ])))
    }

    fn deliveries(&self) -> Result<PyValue, PyError> {
        let rows = self.db.read(|conn| {
            let error = |e: rusqlite::Error| py_sqlite::error(&e);
            let mut statement = conn
                .prepare("SELECT * FROM mqtt_deliveries ORDER BY topic")
                .map_err(error)?;
            let names: Vec<String> = statement
                .column_names()
                .iter()
                .map(|n| n.to_string())
                .collect();
            let mut cursor = statement.query([]).map_err(error)?;
            let mut out = Vec::new();
            while let Some(row) = cursor.next().map_err(error)? {
                let mut fields = IndexMap::new();
                for (i, name) in names.iter().enumerate() {
                    fields.insert(name.clone(), cell(&row.get::<_, Cell>(i).map_err(error)?));
                }
                out.push(PyValue::Dict(fields));
            }
            Ok(out)
        })?;
        Ok(list(rows))
    }
}

impl Store for Harness {
    fn methods(&self) -> Methods {
        MQTT_METHODS
    }

    fn call(&self, method: &str, a: &Args<'_>) -> Result<PyValue, PyError> {
        let user = a.int("user_id");
        let out = match method {
            "configure" => self.configure(a)?,
            "set_broker" => self.set_broker(a)?,
            "log" => list(std::mem::take(&mut lock(&self.broker.state).log)),
            "credentials" => block_on(self.service()?.credentials(user))??.to_py()?,
            "revoke" => block_on(self.service()?.revoke(user))?.map(|()| PyValue::Null)?,
            "tick" => block_on(self.service()?.tick())?.map(|()| PyValue::Null)?,
            "sync_accounts" => {
                block_on(self.service()?.sync_accounts())?.map(|()| PyValue::Null)?
            }
            "scan" => self.service()?.scan().map(|()| PyValue::Null)?,
            "info" => self.service()?.info(user)?.to_py()?,
            "username" => s(&self.service()?.username(user)),
            "topic" => self.topic(a, false)?,
            "notification_topic" => self.topic(a, true)?,
            "enabled" => PyValue::Bool(self.service()?.enabled()),
            "connected" => PyValue::Bool(self.service()?.connected()),
            "acls" => list(self.service()?.subscriber_acls(user)),
            "publish_notification" => {
                let PyValue::Dict(notice) = a.any("notice") else {
                    return Err(bad());
                };
                check(matches!(
                    notice.get("id"),
                    None | Some(PyValue::Int(PyInt::Small(_)))
                ))?;
                PyValue::Bool(block_on(self.service()?.publish_notification(notice))??)
            }
            "publish_claimed" => {
                let service = self.service()?;
                let lease =
                    notifications_rs::port::api::py::lease(a.or("lease_seconds", &int(60)))?;
                let notices = &service.store.notifications;
                match notices.claim_delivery(a.int("notification_id"), "mqtt", lease)? {
                    None => list(vec![PyValue::Bool(false), PyValue::Null]),
                    Some(notice) => {
                        let sent = block_on(service.publish_notification(&notice))??;
                        list(vec![PyValue::Bool(true), PyValue::Bool(sent)])
                    }
                }
            }
            "run" => self.run(a.int("ticks"))?,
            "lifecycle" => {
                let service = self.service()?;
                block_on(async {
                    service.start();
                    let started = service.started();
                    service.stop().await;
                    PyValue::Bool(started)
                })?
            }
            "deliveries" => self.deliveries()?,
            _ => return Err(PyError::new("AttributeError", method.to_string())),
        };
        Ok(enc(&out))
    }
}

/// The twin's `Mqtt` extension: `["mqtt", name, db]`, then client-db-rs's steps.
struct Mqtt {
    now: jiff::Timestamp,
    lazy: Lazy,
}

impl Extension for Mqtt {
    fn store(
        &self,
        op: &str,
        db: Arc<Database>,
        env: &StoreEnv,
    ) -> Option<Result<Arc<dyn Store>, PyError>> {
        if op != "mqtt" {
            return Clients.store(op, db, env);
        }
        let broker = Broker {
            path: db.path.clone(),
            state: Mutex::new(BrokerState {
                connected: true,
                ..BrokerState::default()
            }),
        };
        Some(Ok(Arc::new(Harness {
            db,
            env: env.clone(),
            now: self.now,
            broker: Arc::new(broker),
            lazy: Arc::clone(&self.lazy),
            service: Mutex::new(None),
            warnings: Arc::default(),
        })))
    }
}

/// Harness export `script(steps)`, the address view's clock at `now`.
pub fn script(
    steps: &serde_json::Value,
    now: jiff::Timestamp,
) -> Result<serde_json::Value, String> {
    let extension = Mqtt {
        now,
        lazy: Arc::default(),
    };
    notifications_rs::port::harness::script(steps, Some(&extension))
}
