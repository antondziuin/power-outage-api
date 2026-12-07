//! The Rust port of `yasno_google.py` (YASNO's Google FCM emulation: checkin, register3 and the
//! MCS push session).
//!
//! The Rust API is [`api`]: the protocol shared line for line with `kd_google.py` comes from the
//! support crate `google-fcm`, the YASNO constants and `classify_push` are this crate's. The
//! top-level functions are the plain wrappers the Python bindings in `lib.rs` are generated from
//! (every top-level `pub fn` here becomes a Python function). They take the values the bindings
//! pass (`{"$bytes": [...]}`, `{"$int": "..."}`, ...) and reproduce what the original does,
//! with its exception texts, for any argument a recorded case gives it ([`pyval`]).
//!
//! Kept in Python by the bridge (`rust-anything.json`, `js_only`): `pdecode` (a generator),
//! `checkin`, `register3`, `register_device` and `listen` (async, an `httpx.AsyncClient`, a
//! socket and callables) and `YasnoError`. Their ports are in [`api`], proved by `tests/api.rs`
//! against fixtures written from the original by `make_fixtures.py`.

#![forbid(unsafe_code)]

pub mod api;
mod pinned;
mod pyval;

use num_bigint::BigUint;
use py_args::{PyArg, type_name};
use py_value::{PyInt, PyValue};
use pyval::{get, py_str, raise, truthy};
use serde_json::{Map, Value, json};

fn bytes(b: impl Into<Vec<u8>>) -> Value {
    json!({ "$bytes": b.into() })
}

fn proto(e: api::ProtoError) -> String {
    e.to_string()
}

fn uint_value(n: &BigUint) -> Value {
    u64::try_from(n).map_or_else(|_| json!({ "$int": n.to_string() }), Value::from)
}

fn int_value(n: PyInt) -> Value {
    py_value::bridge::to_bridge(&PyValue::Int(n))
}

fn text(v: Option<String>) -> Value {
    v.map_or(Value::Null, Value::String)
}

/// Port of `varint` (`yasno_google.py:49`).
pub fn varint(n: serde_json::Value) -> Result<serde_json::Value, String> {
    Ok(bytes(api::varint(pyval::uint(&n)?)))
}

/// Port of `pvar` (`yasno_google.py:61`).
pub fn pvar(
    field: serde_json::Value,
    value: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let key = pyval::key(&field, 0)?;
    Ok(bytes([key, api::varint(pyval::uint(&value)?)].concat()))
}

/// Port of `pstr` (`yasno_google.py:65`).
pub fn pstr(
    field: serde_json::Value,
    value: serde_json::Value,
) -> Result<serde_json::Value, String> {
    Ok(bytes(pyval::pstr(&field, &value)?))
}

/// Port of `pfixed64` (`yasno_google.py:71`).
pub fn pfixed64(
    field: serde_json::Value,
    value: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let mut out = pyval::key(&field, 1)?;
    out.extend(pyval::pack_q(&value)?.to_le_bytes());
    Ok(bytes(out))
}

/// Port of `checkin_body` (`yasno_google.py:122`): the clock and `random` as
/// [`api::checkin_body_now`] reads them. Each argument counts only when truthy, and fails where
/// the original's `pvar`, `pstr` or `pfixed64` fails on it.
pub fn checkin_body(
    android_id: Option<serde_json::Value>,
    sec_token: Option<serde_json::Value>,
    digest: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let present = |v: Option<Value>| v.filter(truthy);
    let android_id = present(android_id).map(|a| pyval::uint(&a)).transpose()?;
    let digest = present(digest).map(|d| pyval::pstr_value(&d)).transpose()?;
    let sec_token = present(sec_token).map(|t| pyval::pack_q(&t)).transpose()?;
    let now_ms = (api::now_secs() * 1000.0) as u64;
    Ok(bytes(api::checkin_body(
        &api::YASNO,
        android_id,
        sec_token,
        digest.as_deref(),
        now_ms,
        api::randbelow,
    )))
}

/// Port of `parse_checkin_response` (`yasno_google.py:184`).
pub fn parse_checkin_response(data: serde_json::Value) -> Result<serde_json::Value, String> {
    let data = pyval::proto_data(&data)?;
    let mut out = Map::new();
    for field in api::checkin_fields(&data).map_err(proto)? {
        let value = match &field {
            api::CheckinField::AndroidId(v) | api::CheckinField::SecurityToken(v) => {
                Value::from(*v)
            }
            api::CheckinField::Digest(s) => Value::from(s.as_str()),
        };
        out.insert(field.key().into(), value);
    }
    Ok(Value::Object(out))
}

/// Port of `register3_form` (`yasno_google.py:200`).
///
/// `cert_sha1` defaults to `CERT_SHA1_HEX` in the source.
pub fn register3_form(
    android_id: serde_json::Value,
    cert_sha1: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let cert = cert_sha1.unwrap_or_else(|| api::CERT_SHA1_HEX.into());
    // `cert_sha1.lower()`: a str, or bytes (ASCII letters only).
    let lowered = match (&cert, pyval::bytes_of(&cert)) {
        (Value::String(s), _) => Value::String(py_case::lower(s)),
        (_, Some(b)) => bytes(b.to_ascii_lowercase()),
        _ => {
            let shown = type_name(&cert);
            return Err(raise(
                "AttributeError",
                format!("'{shown}' object has no attribute 'lower'"),
            ));
        }
    };
    let form = api::register3_form(py_str(&android_id), "");
    let form = form.into_iter().map(|(k, v)| match k {
        "cert" => (k.to_string(), lowered.clone()),
        _ => (k.to_string(), Value::String(v)),
    });
    Ok(Value::Object(form.collect()))
}

/// Port of `login_body` (`yasno_google.py:297`).
pub fn login_body(
    state: serde_json::Value,
    received_pids: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let aid = pyval::item(&state, "android_id")?;
    let token = py_str(pyval::item(&state, "security_token")?);
    let device_hex = pyval::hex(aid)?;
    let pids = pyval::pstr_items(&received_pids)?;
    let frame = api::login_frame_bytes(&py_str(aid), &token, &device_hex, &pids);
    Ok(bytes(frame))
}

/// Port of `encode_frame` (`yasno_google.py:317`).
///
/// `payload` defaults to `b""` in the source.
pub fn encode_frame(
    tag: serde_json::Value,
    payload: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let tag = pyval::byte(&tag)?;
    let payload = match payload {
        None => Vec::new(),
        Some(Value::String(_)) => {
            return Err(raise("TypeError", "can't concat str to bytes"));
        }
        Some(p) => pyval::pstr_value(&p)?,
    };
    Ok(bytes(api::encode_frame(tag, &payload)))
}

/// Port of `parse_data_message` (`yasno_google.py:321`).
pub fn parse_data_message(payload: serde_json::Value) -> Result<serde_json::Value, String> {
    let payload = pyval::proto_data(&payload)?;
    let mut out = Map::new();
    let mut data = Map::new();
    out.insert("data".into(), Value::Null);
    for field in api::data_fields(&payload).map_err(proto)? {
        match field {
            api::DataField::Text(key, v) => {
                out.insert(key.into(), v.into());
            }
            api::DataField::Pair(k, v) => {
                data.insert(k, v.into());
            }
            api::DataField::Raw(raw) => {
                out.insert("raw_data".into(), bytes(raw));
            }
        }
    }
    out.insert("data".into(), Value::Object(data));
    Ok(Value::Object(out))
}

/// Port of `parse_iq` (`yasno_google.py:343`).
pub fn parse_iq(payload: serde_json::Value) -> Result<serde_json::Value, String> {
    let payload = pyval::proto_data(&payload)?;
    let mut out = Map::new();
    for field in api::parse_iq(&payload).map_err(proto)? {
        let value = match &field {
            api::IqField::Type(n) | api::IqField::ExtensionId(n) => uint_value(n),
            api::IqField::Id(s) | api::IqField::From(s) | api::IqField::PersistentId(s) => {
                s.as_str().into()
            }
            api::IqField::ExtensionData(b) => bytes(*b),
        };
        out.insert(field.key().into(), value);
    }
    Ok(Value::Object(out))
}

/// Port of `selective_ack_payload` (`yasno_google.py:364`).
pub fn selective_ack_payload(pids: serde_json::Value) -> Result<serde_json::Value, String> {
    let items = pyval::pstr_items(&pids)?;
    if truthy(&pids) {
        // `pids[-1]`: once every item passed `pstr`, it is the last item or an error.
        PyArg::of(&pids).index(-1)?;
    }
    Ok(bytes(api::selective_ack_payload_bytes(&items)))
}

/// Port of `stream_ack_payload` (`yasno_google.py:374`).
pub fn stream_ack_payload(stream_id: serde_json::Value) -> Result<serde_json::Value, String> {
    Ok(bytes(api::stream_ack_payload(pyval::uint(&stream_id)?)))
}

/// Port of `classify_push` (`yasno_google.py:402`).
pub fn classify_push(message: serde_json::Value) -> Result<serde_json::Value, String> {
    let echo = |key: &str| get(&message, key).map(|v| v.cloned().unwrap_or(Value::Null));
    let data = echo("data")?;
    let data = if truthy(&data) { data } else { json!({}) };
    get(&data, "type")?;
    let view = api::classify(|key| get(&data, key).ok().flatten());
    let ids = view
        .account_ids
        .map(|ids| Value::Array(ids.into_iter().map(int_value).collect()));
    let fields = [
        ("kind", Value::from(view.kind)),
        ("persistent_id", echo("persistent_id")?),
        ("message_id", echo("message_id")?),
        ("is_outage", Value::Bool(view.is_outage)),
        ("outage_inferred", Value::Bool(view.is_outage)),
        ("outage_source", view.is_outage.then_some("text").into()),
        ("type", text(view.ptype)),
        ("navigation_type", text(view.navigation_type)),
        ("title", Value::String(view.title)),
        ("body", text(view.body)),
        ("account_id", view.account_id.map_or(Value::Null, int_value)),
        ("account_ids", ids.unwrap_or(Value::Null)),
        ("account_region", text(view.account_region)),
        ("last_meter_readings", text(view.last_meter_readings)),
        ("data", data.clone()),
        ("from", echo("from")?),
        ("received_at", api::utc_timestamp(api::now_secs()).into()),
    ];
    Ok(Value::Object(
        fields.into_iter().map(|(k, v)| (k.into(), v)).collect(),
    ))
}
