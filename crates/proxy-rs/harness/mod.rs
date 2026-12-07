//! The Rust twins of the harness exports (record-env/proxy_twin.py) and the Python argument
//! semantics of the bridged wrappers. Outside `src/`: gate's size check skips it.

mod scripts;
mod settings;

use py_text::PyInt;
use serde_json::{Map, Value, json};

use crate::port::api::{self, PortArg, ProxyConfig, ProxyError, ProxyFields, TimeoutArg};

pub use scripts::{auto_script, client_script, health_script};
pub use settings::settings_script;

/// `TypeError("malformed ...")`: a spec the twin refuses as a whole.
pub(crate) fn malformed(what: &str) -> String {
    format!("TypeError: malformed {what}")
}

pub(crate) fn type_name(v: &Value) -> &'static str {
    py_args::type_name(v)
}

fn marker<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) if m.len() == 1 => m.get(key),
        _ => None,
    }
}

pub(crate) fn truthy(v: &Value) -> bool {
    py_value::bridge::truthy(v)
}

/// `str(value)`.
pub(crate) fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_value::bridge::repr(other),
    }
}

/// `(value or "")` where the caller then calls a `str` method `attr`.
/// A truthy `bytes` gets as far as `.strip("[]")` (a `str` argument): `TypeError`.
pub fn or_text(v: &Value, attr: &str) -> Result<String, String> {
    match v {
        _ if !truthy(v) => Ok(String::new()),
        Value::String(s) => Ok(s.clone()),
        other if attr == "strip" && marker(other, "$bytes").is_some() => {
            Err("TypeError: a bytes-like object is required, not 'str'".into())
        }
        other => Err(format!(
            "AttributeError: '{}' object has no attribute '{attr}'",
            type_name(other)
        )),
    }
}

/// `int(value)`.
pub(crate) fn int_of(v: &Value) -> Result<PyInt, ProxyError> {
    let from_float = |f: f64| -> Result<PyInt, ProxyError> {
        if f.is_nan() {
            return Err(ProxyError::value("cannot convert float NaN to integer"));
        }
        if f.is_infinite() {
            return Err(ProxyError::new(
                "OverflowError",
                "cannot convert float infinity to integer",
            ));
        }
        let t = f.trunc();
        Ok(if t.abs() < 9.0e18 {
            PyInt::Small(t as i64)
        } else {
            PyInt::Big(format!("{t:.0}"))
        })
    };
    let text = |s: &str| py_text::parse_int(s).map_err(|e| ProxyError::value(e.int_message(s)));
    match v {
        Value::Bool(b) => Ok(PyInt::Small(i64::from(*b))),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Ok(PyInt::Small(i)),
            None if n.is_u64() => Ok(PyInt::Big(n.to_string())),
            None => from_float(n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) => text(s),
        _ => {
            if let Some(Value::String(t)) = marker(v, "$int") {
                return Ok(PyInt::Big(t.clone()));
            }
            if let Some(Value::String(t)) = marker(v, "$num") {
                return from_float(num_marker(t));
            }
            if let Some(Value::String(t)) = marker(v, "$float") {
                return from_float(t.parse().unwrap_or(f64::NAN));
            }
            if let Some(Value::Array(b)) = marker(v, "$bytes") {
                let s: String = b
                    .iter()
                    .filter_map(Value::as_u64)
                    .map(|x| char::from(x as u8))
                    .collect();
                return text(&s);
            }
            Err(ProxyError::new(
                "TypeError",
                format!(
                    "int() argument must be a string, a bytes-like object or a real number, not '{}'",
                    type_name(v)
                ),
            ))
        }
    }
}

fn num_marker(t: &str) -> f64 {
    match t {
        "NaN" => f64::NAN,
        "Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        _ => -0.0,
    }
}

/// `float(int)` of a big int: `OverflowError` from 2**1024 - 2**970 up.
fn big_to_float(text: &str) -> Result<f64, ProxyError> {
    let f: f64 = text.parse().unwrap_or(f64::INFINITY);
    if f.is_finite() {
        Ok(f)
    } else {
        Err(ProxyError::new(
            "OverflowError",
            "int too large to convert to float",
        ))
    }
}

/// `float(value)`.
pub(crate) fn float_of(v: &Value) -> Result<f64, ProxyError> {
    match v {
        Value::Bool(b) => Ok(f64::from(u8::from(*b))),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Ok(i as f64),
            None => Ok(n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) => py_text::parse_float(s)
            .map_err(|_| ProxyError::value(py_text::NumberError::float_message(s))),
        _ => {
            if let Some(Value::String(t)) = marker(v, "$int") {
                return big_to_float(t);
            }
            if let Some(Value::String(t)) = marker(v, "$num") {
                return Ok(num_marker(t));
            }
            if let Some(Value::String(t)) = marker(v, "$float") {
                return Ok(t.parse().unwrap_or(f64::NAN));
            }
            Err(ProxyError::new(
                "TypeError",
                format!(
                    "float() argument must be a string or a real number, not '{}'",
                    type_name(v)
                ),
            ))
        }
    }
}

/// A float for the bindings (`$num` for NaN, the infinities and -0.0).
pub(crate) fn float_value(f: f64) -> Value {
    if f.is_nan() {
        json!({"$num": "NaN"})
    } else if f.is_infinite() {
        json!({"$num": if f > 0.0 { "Infinity" } else { "-Infinity" }})
    } else if f == 0.0 && f.is_sign_negative() {
        json!({"$num": "-0"})
    } else {
        json!(f)
    }
}

fn port_arg(v: &Value) -> PortArg {
    PortArg {
        value: int_of(v),
        repr: py_value::bridge::repr(v),
    }
}

fn bytes_value(b: &[u8]) -> Value {
    json!({"$bytes": b})
}

/// `build_socks4_connect_request` with Python's argument handling.
pub fn socks4_packet(
    host: &Value,
    port: &Value,
    resolved: Option<&Value>,
    username: Option<&Value>,
) -> Result<Value, String> {
    let resolved = resolved.unwrap_or(&Value::Null);
    let source = if truthy(resolved) { resolved } else { host };
    let source = or_text(source, "strip")?;
    let repr = py_value::bridge::repr(host);
    let user = match username {
        None => Vec::new(),
        Some(Value::String(s)) => s.as_bytes().to_vec(),
        Some(other) => {
            // `username.encode` raises after the host and port checks.
            let attr = format!(
                "AttributeError: '{}' object has no attribute 'encode'",
                type_name(other)
            );
            return match api::socks4_request(&source, &repr, &port_arg(port), b"") {
                Err(e)
                    if e.class != "Socks4ProxyError"
                        || e.message.starts_with("Порожнє")
                        || e.message.starts_with("Некоректний порт") =>
                {
                    Err(e.to_text())
                }
                _ => Err(attr),
            };
        }
    };
    api::socks4_request(&source, &repr, &port_arg(port), &user)
        .map(|p| bytes_value(&p))
        .map_err(|e| e.to_text())
}

/// `build_socks5h_connect_request` with Python's argument handling.
pub fn socks5h_packet(host: &Value, port: &Value) -> Result<Value, String> {
    let text = or_text(host, "strip")?;
    api::socks5h_request(&text, &py_value::bridge::repr(host), &port_arg(port))
        .map(|p| bytes_value(&p))
        .map_err(|e| e.to_text())
}

fn opt_str(v: Option<&Value>, default: &str) -> Option<String> {
    match v {
        None => Some(default.to_string()),
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => None,
    }
}

fn timeout_arg(v: Option<&Value>, default: f64) -> TimeoutArg {
    let Some(v) = v else {
        return TimeoutArg::Number(default);
    };
    match v {
        Value::Bool(_) => TimeoutArg::Other,
        Value::Number(n) => TimeoutArg::Number(n.as_f64().unwrap_or(f64::NAN)),
        _ => {
            if let Some(Value::String(t)) = marker(v, "$int") {
                return big_to_float(t).map_or(TimeoutArg::TooLarge, TimeoutArg::Number);
            }
            if let Some(Value::String(t)) = marker(v, "$num") {
                return TimeoutArg::Number(num_marker(t));
            }
            if let Some(Value::String(t)) = marker(v, "$float") {
                return TimeoutArg::Number(t.parse().unwrap_or(f64::NAN));
            }
            TimeoutArg::Other
        }
    }
}

const FIELDS: [&str; 10] = [
    "enabled",
    "host",
    "port",
    "proxy_type",
    "connect_timeout",
    "read_timeout",
    "write_timeout",
    "healthcheck_url",
    "username",
    "password",
];

/// `ProxyConfig(**fields)`.
pub(crate) fn config_of(fields: &Value) -> Result<ProxyConfig, String> {
    let Value::Object(map) = fields else {
        return Err(format!(
            "TypeError: app.proxy.ProxyConfig() argument after ** must be a mapping, not {}",
            type_name(fields)
        ));
    };
    if let Some(key) = map.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        return Err(format!(
            "TypeError: ProxyConfig.__init__() got an unexpected keyword argument '{key}'"
        ));
    }
    // `(value or "")`; Err holds the type name of a truthy non-str.
    let text = |name: &str, default: &str| -> Result<String, String> {
        match map.get(name) {
            None => Ok(default.to_string()),
            Some(v) if !truthy(v) => Ok(String::new()),
            Some(Value::String(s)) => Ok(s.clone()),
            Some(other) => Err(type_name(other).to_string()),
        }
    };
    let host = text("host", api::DEFAULT_PROXY_HOST);
    let proxy_type = text("proxy_type", api::DEFAULT_PROXY_TYPE);
    let port = match map.get("port") {
        None => Some(api::DEFAULT_PROXY_PORT),
        Some(Value::Number(n)) => n.as_i64(),
        Some(_) => None,
    };
    let fields = ProxyFields {
        enabled: match map.get("enabled") {
            None => Some(true),
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => None,
        },
        host,
        port,
        proxy_type,
        connect_timeout: timeout_arg(map.get("connect_timeout"), api::DEFAULT_CONNECT_TIMEOUT),
        read_timeout: timeout_arg(map.get("read_timeout"), api::DEFAULT_READ_TIMEOUT),
        write_timeout: timeout_arg(map.get("write_timeout"), api::DEFAULT_WRITE_TIMEOUT),
        healthcheck_url: opt_str(map.get("healthcheck_url"), api::DEFAULT_HEALTHCHECK_URL),
        username: opt_str(map.get("username"), ""),
        password: opt_str(map.get("password"), ""),
    };
    ProxyConfig::new(fields).map_err(|e| e.to_text())
}

const PROTOCOLS: [Option<&str>; 10] = [
    None,
    Some(""),
    Some("socks5h"),
    Some(" SOCKS5 "),
    Some("socks4"),
    Some("socks4a"),
    Some("http"),
    Some("HTTPS"),
    Some("auto"),
    Some("ftp"),
];

fn attempt(r: Result<Value, ProxyError>) -> Value {
    match r {
        Ok(v) => json!({"ok": v}),
        Err(e) => json!({"error": e.to_text()}),
    }
}

fn pairs_object(pairs: &[(String, String)]) -> Value {
    Value::Object(pairs.iter().map(|(k, v)| (k.clone(), json!(v))).collect())
}

/// `repr(httpx.Timeout(...))`.
fn timeout_repr(c: &ProxyConfig) -> String {
    let f = py_value::float_str;
    let values = [
        c.connect_timeout,
        c.read_timeout,
        c.write_timeout,
        c.connect_timeout,
    ];
    if values.iter().all(|v| *v == values[0]) {
        return format!("Timeout(timeout={})", f(values[0]));
    }
    format!(
        "Timeout(connect={}, read={}, write={}, pool={})",
        f(values[0]),
        f(values[1]),
        f(values[2]),
        f(values[3])
    )
}

/// What the twin's `observe(cfg, texts)` returns.
pub(crate) fn observe(c: &ProxyConfig, texts: &[Value]) -> Value {
    let mut fields = Map::new();
    fields.insert("enabled".into(), json!(c.enabled));
    fields.insert("host".into(), json!(c.host));
    fields.insert("port".into(), json!(c.port));
    fields.insert("proxy_type".into(), json!(c.proxy_type));
    fields.insert("connect_timeout".into(), float_value(c.connect_timeout));
    fields.insert("read_timeout".into(), float_value(c.read_timeout));
    fields.insert("write_timeout".into(), float_value(c.write_timeout));
    fields.insert("healthcheck_url".into(), json!(c.healthcheck_url));
    fields.insert("username".into(), json!(c.username));
    fields.insert("password".into(), json!(c.password));
    let t = c.timeout();
    let timeouts = json!({
        "connect": float_value(t.connect.unwrap_or_default()),
        "read": float_value(t.read.unwrap_or_default()),
        "write": float_value(t.write.unwrap_or_default()),
        "pool": float_value(t.pool.unwrap_or_default()),
    });
    let urls: Vec<Value> = PROTOCOLS
        .iter()
        .map(|p| attempt(c.playwright_url(*p).map(Value::from)))
        .collect();
    let proxies: Vec<Value> = PROTOCOLS
        .iter()
        .map(|p| {
            attempt(
                c.playwright_proxy(p.unwrap_or(""))
                    .map(|pairs| pairs_object(&pairs)),
            )
        })
        .collect();
    json!({
        "repr": c.repr(),
        "fields": fields,
        "url": c.url(),
        "socks5h_url": c.socks5h_url(),
        "socks4_url": c.socks4_url(),
        "http_url": c.http_url(),
        "candidate_protocols": c.candidate_protocols(),
        "playwright_candidates": c.playwright_candidates().into_iter().map(|(p, u)| json!([p, u])).collect::<Vec<_>>(),
        "has_auth": c.has_auth(),
        "public_dict": py_value::bridge::to_bridge(&c.public_dict()),
        "timeout_extensions": timeouts,
        "timeout": timeout_repr(c),
        "playwright_url": urls,
        "playwright_proxy": proxies,
        "redacted": texts.iter().map(|t| c.redact_text(&py_str(t))).collect::<Vec<_>>(),
    })
}

/// The items of `list(value)` for the argument shapes the harness takes.
fn items(v: &Value) -> Option<Vec<Value>> {
    match v {
        Value::Array(a) => Some(a.clone()),
        _ => marker(v, "$tuple").and_then(Value::as_array).cloned(),
    }
}

/// Harness export `proxy_config(fields, texts)`.
pub fn proxy_config(fields: &Value, texts: &Value) -> Result<Value, String> {
    let config = config_of(fields)?;
    let texts = match texts {
        Value::String(s) => s.chars().map(|c| json!(c.to_string())).collect(),
        Value::Object(m) if marker(texts, "$tuple").is_none() => {
            m.keys().map(|k| json!(k)).collect()
        }
        other => items(other)
            .ok_or_else(|| format!("TypeError: '{}' object is not iterable", type_name(other)))?,
    };
    Ok(observe(&config, &texts))
}

/// Harness export `config_from_settings(attrs)`.
pub fn config_from_settings(attrs: &Value) -> Result<Value, String> {
    let Value::Object(map) = attrs else {
        return Err(format!(
            "TypeError: types.SimpleNamespace() argument after ** must be a mapping, not {}",
            type_name(attrs)
        ));
    };
    let get = |name: &str| map.get(name);
    let or_default = |name: &str, default: &str| match get(name) {
        Some(v) if truthy(v) => py_str(v),
        _ => default.to_string(),
    };
    let err = |e: ProxyError| e.to_text();
    let enabled = get("proxy_enabled").is_some_and(truthy);
    let host = or_default("proxy_host", api::DEFAULT_PROXY_HOST);
    let port = match get("proxy_port") {
        None => PyInt::Small(api::DEFAULT_PROXY_PORT),
        Some(v) => int_of(v).map_err(err)?,
    };
    let proxy_type = or_default("proxy_type", api::DEFAULT_PROXY_TYPE);
    let mut timeouts = [0.0; 3];
    let names = [
        "proxy_connect_timeout",
        "proxy_read_timeout",
        "proxy_write_timeout",
    ];
    let defaults = [
        api::DEFAULT_CONNECT_TIMEOUT,
        api::DEFAULT_READ_TIMEOUT,
        api::DEFAULT_WRITE_TIMEOUT,
    ];
    for i in 0..3 {
        timeouts[i] = match get(names[i]) {
            None => defaults[i],
            Some(v) => float_of(v).map_err(err)?,
        };
    }
    let url = or_default("proxy_healthcheck_url", api::DEFAULT_HEALTHCHECK_URL);
    let raw = |name: &str| match get(name) {
        None => Some(String::new()),
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => None,
    };
    let config = ProxyConfig::new(ProxyFields {
        enabled: Some(enabled),
        host: Ok(host),
        port: match port {
            PyInt::Small(p) => Some(p),
            PyInt::Big(_) => None,
        },
        proxy_type: Ok(proxy_type),
        connect_timeout: TimeoutArg::Number(timeouts[0]),
        read_timeout: TimeoutArg::Number(timeouts[1]),
        write_timeout: TimeoutArg::Number(timeouts[2]),
        healthcheck_url: Some(url),
        username: raw("proxy_username"),
        password: raw("proxy_password"),
    })
    .map_err(err)?;
    Ok(observe(&config, &[]))
}

/// `dict(value or {})` as (key, value) pairs.
fn py_dict(v: &Value) -> Result<Vec<(Value, Value)>, String> {
    if !truthy(v) {
        return Ok(Vec::new());
    }
    match v {
        Value::Object(m) => {
            if let Some(Value::Array(pairs)) = marker(v, "$dict") {
                return Ok(pairs.iter().map(|p| (p[0].clone(), p[1].clone())).collect());
            }
            Ok(m.iter().map(|(k, x)| (json!(k), x.clone())).collect())
        }
        Value::String(s) => Err(format!(
            "ValueError: dictionary update sequence element #0 has length {}; 2 is required",
            s.chars().next().map_or(0, |_| 1)
        )),
        other => {
            let list = items(other).ok_or_else(|| {
                format!("TypeError: '{}' object is not iterable", type_name(other))
            })?;
            let mut out = Vec::new();
            for (i, item) in list.iter().enumerate() {
                let pair: Vec<Value> = match item {
                    Value::String(s) => s.chars().map(|c| json!(c.to_string())).collect(),
                    other => items(other).ok_or_else(|| {
                        format!("TypeError: cannot convert dictionary update sequence element #{i} to a sequence")
                    })?,
                };
                if pair.len() != 2 {
                    return Err(format!(
                        "ValueError: dictionary update sequence element #{i} has length {}; 2 is required",
                        pair.len()
                    ));
                }
                out.push((pair[0].clone(), pair[1].clone()));
            }
            Ok(out)
        }
    }
}

fn dict_value(pairs: Vec<(Value, Value)>) -> Value {
    if pairs.iter().all(|(k, _)| k.is_string()) {
        let mut m = Map::new();
        for (k, v) in pairs {
            m.insert(k.as_str().unwrap_or_default().to_string(), v);
        }
        Value::Object(m)
    } else {
        json!({"$dict": pairs.into_iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>()})
    }
}

fn set_key(pairs: &mut Vec<(Value, Value)>, key: &str, value: Value) {
    match pairs.iter_mut().find(|(k, _)| k.as_str() == Some(key)) {
        Some(slot) => slot.1 = value,
        None => pairs.push((json!(key), value)),
    }
}

/// Harness export `default_timeouts(extensions, connect, read, write)`.
pub fn default_timeouts(extensions: &Value, values: [&Value; 3]) -> Result<Value, String> {
    let mut ext = py_dict(extensions)?;
    let timeout = ext
        .iter()
        .find(|(k, _)| k.as_str() == Some("timeout"))
        .map_or(Value::Null, |(_, v)| v.clone());
    let mut timeouts = py_dict(&timeout)?;
    for (key, val) in ["connect", "read", "write", "pool"]
        .iter()
        .zip([values[0], values[1], values[2], values[0]])
    {
        let unset = timeouts
            .iter()
            .find(|(k, _)| k.as_str() == Some(key))
            .is_none_or(|(_, v)| v.is_null());
        if unset {
            let f = float_of(val).map_err(|e| e.to_text())?;
            set_key(&mut timeouts, key, float_value(f));
        }
    }
    set_key(&mut ext, "timeout", dict_value(timeouts));
    Ok(dict_value(ext))
}

/// Harness export `healthcheck_request_url(url)`.
pub fn healthcheck_request_url(url: &Value) -> Result<Value, String> {
    match url {
        Value::String(s) => api::healthcheck_request_url(s)
            .map(Value::from)
            .map_err(|e| e.to_text()),
        other if !truthy(other) => Ok(other.clone()),
        other if marker(other, "$bytes").is_some() => Ok(other.clone()),
        other => Err(format!(
            "AttributeError: '{}' object has no attribute 'decode'",
            type_name(other)
        )),
    }
}

/// Harness export `extract_ip(status, headers, body)`.
pub fn extract_ip(_status: &Value, headers: &Value, body: &Value) -> Result<String, String> {
    let Value::String(body) = body else {
        return Err("TypeError: body must be a str".into());
    };
    encode_check(body, "latin-1", 0xff)?;
    let headers = py_httpx::Headers {
        raw: header_pairs(headers)?,
    };
    api::extract_ip(&headers, &api::latin1(body)).map_err(|e| e.to_text())
}

/// `text.encode(codec)` for a codec of the first `limit + 1` code points: CPython's
/// `UnicodeEncodeError` text for the first run of characters it cannot encode.
fn encode_check(text: &str, codec: &str, limit: u32) -> Result<(), String> {
    let chars: Vec<char> = text.chars().collect();
    let Some(start) = chars.iter().position(|&c| u32::from(c) > limit) else {
        return Ok(());
    };
    let run = chars[start..]
        .iter()
        .take_while(|&&c| u32::from(c) > limit)
        .count();
    let what = if run == 1 {
        let c = u32::from(chars[start]);
        let backslash = char::from(0x5c);
        let shown = if c <= 0xff {
            format!("{backslash}x{c:02x}")
        } else if c <= 0xffff {
            format!("{backslash}u{c:04x}")
        } else {
            format!("{backslash}U{c:08x}")
        };
        format!("character '{shown}' in position {start}")
    } else {
        format!("characters in position {start}-{}", start + run - 1)
    };
    Err(format!(
        "UnicodeEncodeError: '{codec}' codec can't encode {what}: ordinal not in range({})",
        limit + 1
    ))
}

/// The class repr httpx puts in its header type errors.
fn class_repr(v: &Value) -> String {
    format!("<class '{}'>", type_name(v))
}

/// One header name or value as `httpx.Headers` normalises it (`str` encoded as ASCII).
fn header_part(v: &Value, name: bool) -> Result<Vec<u8>, String> {
    match v {
        Value::String(s) => {
            encode_check(s, "ascii", 0x7f)?;
            Ok(s.as_bytes().to_vec())
        }
        other => match marker(other, "$bytes").and_then(Value::as_array) {
            Some(b) => Ok(b
                .iter()
                .filter_map(Value::as_u64)
                .map(|x| x as u8)
                .collect()),
            None if name => Err(format!(
                "AttributeError: '{}' object has no attribute 'encode'",
                type_name(other)
            )),
            None => Err(format!(
                "TypeError: Header value must be str or bytes, not {}",
                class_repr(other)
            )),
        },
    }
}

/// Header pairs as bytes.
type RawHeaders = Vec<(Vec<u8>, Vec<u8>)>;

/// `httpx.Headers(headers).raw`: a mapping's items, or `for k, v in headers`.
fn header_pairs(headers: &Value) -> Result<RawHeaders, String> {
    let unpack = |item: &Value| -> Result<(Value, Value), String> {
        let parts: Vec<Value> = match item {
            Value::String(s) => s.chars().map(|c| json!(c.to_string())).collect(),
            Value::Object(m) if marker(item, "$tuple").is_none() => {
                m.keys().map(|k| json!(k)).collect()
            }
            other => items(other).ok_or_else(|| {
                format!(
                    "TypeError: cannot unpack non-iterable {} object",
                    type_name(other)
                )
            })?,
        };
        match parts.len() {
            2 => Ok((parts[0].clone(), parts[1].clone())),
            n if n > 2 => Err("ValueError: too many values to unpack (expected 2)".into()),
            n => Err(format!(
                "ValueError: not enough values to unpack (expected 2, got {n})"
            )),
        }
    };
    let pairs: Vec<(Value, Value)> = match headers {
        Value::Null => Vec::new(),
        Value::Object(m)
            if marker(headers, "$tuple").is_none() && marker(headers, "$set").is_none() =>
        {
            m.iter().map(|(k, v)| (json!(k), v.clone())).collect()
        }
        Value::String(s) => s
            .chars()
            .map(|c| unpack(&json!(c.to_string())))
            .collect::<Result<_, _>>()?,
        other => items(other)
            .ok_or_else(|| format!("TypeError: '{}' object is not iterable", type_name(other)))?
            .iter()
            .map(unpack)
            .collect::<Result<_, _>>()?,
    };
    pairs
        .iter()
        .map(|(k, v)| Ok((header_part(k, true)?, header_part(v, false)?)))
        .collect()
}
