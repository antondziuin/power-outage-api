//! The Rust port of `kd_google.py` (Kyiv Digital's Google FCM emulation: checkin, register3 and
//! the MCS push session).
//!
//! The Rust API is [`api`]. The top-level functions are the plain wrappers the Python bindings in
//! `lib.rs` are generated from (every top-level `pub fn` here becomes a Python function). They
//! take the values the bindings pass (`{"$bytes": [...]}`, `{"$int": "..."}`, ...) and reproduce
//! what the original does with any argument a recorded case gives it ([`pyval`]).
//!
//! Kept in Python by the bridge (`rust-anything.json`, `js_only`): `pdecode` (a generator),
//! `checkin`, `register3`, `register_device` and `listen` (async, an `httpx.AsyncClient`, a
//! socket and callables) and `GoogleError`. Their ports are in [`api`], proved by `tests/api.rs`
//! against fixtures written from the original by `make_fixtures.py`.
//!
//! A negative number reaching `varint` raises `ValueError` ([`api::NEGATIVE_VARINT`],
//! `kd_google.py:49-50`, since commit fa6843b; before, the loop never ended).

#![forbid(unsafe_code)]

pub mod api;
mod pinned;
mod pyval;

use num_bigint::{BigInt, BigUint, Sign};
use py_args::PyArg;
use py_value::PyValue;
use pyval::{Py, get, py, raise, str_of, truthy};
use serde_json::{Map, Value, json};

fn bytes(b: impl Into<Vec<u8>>) -> Value {
    json!({ "$bytes": b.into() })
}

/// `ValueError` of `varint` for a negative number.
fn negative() -> String {
    raise(api::NegativeVarint.class(), api::NegativeVarint)
}

/// A Python value on its way into `varint`: `n < 0` first (a negative float fails there too),
/// then `n & 0x7F`, which takes only an int (or bool).
fn uint(n: &Value) -> Result<BigUint, String> {
    if let Py::Float(f) = py(n)
        && f < 0.0
    {
        return Err(negative());
    }
    pyval::int(n)?.to_biguint().ok_or_else(negative)
}

/// `varint((field << 3) | wire)`.
fn key(field: &Value, wire: u8) -> Result<Vec<u8>, String> {
    let key = (pyval::int(field)? << 3u8) | BigInt::from(wire);
    api::varint_int(&key).map_err(|_| negative())
}

/// An argument used as `bytes`: `len()` and indexing. An empty `str`, list, tuple or dict
/// decodes to nothing, as in Python; other non-bytes values fail when indexed.
fn bytes_arg(v: &Value) -> Result<Vec<u8>, String> {
    match py(v) {
        Py::Bytes(b) => Ok(b),
        Py::Str("") | Py::List([]) | Py::Tuple([]) | Py::Pairs([]) => Ok(Vec::new()),
        Py::Dict(d) if d.is_empty() => Ok(Vec::new()),
        _ => Err(raise("TypeError", "a bytes-like object is required")),
    }
}

/// `pstr`'s value: a `str` is encoded, bytes pass, anything else fails on `len` or `+`.
fn text_or_bytes(v: &Value) -> Result<Vec<u8>, String> {
    match py(v) {
        Py::Str(s) => Ok(s.as_bytes().to_vec()),
        Py::Bytes(b) => Ok(b),
        _ => Err(raise("TypeError", "can't concat to bytes")),
    }
}

/// `pstr(field, item)` for each item of an iterable argument (`for pid in pids`): a `str`
/// iterates its characters, a dict its keys, bytes their ints (which `pstr` refuses).
fn pstr_items(v: &Value) -> Result<Vec<Vec<u8>>, String> {
    PyArg::of(v).items()?.iter().map(text_or_bytes).collect()
}

/// `struct.pack("<Q", value)`.
fn pack_q(v: &Value) -> Result<u64, String> {
    let n = pyval::int(v).map_err(|_| raise("error", "required argument is not an integer"))?;
    u64::try_from(n).map_err(|_| raise("error", "argument out of range"))
}

fn proto(e: api::ProtoError) -> String {
    e.to_string()
}

fn int_value(n: &BigUint) -> Value {
    u64::try_from(n).map_or_else(|_| json!({ "$int": n.to_string() }), Value::from)
}

/// Port of `varint` (`kd_google.py:48`).
pub fn varint(n: serde_json::Value) -> Result<serde_json::Value, String> {
    Ok(bytes(api::varint(uint(&n)?)))
}

/// Port of `pvar` (`kd_google.py:58`).
pub fn pvar(
    field: serde_json::Value,
    value: serde_json::Value,
) -> Result<serde_json::Value, String> {
    Ok(bytes(
        [key(&field, 0)?, api::varint(uint(&value)?)].concat(),
    ))
}

/// Port of `pstr` (`kd_google.py:62`).
pub fn pstr(
    field: serde_json::Value,
    value: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let mut out = key(&field, 2)?;
    let value = text_or_bytes(&value)?;
    out.extend(api::varint(value.len() as u64));
    out.extend(value);
    Ok(bytes(out))
}

/// Port of `pfixed64` (`kd_google.py:68`).
pub fn pfixed64(
    field: serde_json::Value,
    value: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let mut out = key(&field, 1)?;
    out.extend(pack_q(&value)?.to_le_bytes());
    Ok(bytes(out))
}

/// Port of `checkin_body` (`kd_google.py:118`): the clock and `random` as
/// [`api::checkin_body_now`] reads them.
pub fn checkin_body(
    android_id: Option<serde_json::Value>,
    sec_token: Option<serde_json::Value>,
    digest: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let present = |v: Option<serde_json::Value>| v.filter(truthy);
    let android_id = present(android_id).map(|a| uint(&a)).transpose()?;
    let digest = present(digest).map(|d| text_or_bytes(&d)).transpose()?;
    let sec_token = present(sec_token).map(|t| pack_q(&t)).transpose()?;
    let now_ms = (api::now_secs() * 1000.0) as u64;
    Ok(bytes(api::checkin_body(
        &api::KD,
        android_id,
        sec_token,
        digest.as_deref(),
        now_ms,
        api::randbelow,
    )))
}

/// Port of `parse_checkin_response` (`kd_google.py:180`).
pub fn parse_checkin_response(data: serde_json::Value) -> Result<serde_json::Value, String> {
    let mut out = Map::new();
    for field in api::checkin_fields(&bytes_arg(&data)?).map_err(proto)? {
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

/// Port of `register3_form` (`kd_google.py:195`).
///
/// `cert_sha1` defaults to `CERT_SHA1_HEX` in the source.
pub fn register3_form(
    android_id: serde_json::Value,
    cert_sha1: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let device = str_of(&android_id);
    let cert = match cert_sha1.as_ref().map(py) {
        None => api::CERT_SHA1_HEX,
        Some(Py::Str(s)) => s,
        Some(_) => return Err(raise("AttributeError", "object has no attribute 'lower'")),
    };
    let form = api::register3_form(device, cert);
    Ok(Value::Object(
        form.into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect(),
    ))
}

/// `state[key]` for a dict, `KeyError` when missing, `TypeError` for a non-dict.
fn item<'a>(state: &'a Value, key: &str) -> Result<&'a Value, String> {
    match get(state, key) {
        Some(Some(v)) => Ok(v),
        Some(None) => Err(raise("KeyError", format!("'{key}'"))),
        None => Err(raise("TypeError", "object is not subscriptable")),
    }
}

/// `f"{value:x}"`.
fn hex(v: &Value) -> Result<String, String> {
    let n = match py(v) {
        Py::Int(n) => n,
        Py::Bool(b) => BigInt::from(u8::from(b)),
        Py::Float(_) | Py::Str(_) => return Err(raise("ValueError", "Unknown format code 'x'")),
        _ => return Err(raise("TypeError", "unsupported format string")),
    };
    let sign = if n.sign() == Sign::Minus { "-" } else { "" };
    Ok(format!("{sign}{}", n.magnitude().to_str_radix(16)))
}

/// Port of `login_body` (`kd_google.py:291`).
pub fn login_body(
    state: serde_json::Value,
    received_pids: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let aid = item(&state, "android_id")?;
    let token = str_of(item(&state, "security_token")?);
    let device_hex = hex(aid)?;
    Ok(bytes(api::login_frame_bytes(
        &str_of(aid),
        &token,
        &device_hex,
        &pstr_items(&received_pids)?,
    )))
}

/// Port of `encode_frame` (`kd_google.py:311`).
///
/// `payload` defaults to `b""` in the source.
pub fn encode_frame(
    tag: serde_json::Value,
    payload: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let tag = match py(&tag) {
        Py::Int(_) | Py::Bool(_) => u8::try_from(pyval::int(&tag)?)
            .map_err(|_| raise("ValueError", "bytes must be in range(0, 256)"))?,
        _ => {
            return Err(raise(
                "TypeError",
                "object cannot be interpreted as an integer",
            ));
        }
    };
    let payload = match payload.as_ref().map(py) {
        None => Vec::new(),
        Some(Py::Bytes(b)) => b,
        Some(_) => return Err(raise("TypeError", "can't concat to bytes")),
    };
    Ok(bytes(api::encode_frame(tag, &payload)))
}

/// Port of `parse_data_message` (`kd_google.py:315`).
pub fn parse_data_message(payload: serde_json::Value) -> Result<serde_json::Value, String> {
    let payload = bytes_arg(&payload)?;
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

/// Port of `parse_iq` (`kd_google.py:337`).
pub fn parse_iq(payload: serde_json::Value) -> Result<serde_json::Value, String> {
    let payload = bytes_arg(&payload)?;
    let mut out = Map::new();
    for field in api::parse_iq(&payload).map_err(proto)? {
        let value = match &field {
            api::IqField::Type(n) | api::IqField::ExtensionId(n) => int_value(n),
            api::IqField::Id(s) | api::IqField::From(s) | api::IqField::PersistentId(s) => {
                s.as_str().into()
            }
            api::IqField::ExtensionData(b) => bytes(*b),
        };
        out.insert(field.key().into(), value);
    }
    Ok(Value::Object(out))
}

/// Port of `selective_ack_payload` (`kd_google.py:358`).
pub fn selective_ack_payload(pids: serde_json::Value) -> Result<serde_json::Value, String> {
    let items = pstr_items(&pids)?;
    if truthy(&pids) {
        // `pids[-1]`: once every item passed `pstr`, it is the last item or an error.
        PyArg::of(&pids).index(-1)?;
    }
    Ok(bytes(api::selective_ack_payload_bytes(&items)))
}

/// Port of `stream_ack_payload` (`kd_google.py:368`).
pub fn stream_ack_payload(stream_id: serde_json::Value) -> Result<serde_json::Value, String> {
    Ok(bytes(api::stream_ack_payload(uint(&stream_id)?)))
}

/// `title or (note.get(key) if isinstance(note.get(key), str) else None)` (commit b3fc92c).
fn or_note(value: Value, note: &indexmap::IndexMap<String, PyValue>, key: &str) -> Value {
    if truthy(&value) {
        return value;
    }
    api::note_text(note, key)
        .and_then(|v| v.into_str().ok())
        .map_or(Value::Null, Value::String)
}

/// Port of `classify_push` (`kd_google.py:375`).
pub fn classify_push(message: serde_json::Value) -> Result<serde_json::Value, String> {
    let no_get = || raise("AttributeError", "object has no attribute 'get'");
    let field = |v: &Value, k: &str| {
        get(v, k)
            .ok_or_else(no_get)
            .map(|x| x.cloned().unwrap_or(Value::Null))
    };
    let data = field(&message, "data")?;
    let data = if truthy(&data) { data } else { json!({}) };
    let is_true = |k: &str| field(&data, k).map(|v| v == "true");
    let dtek_type = field(&data, "dtek_type")?;
    let trigger = field(&data, "event_trigger_id")?;
    let kind = api::push_kind(
        is_true("is_air_alert")?,
        is_true("is_topic")?,
        is_true("is_dtek_alert")?,
        truthy(&dtek_type).then(|| str_of(&dtek_type)).as_deref(),
        &if truthy(&trigger) {
            str_of(&trigger)
        } else {
            String::new()
        },
    );
    let (mut title, mut description) = (field(&data, "title")?, field(&data, "description")?);
    if !truthy(&title) || !truthy(&description) {
        let notification = field(&data, "notification")?;
        let text = if truthy(&notification) {
            str_of(&notification)
        } else {
            String::new()
        };
        if let Some(note) = api::notification_note(&text).map_err(|e| e.to_string())? {
            title = or_note(title, &note, "title");
            description = or_note(description, &note, "body");
        }
    }
    let mut out = Map::new();
    out.insert("kind".into(), kind.into());
    out.insert("persistent_id".into(), field(&message, "persistent_id")?);
    out.insert("aoid".into(), field(&data, "aoid")?);
    out.insert("title".into(), title);
    out.insert("description".into(), description);
    out.insert("data".into(), data.clone());
    out.insert("from".into(), field(&message, "from")?);
    out.insert(
        "received_at".into(),
        api::utc_timestamp(api::now_secs()).into(),
    );
    Ok(Value::Object(out))
}
