//! `register_device` and the push dict on the stored state dict, as `app/yasno_service.py` uses
//! them: the device state is the dict the service keeps under meta key `google` (any keys,
//! insertion order kept), changed in place as the original changes it, so a failure keeps what
//! was learned and new keys land in the original's order (a checkin response's field order).
//! Errors are the original's exceptions as [`PyError`] (`YasnoError`, protobuf decoding errors,
//! `KeyError`, the HTTP client's own). Log lines go to the `log` target `dtek.yasno_google` with
//! the original's texts.

use super::{
    CheckinField, GoogleHttp, GoogleState, LOG_TARGET, ProtoError, Push, RegisterError, YASNO,
    YASNO_ERROR,
};
use indexmap::IndexMap;
use py_value::{PyError, PyInt, PyValue};
use std::future::Future;

/// A Python dict (insertion order kept).
pub type Dict = IndexMap<String, PyValue>;

/// `register_device`'s default `attempts`.
pub const REGISTER_ATTEMPTS: u32 = 4;

fn yasno_error(message: impl Into<String>) -> PyError {
    PyError::new(YASNO_ERROR, message)
}

/// A protobuf decoding error as the original's exception (`IndexError`, `struct.error`, ...).
pub fn proto_error(e: ProtoError) -> PyError {
    let shown = e.to_string();
    let message = shown.split_once(": ").map_or("", |(_, m)| m);
    PyError::new(e.class(), message)
}

/// A registration failure as the original's exception.
pub fn register_error(e: RegisterError<PyError>) -> PyError {
    match e {
        RegisterError::Google(m) => yasno_error(m),
        RegisterError::Proto(e) => proto_error(e),
        RegisterError::Http(e) => e,
        RegisterError::NoToken => key_error("fcm_token"),
    }
}

fn key_error(key: &str) -> PyError {
    PyError::new("KeyError", py_text::repr(key))
}

/// `state[key]` as a 64-bit unsigned int; `None` when missing or `None`. Another value is a
/// `TypeError` here, where the original would pass it on (only a corrupt store holds one).
pub fn u64_of(state: &Dict, key: &str) -> Result<Option<u64>, PyError> {
    let wrong = || {
        let message = format!("google state: {key} is not a 64-bit unsigned int");
        PyError::new("TypeError", message)
    };
    match state.get(key) {
        None | Some(PyValue::Null) => Ok(None),
        Some(PyValue::Int(PyInt::Small(i))) => u64::try_from(*i).map(Some).map_err(|_| wrong()),
        Some(PyValue::Int(PyInt::Big(t))) => t.parse().map(Some).map_err(|_| wrong()),
        Some(_) => Err(wrong()),
    }
}

fn digest_of(state: &Dict) -> Result<Option<String>, PyError> {
    match state.get("digest") {
        None | Some(PyValue::Null) => Ok(None),
        Some(PyValue::Str(s)) => Ok(Some(s.clone())),
        Some(_) => Err(PyError::new(
            "TypeError",
            "google state: digest is not a str",
        )),
    }
}

fn int_value(v: u64) -> PyValue {
    i64::try_from(v).map_or_else(
        |_| PyValue::Int(PyInt::Big(v.to_string())),
        |i| PyValue::Int(PyInt::Small(i)),
    )
}

/// `checkin(http, android_id, sec_token, digest)`: the fields in the response's order.
pub async fn checkin_fields<H: GoogleHttp<Error = PyError>>(
    http: &H,
    android_id: Option<u64>,
    sec_token: Option<u64>,
    digest: Option<&str>,
) -> Result<Vec<CheckinField>, PyError> {
    checkin_fields_in(&super::env(), http, android_id, sec_token, digest).await
}

/// [`checkin_fields`] with the clock and random generator of `env` (rust/app's core mode: its
/// clock, ADR-020).
pub async fn checkin_fields_in<H: GoogleHttp<Error = PyError>>(
    env: &super::Env,
    http: &H,
    android_id: Option<u64>,
    sec_token: Option<u64>,
    digest: Option<&str>,
) -> Result<Vec<CheckinField>, PyError> {
    let request = super::checkin_request(&YASNO, env, android_id, sec_token, digest);
    let response = http.post(request).await?;
    super::checkin_result::<PyError>(&response).map_err(register_error)?;
    super::checkin_fields(&response.content).map_err(proto_error)
}

/// `state.update(fields)`.
pub fn update(state: &mut Dict, fields: Vec<CheckinField>) {
    for field in fields {
        let value = match &field {
            CheckinField::AndroidId(v) | CheckinField::SecurityToken(v) => int_value(*v),
            CheckinField::Digest(d) => PyValue::Str(d.clone()),
        };
        state.insert(field.key().to_string(), value);
    }
}

fn ids(state: &Dict) -> Result<(u64, u64), PyError> {
    let need = |key: &str| u64_of(state, key)?.ok_or_else(|| key_error(key));
    Ok((need("android_id")?, need("security_token")?))
}

/// `register_device(http, state, cert_sha1=, sleep=, attempts=)` on the state dict: checkin twice
/// when the state has no device, then register3 with up to `attempts` tries on
/// `PHONE_REGISTRATION_ERROR` / `SERVICE_NOT_AVAILABLE`, sleeping 3 s doubling to 60 s and
/// checking in again between tries. `cert_sha1` `None` or empty means `CERT_SHA1_HEX`.
pub async fn register_device<H: GoogleHttp<Error = PyError>, S: Future<Output = ()>>(
    http: &H,
    state: &mut Dict,
    cert_sha1: Option<&str>,
    sleep: impl Fn(f64) -> S,
    attempts: u32,
) -> Result<(), PyError> {
    register_device_in(&super::env(), http, state, cert_sha1, sleep, attempts).await
}

/// [`register_device`] with the clock and random generator of `env` (rust/app's core mode: its
/// clock, ADR-020).
pub async fn register_device_in<H: GoogleHttp<Error = PyError>, S: Future<Output = ()>>(
    env: &super::Env,
    http: &H,
    state: &mut Dict,
    cert_sha1: Option<&str>,
    sleep: impl Fn(f64) -> S,
    attempts: u32,
) -> Result<(), PyError> {
    let truthy = |state: &Dict, key: &str| state.get(key).is_some_and(PyValue::truthy);
    if !truthy(state, "android_id") || !truthy(state, "security_token") {
        let first = checkin_fields_in(env, http, None, None, None).await?;
        update(state, first);
        let (aid, token) = ids(state)?;
        let digest = digest_of(state)?;
        let second = checkin_fields_in(env, http, Some(aid), Some(token), digest.as_deref());
        let second = second.await?;
        update(state, second);
        let aid = ids(state)?.0;
        log::info!(target: LOG_TARGET, "YASNо Google checkin: android_id={aid:x}");
    }
    if truthy(state, "fcm_token") {
        return Ok(());
    }
    let cert = cert_sha1
        .filter(|c| !c.is_empty())
        .unwrap_or(super::CERT_SHA1_HEX);
    let mut delay = 3.0_f64;
    for attempt in 0..attempts {
        let (aid, token) = ids(state)?;
        match super::register3(http, aid, token, cert).await {
            Ok(fcm) => {
                state.insert("fcm_token".into(), PyValue::Str(fcm));
                break;
            }
            Err(RegisterError::Google(message)) => {
                let transient = message.contains("PHONE_REGISTRATION_ERROR")
                    || message.contains("SERVICE_NOT_AVAILABLE");
                if attempt + 1 >= attempts || !transient {
                    return Err(yasno_error(message));
                }
                log::warn!(target: LOG_TARGET, "YASNо register3: {message}; повтор через {delay:.0} c");
                sleep(delay).await;
                delay = if 60.0 < delay * 2.0 {
                    60.0
                } else {
                    delay * 2.0
                };
                let digest = digest_of(state)?;
                let fresh = checkin_fields_in(env, http, Some(aid), Some(token), digest.as_deref());
                let fresh = fresh.await?;
                update(state, fresh);
            }
            Err(other) => return Err(register_error(other)),
        }
    }
    let now = (env.now_secs)() as i64;
    state.insert("fcm_token_ts".into(), PyValue::Int(PyInt::Small(now)));
    let length = match state.get("fcm_token") {
        None => return Err(key_error("fcm_token")),
        Some(PyValue::Str(s)) => s.chars().count(),
        Some(PyValue::List(items)) => items.len(),
        Some(PyValue::Dict(map)) => map.len(),
        Some(other) => {
            let message = format!("object of type '{}' has no len()", other.type_name());
            return Err(PyError::new("TypeError", message));
        }
    };
    log::info!(target: LOG_TARGET, "YASNо register3: токен завдовжки {length} символів");
    Ok(())
}

/// What `listen` reads from the state dict: `list(state.get("received_pids") or [])` (str
/// items) and the ids (missing ones raise `KeyError` in the session).
pub fn listen_state(state: &Dict) -> Result<GoogleState, PyError> {
    let mut pids = Vec::new();
    let stored = state.get("received_pids").filter(|v| v.truthy());
    let items = match stored {
        None => Vec::new(),
        Some(v) => v.iter_items()?,
    };
    for pid in items {
        match pid {
            PyValue::Str(ref s) => pids.push(s.clone()),
            other => {
                let message = format!("object of type '{}' has no len()", other.type_name());
                return Err(PyError::new("TypeError", message));
            }
        }
    }
    Ok(GoogleState {
        android_id: u64_of(state, "android_id")?,
        security_token: u64_of(state, "security_token")?,
        received_pids: pids,
        ..GoogleState::default()
    })
}

/// `state["received_pids"] = received` after the session acknowledged a push.
pub fn store_received(state: &mut Dict, device: &GoogleState) {
    let pids = device.received_pids.iter().map(|p| PyValue::Str(p.clone()));
    state.insert("received_pids".into(), PyValue::List(pids.collect()));
}

/// The dict `classify_push` returns, in its key order.
pub fn push_dict(push: Push) -> Dict {
    let opt = |v: Option<String>| v.map_or(PyValue::Null, PyValue::Str);
    let int = |v: PyInt| PyValue::Int(v);
    let view = push.view;
    let data = push.data.into_iter().map(|(k, v)| (k, PyValue::Str(v)));
    let ids = view.account_ids.map_or(PyValue::Null, |ids| {
        PyValue::List(ids.into_iter().map(int).collect())
    });
    let source = view.is_outage.then(|| "text".to_string());
    [
        ("kind", PyValue::Str(view.kind.into())),
        ("persistent_id", opt(push.persistent_id)),
        ("message_id", opt(push.message_id)),
        ("is_outage", PyValue::Bool(view.is_outage)),
        ("outage_inferred", PyValue::Bool(view.is_outage)),
        ("outage_source", opt(source)),
        ("type", opt(view.ptype)),
        ("navigation_type", opt(view.navigation_type)),
        ("title", PyValue::Str(view.title)),
        ("body", opt(view.body)),
        ("account_id", view.account_id.map_or(PyValue::Null, int)),
        ("account_ids", ids),
        ("account_region", opt(view.account_region)),
        ("last_meter_readings", opt(view.last_meter_readings)),
        ("data", PyValue::Dict(data.collect())),
        ("from", opt(push.from)),
        ("received_at", PyValue::Str(push.received_at)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}
