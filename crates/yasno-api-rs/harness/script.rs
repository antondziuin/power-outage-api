//! The Rust twin of `record-env/yasno_api_twin.py` (its docstring describes the case and the
//! steps): the endpoints of [`super::api`] over a scripted [`Yasno`] stand-in that records each
//! call and gives the step's outcome, as the Python twin calls the original router's endpoint
//! functions over its stand-in of `YasnoService`.

use super::api::{self, Called, Error, Reply, Yasno};
use core_runtime::sse::{Drain, Flavor, Subscription};
use futures_util::StreamExt;
use proxy_rs::port::api::ProxyError;
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyInt, PyValue};
use request_models::Model;
use request_models::yasno_api::{AddressCreate, NotificationsUpdate, OutageQuery};
use serde_json::{Map, Value as Json, json};
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use yasno_client_rs::port::api::YasnoError;
use yasno_service_rs::port::api::Failure;

/// The classes of the Python twin's `CLASSES` that are not httpx's.
const PLAIN: [&str; 10] = [
    "YasnoNotAuthorized",
    "YasnoDisabled",
    "ValueError",
    "UnicodeError",
    "JSONDecodeError",
    "RuntimeError",
    "TypeError",
    "AttributeError",
    "OverflowError",
    "OperationalError",
];
/// httpx's classes of `CLASSES`.
const HTTPX: [&str; 6] = [
    "ConnectError",
    "ReadTimeout",
    "RemoteProtocolError",
    "ProxyError",
    "HTTPStatusError",
    "InvalidURL",
];

struct Malformed;

fn check(condition: bool) -> Result<(), Malformed> {
    condition.then_some(()).ok_or(Malformed)
}

fn py(value: &Json) -> PyValue {
    from_bridge(value).unwrap_or(PyValue::Null)
}

fn text(value: &Json) -> Result<String, Malformed> {
    value.as_str().map(str::to_string).ok_or(Malformed)
}

fn opt_text(value: &Json) -> Result<Option<String>, Malformed> {
    match value {
        Json::Null => Ok(None),
        other => text(other).map(Some),
    }
}

/// The exception of a `{"raise": [class, message, ...]}` outcome.
fn failure(spec: &Json) -> Result<Failure, Malformed> {
    let spec = spec.as_array().ok_or(Malformed)?;
    let class = spec.first().and_then(Json::as_str).ok_or(Malformed)?;
    let message = text(spec.get(1).ok_or(Malformed)?)?;
    match class {
        "YasnoError" | "YasnoAuthError" => {
            check(spec.len() == 3)?;
            let status = spec[2].as_i64().ok_or(Malformed)?;
            Ok(Failure::Yasno(YasnoError {
                auth: class == "YasnoAuthError",
                status,
                message,
            }))
        }
        "GoogleYasnoError" => {
            check(spec.len() == 2)?;
            Ok(Failure::Py(PyError::new("YasnoError", message)))
        }
        "KeyError" => {
            check(spec.len() == 2)?;
            Ok(Failure::Py(PyError::new(
                "KeyError",
                py_text::repr(&message),
            )))
        }
        class if HTTPX.contains(&class) => {
            check(spec.len() == 2)?;
            Ok(Failure::Http(ProxyError::new(class, message)))
        }
        _ => {
            check(spec.len() == 2)?;
            let class = PLAIN.iter().find(|c| **c == class).ok_or(Malformed)?;
            Ok(Failure::Py(PyError::new(class, message)))
        }
    }
}

#[derive(Default)]
struct State {
    calls: Vec<Json>,
    outcome: Json,
    events: Vec<PyValue>,
    valid: VecDeque<bool>,
    malformed: bool,
}

/// The stand-in of `YasnoService`.
#[derive(Default)]
struct Fake(Arc<Mutex<State>>);

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn kwargs(pairs: Vec<(&str, Json)>) -> Map<String, Json> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn int(id: &PyInt) -> Json {
    to_bridge(&PyValue::Int(id.clone()))
}

fn opt_int(id: Option<&PyInt>) -> Json {
    id.map_or(Json::Null, int)
}

fn ready<T: Send>(value: T) -> impl Future<Output = T> + Send {
    std::future::ready(value)
}

impl Fake {
    fn record(&self, name: &str, args: Vec<Json>, kwargs: Map<String, Json>) {
        lock(&self.0).calls.push(json!([name, args, kwargs]));
    }

    fn give(&self, name: &str, args: Vec<Json>, kwargs: Map<String, Json>) -> Called<PyValue> {
        self.record(name, args, kwargs);
        let mut state = lock(&self.0);
        let outcome = state.outcome.as_object().filter(|o| o.len() == 1).cloned();
        let given = match outcome {
            Some(o) if o.contains_key("ok") => Ok(py(&o["ok"])),
            Some(o) if o.contains_key("raise") => match failure(&o["raise"]) {
                Ok(failure) => Err(Error::Raised(failure)),
                Err(Malformed) => Err(Error::NotPorted),
            },
            _ => Err(Error::NotPorted),
        };
        if matches!(given, Err(Error::NotPorted)) {
            state.malformed = true;
        }
        given
    }

    fn plain(&self, name: &str) -> impl Future<Output = Called<PyValue>> + Send {
        ready(self.give(name, vec![], Map::new()))
    }
}

/// The stand-in's queue: the step's events, then nothing; dropping it records `unsubscribe`.
struct Queue {
    events: VecDeque<PyValue>,
    state: Arc<Mutex<State>>,
}

impl Subscription for Queue {
    type Event = PyValue;

    fn recv(&mut self) -> impl Future<Output = Option<PyValue>> + Send {
        let next = self.events.pop_front();
        async move {
            match next {
                Some(event) => Some(event),
                // An empty queue waits; a step never pulls past its events.
                None => std::future::pending().await,
            }
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        lock(&self.state).calls.push(json!(["unsubscribe", [], {}]));
    }
}

impl Yasno for Fake {
    type Queue = Queue;

    fn status(&self) -> Called<PyValue> {
        self.give("status", vec![], Map::new())
    }

    fn init_auth(
        &self,
        redirect_uri: Option<&str>,
    ) -> impl Future<Output = Called<PyValue>> + Send {
        ready(self.give(
            "init_auth",
            vec![],
            kwargs(vec![("redirect_uri", json!(redirect_uri))]),
        ))
    }

    fn complete_auth(
        &self,
        code: &str,
        state: &str,
        redirect_uri: Option<Option<&str>>,
    ) -> impl Future<Output = Called<PyValue>> + Send {
        let named = redirect_uri.map(|uri| ("redirect_uri", json!(uri)));
        let args = vec![json!(code), json!(state)];
        ready(self.give("complete_auth", args, kwargs(named.into_iter().collect())))
    }

    fn logout(&self) -> impl Future<Output = Called<()>> + Send {
        ready(self.give("logout", vec![], Map::new()).map(|_| ()))
    }

    fn get_addresses(&self) -> impl Future<Output = Called<PyValue>> + Send {
        self.plain("get_addresses")
    }

    fn add_address(
        &self,
        ids: [i64; 5],
        label: &str,
    ) -> impl Future<Output = Called<PyValue>> + Send {
        let names = ["region_id", "dso_id", "city_id", "street_id", "house_id"];
        let mut named: Vec<(&str, Json)> = names.into_iter().zip(ids.map(|id| json!(id))).collect();
        named.push(("label", json!(label)));
        ready(self.give("add_address", vec![], kwargs(named)))
    }

    fn remove_address(&self, address_id: &PyInt) -> impl Future<Output = Called<PyValue>> + Send {
        ready(self.give("remove_address", vec![int(address_id)], Map::new()))
    }

    fn get_notification_settings(&self) -> impl Future<Output = Called<PyValue>> + Send {
        self.plain("get_notification_settings")
    }

    fn set_notification_settings(
        &self,
        enabled: bool,
        at_night: bool,
    ) -> impl Future<Output = Called<PyValue>> + Send {
        let named = kwargs(vec![
            ("enabled", json!(enabled)),
            ("at_night", json!(at_night)),
        ]);
        ready(self.give("set_notification_settings", vec![], named))
    }

    fn get_planned_outages(
        &self,
        address_id: &PyInt,
    ) -> impl Future<Output = Called<PyValue>> + Send {
        ready(self.give("get_planned_outages", vec![int(address_id)], Map::new()))
    }

    fn get_current_slots(&self) -> impl Future<Output = Called<PyValue>> + Send {
        self.plain("get_current_slots")
    }

    fn get_probable_outages(
        &self,
        query: &OutageQuery,
    ) -> impl Future<Output = Called<PyValue>> + Send {
        let named = kwargs(vec![
            ("region_id", opt_int(query.region_id.as_ref())),
            ("dso_id", opt_int(query.dso_id.as_ref())),
            ("group", json!(query.group)),
            ("subgroup", json!(query.subgroup)),
        ]);
        ready(self.give("get_probable_outages", vec![], named))
    }

    fn get_regions(&self) -> impl Future<Output = Called<PyValue>> + Send {
        self.plain("get_regions")
    }

    fn search(&self, ids: &[i64], q: Option<&str>) -> impl Future<Output = Called<PyValue>> + Send {
        let names = ["region_id", "dso_id", "city_id", "street_id"];
        let name = match ids.len() {
            2 => "search_cities",
            3 => "search_streets",
            _ => "search_houses",
        };
        let mut named: Vec<(&str, Json)> = names
            .into_iter()
            .zip(ids.iter().map(|id| json!(id)))
            .collect();
        named.push(("q", json!(q)));
        ready(self.give(name, vec![], kwargs(named)))
    }

    fn pushes(&self, since_id: i64, limit: i64, only_outages: bool) -> Called<PyValue> {
        let named = kwargs(vec![
            ("since_id", json!(since_id)),
            ("limit", json!(limit)),
            ("only_outages", json!(only_outages)),
        ]);
        self.give("pushes", vec![], named)
    }

    fn subscribe(&self) -> Queue {
        self.record("subscribe", vec![], Map::new());
        let events = std::mem::take(&mut lock(&self.0).events);
        Queue {
            events: events.into(),
            state: Arc::clone(&self.0),
        }
    }
}

fn model<M: Model>(value: &Json) -> Result<M, Malformed> {
    check(value.is_object())?;
    M::model_validate(&py(value)).map_err(|_| Malformed)
}

fn int_param(value: &Json) -> Result<PyInt, Malformed> {
    match &py(value) {
        PyValue::Int(id) => Ok(id.clone()),
        _ => Err(Malformed),
    }
}

fn small(value: &Json) -> Result<i64, Malformed> {
    match int_param(value)? {
        PyInt::Small(n) => Ok(n),
        PyInt::Big(_) => Err(Malformed),
    }
}

fn ids(value: &Json, count: usize) -> Result<Vec<i64>, Malformed> {
    let values = value.as_array().ok_or(Malformed)?;
    check(values.len() == count)?;
    values.iter().map(small).collect()
}

/// What a step's endpoint gave, as the Python twin writes it.
fn answer(reply: Reply) -> Result<Map<String, Json>, Malformed> {
    let mut out = Map::new();
    match reply {
        Reply::Value(value) => out.insert("ok".into(), to_bridge(&value)),
        Reply::Http(status, detail) => out.insert("http".into(), json!([status, detail])),
        Reply::Redirect => {
            let head = api::redirect_head().map_err(|_| Malformed)?;
            out.insert("redirect".into(), json!([303, fields(&head)]))
        }
        Reply::Unhandled(line) => out.insert("error".into(), json!(line)),
        Reply::NotPorted => return Err(Malformed),
    };
    Ok(out)
}

fn fields(head: &starlette_compat::headers::RawHeaders) -> Vec<Json> {
    head.fields()
        .iter()
        .map(|(k, v)| json!([String::from_utf8_lossy(k), String::from_utf8_lossy(v)]))
        .collect()
}

async fn stream(
    fake: &Arc<Fake>,
    events: &Json,
    valid: &Json,
) -> Result<Map<String, Json>, Malformed> {
    let events = events.as_array().ok_or(Malformed)?;
    let valid = valid.as_array().ok_or(Malformed)?;
    check(events.len() <= 50)?;
    let valid: Vec<bool> = valid
        .iter()
        .map(|v| v.as_bool().ok_or(Malformed))
        .collect::<Result<_, _>>()?;
    {
        let mut state = lock(&fake.0);
        state.events = events.iter().map(py).collect();
        state.valid = valid.into();
    }
    let head = Flavor::Yasno.head().map_err(|_| Malformed)?;
    let state = Arc::clone(&fake.0);
    let still_valid = move || lock(&state).valid.pop_front().unwrap_or(true);
    let mut body = Box::pin(api::stream(Arc::clone(fake), still_valid, Drain::new()));
    let (mut frames, mut end) = (Vec::new(), "open".to_string());
    for _ in 0..events.len() {
        match body.next().await {
            None => {
                end = "end".into();
                break;
            }
            Some(Err(error)) => {
                end = format!("error: {error}");
                break;
            }
            Some(Ok(bytes)) => frames.push(json!(String::from_utf8_lossy(&bytes))),
        }
    }
    drop(body);
    let mut out = Map::new();
    out.insert("head".into(), json!(fields(&head)));
    out.insert("frames".into(), json!(frames));
    out.insert("end".into(), json!(end));
    Ok(out)
}

async fn call(svc: &Fake, op: &str, params: &[Json]) -> Result<Reply, Malformed> {
    Ok(match (op, params) {
        ("status", []) => api::status(svc),
        ("init", [uri]) => api::auth_init(svc, opt_text(uri)?.as_deref()).await,
        ("callback", [code, state, uri]) => {
            let uri = opt_text(uri)?;
            api::auth_callback(svc, &text(code)?, &text(state)?, uri.as_deref()).await
        }
        ("browser", [code, state]) => api::browser_callback(svc, &text(code)?, &text(state)?).await,
        ("logout", []) => api::logout(svc).await,
        ("addresses", []) => api::addresses(svc).await,
        ("add", [body]) => api::add_address(svc, &model::<AddressCreate>(body)?).await,
        ("remove", [id]) => api::remove_address(svc, &int_param(id)?).await,
        ("settings", []) => api::notification_settings(svc).await,
        ("notifications", [body]) => {
            api::notifications(svc, &model::<NotificationsUpdate>(body)?).await
        }
        ("planned", [id]) => api::planned_outages(svc, &int_param(id)?).await,
        ("slots", []) => api::current_slots(svc).await,
        ("outages", [query]) => api::outages(svc, &model::<OutageQuery>(query)?).await,
        ("regions", []) => api::regions(svc).await,
        ("cities", [given, q]) => api::search(svc, &ids(given, 2)?, opt_text(q)?.as_deref()).await,
        ("streets", [given, q]) => api::search(svc, &ids(given, 3)?, opt_text(q)?.as_deref()).await,
        ("houses", [given, q]) => api::search(svc, &ids(given, 4)?, opt_text(q)?.as_deref()).await,
        ("pushes", [since_id, limit, outages]) => {
            let outages = outages.as_bool().ok_or(Malformed)?;
            api::pushes(svc, small(since_id)?, small(limit)?, outages)
        }
        _ => return Err(Malformed),
    })
}

async fn step(fake: &Arc<Fake>, step: &Json) -> Result<Json, Malformed> {
    let step = step.as_array().ok_or(Malformed)?;
    let op = step.first().and_then(Json::as_str).ok_or(Malformed)?;
    let args = &step[1..];
    lock(&fake.0).calls.clear();
    let mut out = if op == "stream" {
        check(args.len() == 2)?;
        stream(fake, &args[0], &args[1]).await?
    } else {
        let (outcome, params) = args.split_last().ok_or(Malformed)?;
        lock(&fake.0).outcome = outcome.clone();
        let reply = call(fake, op, params).await?;
        if std::mem::take(&mut lock(&fake.0).malformed) {
            return Err(Malformed);
        }
        answer(reply)?
    };
    let calls = std::mem::take(&mut lock(&fake.0).calls);
    // The Python twin's key order: the calls first.
    let mut first = Map::new();
    first.insert("calls".into(), Json::Array(calls));
    first.append(&mut out);
    Ok(Json::Object(first))
}

/// Runs a case (see the module documentation).
pub fn run(case: &Json) -> Result<Json, String> {
    let malformed = || "TypeError: malformed case".to_string();
    let steps = case
        .get("steps")
        .and_then(Json::as_array)
        .ok_or_else(malformed)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))?;
    let fake = Arc::new(Fake::default());
    runtime.block_on(async {
        let mut results = Vec::new();
        for item in steps {
            results.push(step(&fake, item).await.map_err(|Malformed| malformed())?);
        }
        Ok(json!({ "steps": results }))
    })
}
