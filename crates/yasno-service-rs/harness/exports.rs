//! The harness exports for the class's static methods (`src/port.rs`): `_account_id`, `_profile`
//! and `_notification_settings` on any argument the bindings pass, tuples, sets, bytes and dicts
//! with keys that are not `str` included. Test scaffolding, like `tests/`: it lives outside
//! `src/` and is included with `#[path]`.

use super::api;
use py_value::PyValue;
use serde_json::{Value, json};

/// The markers the bindings write for what JSON cannot hold.
const MARKERS: [&str; 8] = [
    "$tuple",
    "$set",
    "$bytes",
    "$int",
    "$float",
    "$num",
    "$dict",
    "$undefined",
];

/// `value.get(key)` when `value` is a dict: `None` for any other value, `Some(None)` for a
/// missing key.
fn dict_get<'a>(value: &'a Value, key: &str) -> Option<Option<&'a Value>> {
    let map = value.as_object()?;
    if let (1, Some((marker, inner))) = (map.len(), map.iter().next()) {
        if marker == "$dict" {
            let pairs = inner.as_array()?;
            return Some(
                pairs
                    .iter()
                    .find_map(|pair| match pair.as_array()?.as_slice() {
                        [Value::String(k), v] if k == key => Some(v),
                        _ => None,
                    }),
            );
        }
        if MARKERS.contains(&marker.as_str()) {
            return None;
        }
    }
    Some(map.get(key))
}

/// `YasnoService._account_id(token)`: `[iss, sub]` or `None`.
pub fn account_id(token: &Value) -> Result<Value, String> {
    let Some(Some(Value::String(id_token))) = dict_get(token, "id_token") else {
        return Ok(Value::Null);
    };
    match api::account_of_id_token(id_token) {
        Ok(found) => Ok(found.map_or(Value::Null, |(iss, sub)| json!([iss, sub]))),
        Err(e) => Err(e.to_string()),
    }
}

/// `YasnoService._profile(payload)`.
pub fn profile(payload: &Value) -> Value {
    match dict_get(payload, "id_token") {
        Some(Some(id_token)) if !id_token.is_null() => json!({ "id_token": id_token }),
        _ => json!({}),
    }
}

/// `YasnoService._notification_settings(result)`.
pub fn notification_settings(result: &Value) -> Result<Value, String> {
    let keys = [
        "isEnabled",
        "isBlackoutNotificationsEnabled",
        "notSendAtNight",
    ];
    let given = match dict_get(result, keys[0]) {
        None => PyValue::Null,
        Some(_) => {
            let flag = |k: &str| dict_get(result, k).flatten().map(py_value::bridge::truthy);
            let present = keys.iter().filter_map(|k| Some((k.to_string(), flag(k)?)));
            PyValue::Dict(present.map(|(k, v)| (k, PyValue::Bool(v))).collect())
        }
    };
    match api::notification_settings(&given) {
        Ok(settings) => Ok(py_value::bridge::to_bridge(&PyValue::Dict(settings))),
        Err(e) => Err(e.to_text()),
    }
}
