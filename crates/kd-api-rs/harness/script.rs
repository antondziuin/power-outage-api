//! The Rust twin of `record-env/kd_api_twin.py` (its docstring describes the case and the steps):
//! the endpoints of [`super::api`] over a scripted [`Kd`] stand-in that records each call and
//! gives the step's outcome, as the Python twin calls the original router's endpoint functions
//! over its stand-in of `KdService`.

use super::api::{self, Called, Error, Kd, Reply};
use core_runtime::sse::{Drain, Flavor, Subscription, flush_padding};
use futures_util::StreamExt;
use kd_client_rs::port::api::{Captcha, KdError};
use kd_service_rs::port::api::Failure;
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyInt, PyValue};
use request_models::Model;
use request_models::kd_api::{
    LoginRequest, NotificationsUpdate, SubscriptionCreate, VerifyRequest,
};
use serde_json::{Map, Value as Json, json};
use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The classes the Python twin makes with `str(exc)` equal to the message (`CLASSES`).
const CLASSES: [&str; 20] = [
    "KdNotAuthorized",
    "KdDisabled",
    "ValueError",
    "UnicodeError",
    "JSONDecodeError",
    "ConnectError",
    "ConnectTimeout",
    "ReadTimeout",
    "RemoteProtocolError",
    "ProxyError",
    "DecodingError",
    "TooManyRedirects",
    "HTTPStatusError",
    "InvalidURL",
    "GoogleError",
    "RuntimeError",
    "TypeError",
    "AttributeError",
    "OverflowError",
    "OperationalError",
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

/// The exception of a `{"raise": [class, message, ...]}` outcome.
fn failure(spec: &Json) -> Result<Failure, Malformed> {
    let spec = spec.as_array().ok_or(Malformed)?;
    let class = spec.first().and_then(Json::as_str).ok_or(Malformed)?;
    let message = text(spec.get(1).ok_or(Malformed)?)?;
    match class {
        "KdError" => {
            check(spec.len() == 3)?;
            let status = spec[2].as_i64().ok_or(Malformed)?;
            Ok(Failure::Kd(Box::new(KdError {
                status,
                message,
                captcha: None,
            })))
        }
        "KdCaptchaRequired" => {
            check(spec.len() == 4)?;
            let message = if message.is_empty() {
                "Потрібна reCAPTCHA".to_string()
            } else {
                message
            };
            let captcha = Captcha {
                link: py(&spec[2]),
                site_key: text(&spec[3])?,
            };
            Ok(Failure::Kd(Box::new(KdError {
                status: 423,
                message,
                captcha: Some(captcha),
            })))
        }
        _ => {
            check(spec.len() == 2)?;
            let class = CLASSES.iter().find(|c| **c == class).ok_or(Malformed)?;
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

/// The stand-in of `KdService`.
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

    fn ready<T>(value: T) -> impl Future<Output = T> + Send
    where
        T: Send,
    {
        std::future::ready(value)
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

impl Kd for Fake {
    type Queue = Queue;

    fn status(&self) -> Called<PyValue> {
        self.give("status", vec![], Map::new())
    }

    fn request_code(
        &self,
        phone: &str,
        recaptcha_token: Option<&str>,
    ) -> impl Future<Output = Called<PyValue>> + Send {
        let named = recaptcha_token.map(|t| ("recaptcha_token", json!(t)));
        let given = self.give(
            "request_code",
            vec![json!(phone)],
            kwargs(named.into_iter().collect()),
        );
        Self::ready(given)
    }

    fn verify(
        &self,
        phone: &str,
        code: &str,
        recaptcha_token: Option<&str>,
    ) -> impl Future<Output = Called<PyValue>> + Send {
        let named = recaptcha_token.map(|t| ("recaptcha_token", json!(t)));
        let args = vec![json!(phone), json!(code)];
        Self::ready(self.give("verify", args, kwargs(named.into_iter().collect())))
    }

    fn logout(&self) -> impl Future<Output = Called<()>> + Send {
        Self::ready(self.give("logout", vec![], Map::new()).map(|_| ()))
    }

    fn streets(&self, search: &str) -> impl Future<Output = Called<PyValue>> + Send {
        Self::ready(self.give("streets", vec![json!(search)], Map::new()))
    }

    fn aos(&self, street: &str, search: &str) -> impl Future<Output = Called<PyValue>> + Send {
        let args = vec![json!(street), json!(search)];
        Self::ready(self.give("aos", args, Map::new()))
    }

    fn subscriptions(&self) -> impl Future<Output = Called<PyValue>> + Send {
        Self::ready(self.give("subscriptions", vec![], Map::new()))
    }

    fn add_subscription(
        &self,
        ao: &str,
        premise: &str,
        label: &str,
    ) -> impl Future<Output = Called<PyValue>> + Send {
        let named = kwargs(vec![
            ("ao", json!(ao)),
            ("premise", json!(premise)),
            ("label", json!(label)),
        ]);
        Self::ready(self.give("add_subscription", vec![], named))
    }

    fn set_notifications(
        &self,
        address_id: &PyInt,
        enabled: bool,
        at_night: bool,
    ) -> impl Future<Output = Called<PyValue>> + Send {
        let named = kwargs(vec![
            ("enabled", json!(enabled)),
            ("at_night", json!(at_night)),
        ]);
        Self::ready(self.give("set_notifications", vec![int(address_id)], named))
    }

    fn remove_subscription(
        &self,
        address_id: &PyInt,
    ) -> impl Future<Output = Called<PyValue>> + Send {
        Self::ready(self.give("remove_subscription", vec![int(address_id)], Map::new()))
    }

    fn pushes(&self, since_id: i64, limit: i64) -> Called<PyValue> {
        let named = kwargs(vec![("since_id", json!(since_id)), ("limit", json!(limit))]);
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

/// What a step's endpoint gave, as the Python twin writes it.
fn answer(reply: Reply) -> Result<Map<String, Json>, Malformed> {
    let mut out = Map::new();
    match reply {
        Reply::Value(value) => out.insert("ok".into(), to_bridge(&value)),
        Reply::Http(status, detail) => {
            out.insert("http".into(), json!([status, to_bridge(&detail)]))
        }
        Reply::Unhandled(line) => out.insert("error".into(), json!(line)),
        Reply::NotPorted => return Err(Malformed),
    };
    Ok(out)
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
    let head = Flavor::Kd.head().map_err(|_| Malformed)?;
    let head: Vec<Json> = head
        .fields()
        .iter()
        .map(|(k, v)| json!([String::from_utf8_lossy(k), String::from_utf8_lossy(v)]))
        .collect();
    let state = Arc::clone(&fake.0);
    let still_valid = move || lock(&state).valid.pop_front().unwrap_or(true);
    let body = api::stream(Arc::clone(fake), still_valid, Drain::new());
    let mut body = Box::pin(body);
    let (mut frames, mut end) = (Vec::new(), "open".to_string());
    for _ in 0..=events.len() {
        match body.next().await {
            None => {
                end = "end".into();
                break;
            }
            Some(Err(error)) => {
                end = format!("error: {error}");
                break;
            }
            Some(Ok(bytes)) => {
                let frame = String::from_utf8_lossy(&bytes).replace(&flush_padding(), "<PADDING>");
                frames.push(json!(frame));
            }
        }
    }
    drop(body);
    let mut out = Map::new();
    out.insert("head".into(), json!(head));
    out.insert("frames".into(), json!(frames));
    out.insert("end".into(), json!(end));
    Ok(out)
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
        let svc = &**fake;
        let reply = match (op, params) {
            ("status", []) => api::status(svc),
            ("login", [body]) => api::login(svc, &model::<LoginRequest>(body)?).await,
            ("verify", [body]) => api::verify(svc, &model::<VerifyRequest>(body)?).await,
            ("add", [body]) => {
                api::add_subscription(svc, &model::<SubscriptionCreate>(body)?).await
            }
            ("logout", []) => api::logout(svc).await,
            ("streets", [search]) => api::streets(svc, &text(search)?).await,
            ("aos", [street, search]) => api::aos(svc, &text(street)?, &text(search)?).await,
            ("subscriptions", []) => api::subscriptions(svc).await,
            ("notifications", [id, body]) => {
                let body = model::<NotificationsUpdate>(body)?;
                api::notifications(svc, &int_param(id)?, &body).await
            }
            ("remove", [id]) => api::remove(svc, &int_param(id)?).await,
            ("pushes", [since_id, limit]) => api::pushes(svc, small(since_id)?, small(limit)?),
            _ => return Err(Malformed),
        };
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
