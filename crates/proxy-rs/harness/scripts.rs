//! The Rust twins of `auto_script`, `client_script` and `health_script`
//! (record-env/proxy_twin.py): the transports scripted, the hooks recorded.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use logs_rs::port::api::{ProviderRequest, RequestError};
use serde_json::{Map, Value, json};

use super::{config_of, float_of, float_value, int_of, malformed};
use crate::port::api::{
    self, AutoProxyTransport, BoxFuture, ClientOptions, Conn, HeaderList, HealthOptions, Hooks,
    NetworkBackend, ProxyError, Request, Response, Timeouts, Transport, Url, Verify, from_latin1,
    latin1,
};

/// 2026-01-02T03:04:05Z, the twin's `FIXED_NOW`.
pub(crate) const FIXED_NOW: i64 = 1_767_323_045;

type Shared<T> = Arc<Mutex<T>>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the recording hooks saw.
#[derive(Default)]
struct Seen {
    sleeps: Vec<Value>,
    entries: Vec<Value>,
    logs: Vec<Value>,
}

fn entry_json(r: &ProviderRequest) -> Value {
    let mut m = Map::new();
    let mut put = |k: &str, v: Option<Value>| {
        if let Some(v) = v {
            m.insert(k.into(), v);
        }
    };
    put("source_id", Some(json!(r.source_id)));
    put("operation", Some(json!(r.operation)));
    put("transport", Some(json!(r.transport)));
    put("channel", Some(json!(r.channel)));
    put(
        "proxy_protocol",
        r.proxy_protocol.as_ref().map(|v| json!(v)),
    );
    put("proxy_server", r.proxy_server.as_ref().map(|v| json!(v)));
    put("attempt", r.attempt.as_ref().map(|v| json!(v)));
    put("status", Some(json!(r.status)));
    put("duration_ms", r.duration_ms.map(float_value));
    put("target", Some(json!(r.target)));
    put("reason", r.reason.as_ref().map(|v| json!(v)));
    put(
        "error",
        r.error.as_ref().map(|e| match e {
            RequestError::Text(t) => json!(t),
            RequestError::Exception {
                name,
                message,
                error_code,
            } => {
                json!({"class": name, "message": message, "error_code": error_code})
            }
        }),
    );
    put("error_code", r.error_code.as_ref().map(|v| json!(v)));
    Value::Object(m)
}

fn hooks(seen: &Shared<Seen>) -> Hooks {
    let (s1, s2, s3) = (seen.clone(), seen.clone(), seen.clone());
    Hooks {
        sleep: Arc::new(move |delay: f64| {
            lock(&s1).sleeps.push(float_value(delay));
            Box::pin(async {})
        }),
        record: Arc::new(move |r: ProviderRequest| lock(&s2).entries.push(entry_json(&r))),
        log: Arc::new(move |level: &str, message: String| {
            lock(&s3).logs.push(json!([level, message]))
        }),
        perf_counter: Arc::new(|| 100.0),
        utcnow: Arc::new(|| {
            jiff::Timestamp::from_second(FIXED_NOW).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        }),
    }
}

fn take(seen: &Shared<Seen>) -> Map<String, Value> {
    let mut s = lock(seen);
    let mut m = Map::new();
    m.insert("sleeps".into(), Value::Array(std::mem::take(&mut s.sleeps)));
    m.insert(
        "entries".into(),
        Value::Array(std::mem::take(&mut s.entries)),
    );
    m.insert("logs".into(), Value::Array(std::mem::take(&mut s.logs)));
    m
}

/// `extensions["timeout"]` as the twin shows it: keys in the order the dict got them.
fn timeout_json(t: &Timeouts, order: &[String]) -> Value {
    let mut m = Map::new();
    let value = |k: &str| match k {
        "connect" => t.connect,
        "read" => t.read,
        "write" => t.write,
        _ => t.pool,
    };
    for k in order
        .iter()
        .map(String::as_str)
        .chain(["connect", "read", "write", "pool"])
    {
        if !m.contains_key(k) && ["connect", "read", "write", "pool"].contains(&k) {
            m.insert(k.into(), value(k).map_or(Value::Null, float_value));
        }
    }
    Value::Object(m)
}

fn headers_json(h: &[(String, String)]) -> Value {
    Value::Array(h.iter().map(|(k, v)| json!([k, v])).collect())
}

fn headers_of(v: Option<&Value>) -> Result<HeaderList, String> {
    let mut out = Vec::new();
    match v {
        None | Some(Value::Null) => {}
        Some(Value::Array(pairs)) => {
            for p in pairs {
                match p.as_array().map(Vec::as_slice) {
                    Some([Value::String(k), Value::String(v)]) => out.push((k.clone(), v.clone())),
                    _ => return Err(malformed("headers")),
                }
            }
        }
        Some(Value::Object(m)) => {
            for (k, v) in m {
                out.push((
                    k.clone(),
                    v.as_str().ok_or_else(|| malformed("headers"))?.to_string(),
                ));
            }
        }
        Some(_) => return Err(malformed("headers")),
    }
    Ok(out)
}

/// A transport that answers from a queue and records what it received.
struct Scripted {
    queue: Mutex<VecDeque<Value>>,
    calls: Shared<Vec<Value>>,
    protocol: Option<&'static str>,
    last_protocol: Option<String>,
    order: Shared<Vec<String>>,
}

fn outcome(spec: &Value) -> Result<Result<Response, ProxyError>, String> {
    let Value::Object(m) = spec else {
        return Err(malformed("outcome"));
    };
    if let Some(class) = m.get("raise") {
        let class = class.as_str().ok_or_else(|| malformed("outcome"))?;
        let message = m
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let rep = m.get("rep").and_then(Value::as_i64);
        let status = m.get("status_code").and_then(Value::as_i64);
        let e = match class {
            "ProxyHostUnreachableError" => ProxyError::host_unreachable(message, rep.unwrap_or(4)),
            "ProxyBadGatewayError" => ProxyError::bad_gateway(message, status.unwrap_or(502)),
            "Socks4ProxyError" => ProxyError::socks4(message, rep),
            "Socks5ProxyError" => ProxyError::socks5(message, rep),
            "ProxyTransportError"
            | "ProxyProtocolMismatchError"
            | "ProxyAuthenticationError"
            | "ProxyCellularUnavailableError"
            | "ConnectError"
            | "ConnectTimeout"
            | "ReadTimeout"
            | "WriteTimeout"
            | "ReadError"
            | "WriteError"
            | "ProxyError"
            | "RemoteProtocolError"
            | "RuntimeError"
            | "ValueError" => ProxyError::new(class, message),
            _ => {
                return Err(format!(
                    "TypeError: malformed outcome: unknown class {class}"
                ));
            }
        };
        return Ok(Err(e));
    }
    let status = m
        .get("status")
        .and_then(Value::as_u64)
        .ok_or_else(|| malformed("outcome"))?;
    let headers = headers_of(m.get("headers"))?;
    let body = latin1(m.get("body").and_then(Value::as_str).unwrap_or(""));
    let mut response = Response::new(
        u16::try_from(status).map_err(|_| malformed("outcome"))?,
        headers,
        body,
    );
    response.reason = m.get("reason").and_then(Value::as_str).map(latin1);
    Ok(Ok(response))
}

impl Scripted {
    fn new(
        queue: &[Value],
        calls: Shared<Vec<Value>>,
        protocol: Option<&'static str>,
        order: Shared<Vec<String>>,
    ) -> Self {
        Scripted {
            queue: Mutex::new(queue.iter().cloned().collect()),
            calls,
            protocol,
            last_protocol: None,
            order,
        }
    }

    fn answer(&self, request: Request) -> Result<Response, ProxyError> {
        let mut call = Map::new();
        call.insert("method".into(), json!(request.method));
        call.insert("url".into(), json!(request.url.to_string()));
        call.insert("headers".into(), headers_json(&request.headers));
        call.insert("body".into(), json!(from_latin1(&request.body)));
        call.insert(
            "timeout".into(),
            timeout_json(&request.timeout, &lock(&self.order)),
        );
        if let Some(p) = self.protocol {
            call.insert("protocol".into(), json!(p));
        }
        lock(&self.calls).push(Value::Object(call));
        let Some(next) = lock(&self.queue).pop_front() else {
            return Err(ProxyError::new("ConnectError", "no scripted outcome"));
        };
        // A malformed outcome was refused before the script ran (`check_outcomes`).
        outcome(&next).unwrap_or_else(|e| Err(ProxyError::new("TypeError", e)))
    }
}

impl Transport for Scripted {
    fn handle(&self, request: Request) -> BoxFuture<'_, Result<Response, ProxyError>> {
        let answer = self.answer(request);
        Box::pin(async move { answer })
    }

    fn last_protocol(&self) -> Option<String> {
        self.last_protocol.clone()
    }
}

fn check_outcomes(list: &[Value]) -> Result<(), String> {
    list.iter().try_for_each(|o| outcome(o).map(drop))
}

fn list<'a>(spec: &'a Map<String, Value>, key: &str) -> Result<&'a [Value], String> {
    match spec.get(key) {
        None => Ok(&[]),
        Some(Value::Array(a)) => Ok(a),
        Some(_) => Err(malformed("spec")),
    }
}

fn spec_of(spec: &Value) -> Result<(&Map<String, Value>, api::ProxyConfig), String> {
    let Value::Object(m) = spec else {
        return Err(malformed("spec"));
    };
    let fields = m.get("config").cloned().unwrap_or_else(|| json!({}));
    if !fields.is_object() {
        return Err(malformed("spec"));
    }
    Ok((m, config_of(&fields)?))
}

/// The twin's `Refusing` network backend: every connection is recorded in `calls` and refused.
struct Refusing(Shared<Vec<Value>>);

impl NetworkBackend for Refusing {
    fn connect_tcp<'a>(
        &'a self,
        host: &'a str,
        port: u16,
        timeout: Option<f64>,
    ) -> BoxFuture<'a, Result<Conn, ProxyError>> {
        let timeout = timeout.map_or(Value::Null, float_value);
        lock(&self.0).push(json!({"connect": format!("{host}:{port}"), "timeout": timeout}));
        Box::pin(async { Err(ProxyError::new("ConnectError", "scripted: no network")) })
    }
}

/// Whether `spec["network"]` is `"refused"`.
fn refused(m: &Map<String, Value>) -> bool {
    m.get("network").and_then(Value::as_str) == Some("refused")
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))
}

fn exc_info(e: &ProxyError) -> Value {
    json!({"class": e.class, "message": e.message, "error_code": e.error_code(), "rep": e.rep, "status_code": e.status_code})
}

fn retries_of(m: &Map<String, Value>, default: i64) -> Result<(i64, Option<f64>), String> {
    let retries = match m.get("retries") {
        None => default,
        Some(v) => int_of(v).map_err(|e| e.to_text())?.saturating_i64(),
    };
    let delay = match m.get("retry_delay") {
        None | Some(Value::Null) => None,
        Some(v) => Some(float_of(v).map_err(|e| e.to_text())?),
    };
    Ok((retries, delay))
}

/// `build_request(spec)`: `httpx.Request` of a request spec; the order of its timeout keys.
fn build_request(spec: &Value) -> Result<(Request, Vec<String>), String> {
    let Value::Object(m) = spec else {
        return Err(malformed("request"));
    };
    let Some(Value::String(url)) = m.get("url") else {
        return Err(malformed("request"));
    };
    let url = Url::parse(url).map_err(|e| e.to_text())?;
    let method = m.get("method").and_then(Value::as_str).unwrap_or("GET");
    let body = m.get("body").and_then(Value::as_str).map(latin1);
    let (timeout, order) = match m.get("timeout") {
        Some(Value::Object(t)) => {
            let get = |k: &str| t.get(k).and_then(Value::as_f64);
            let timeout = Timeouts {
                connect: get("connect"),
                read: get("read"),
                write: get("write"),
                pool: get("pool"),
            };
            (timeout, t.keys().cloned().collect())
        }
        _ => (
            Timeouts {
                connect: None,
                read: None,
                write: None,
                pool: None,
            },
            Vec::new(),
        ),
    };
    Ok((
        Request::build(method, url, headers_of(m.get("headers"))?, body, timeout),
        order,
    ))
}

/// Harness export `auto_script(spec)`.
pub fn auto_script(spec: &Value) -> Result<Value, String> {
    let (m, config) = spec_of(spec)?;
    let (retries, delay) = retries_of(m, api::PROXY_RETRIES)?;
    let calls: Shared<Vec<Value>> = Arc::default();
    let seen: Shared<Seen> = Arc::default();
    // The original makes its three protocol transports first: their errors fail the script.
    let real = AutoProxyTransport::with_backend(
        config.clone(),
        Verify::Default,
        retries,
        delay,
        Some(Arc::new(Refusing(calls.clone()))),
        hooks(&seen),
    )
    .map_err(|e| e.to_text())?;
    let outcomes = match m.get("outcomes") {
        None => Map::new(),
        Some(Value::Object(o)) => o.clone(),
        Some(_) => return Err(malformed("spec")),
    };
    let requests = list(m, "requests")?;
    let mut built = Vec::new();
    for r in requests {
        built.push(build_request(r)?);
    }
    let order: Shared<Vec<String>> = Arc::default();
    let mut scripted: Vec<Arc<dyn Transport>> = Vec::new();
    for p in ["socks5h", "socks4", "http"] {
        let queue = outcomes
            .get(p)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        check_outcomes(queue)?;
        scripted.push(Arc::new(Scripted::new(
            queue,
            calls.clone(),
            Some(p),
            order.clone(),
        )));
    }
    let [a, b, c]: [Arc<dyn Transport>; 3] = scripted.try_into().map_err(|_| malformed("spec"))?;
    let auto = if refused(m) {
        real
    } else {
        AutoProxyTransport::with_transports(config, retries, delay, [a, b, c], hooks(&seen))
    };
    let rt = runtime()?;
    let mut results = Vec::new();
    for (request, keys) in built {
        *lock(&order) = keys;
        let result = match rt.block_on(auto.handle(request)) {
            Ok(r) => match r.body_error {
                Some(e) => json!({"error": exc_info(&e)}),
                None => json!({"status": r.status, "body": from_latin1(&r.body)}),
            },
            Err(e) => json!({"error": exc_info(&e)}),
        };
        let mut out = Map::new();
        out.insert("result".into(), result);
        out.insert(
            "calls".into(),
            Value::Array(std::mem::take(&mut *lock(&calls))),
        );
        out.insert("last_protocol".into(), json!(auto.last_protocol()));
        out.extend(take(&seen));
        results.push(Value::Object(out));
    }
    Ok(Value::Array(results))
}

fn response_json(r: &api::ClientResponse) -> Value {
    json!({
        "status": r.status,
        "reason": r.reason_phrase,
        "url": r.url.to_string(),
        "headers": headers_json(&r.headers),
        "content": from_latin1(&r.content),
        "history": r.history.iter().map(|(s, u)| json!([s, u.to_string()])).collect::<Vec<_>>(),
    })
}

/// Harness export `client_script(spec)`.
pub fn client_script(spec: &Value) -> Result<Value, String> {
    let (m, config) = spec_of(spec)?;
    let responses = list(m, "responses")?;
    check_outcomes(responses)?;
    let calls: Shared<Vec<Value>> = Arc::default();
    let transport = Arc::new(Scripted::new(
        responses,
        calls.clone(),
        None,
        Arc::default(),
    ));
    let follow = m.get("follow_redirects").is_none_or(super::truthy);
    let headers = match m.get("headers") {
        None | Some(Value::Null) => None,
        other => Some(headers_of(other)?),
    };
    let client = api::create_proxy_client(
        &config,
        ClientOptions {
            headers,
            follow_redirects: follow,
            transport: Some(transport),
            ..ClientOptions::default()
        },
    )
    .map_err(|e| e.to_text())?
    .with_clock(Arc::new(|| FIXED_NOW));
    let rt = runtime()?;
    let mut results = Vec::new();
    for req in list(m, "requests")? {
        let Value::Object(r) = req else {
            return Err(malformed("request"));
        };
        let Some(Value::String(url)) = r.get("url") else {
            return Err(malformed("request"));
        };
        let method = r.get("method").and_then(Value::as_str).unwrap_or("GET");
        let headers = match r.get("headers") {
            None | Some(Value::Null) => None,
            other => Some(headers_of(other)?),
        };
        let body = r.get("body").and_then(Value::as_str).map(latin1);
        let result = match rt.block_on(client.request(method, url, headers.as_deref(), body)) {
            Ok(resp) => response_json(&resp),
            Err(e) => json!({"error": exc_info(&e)}),
        };
        let calls = std::mem::take(&mut *lock(&calls));
        results.push(json!({"result": result, "calls": calls}));
    }
    Ok(Value::Array(results))
}

/// Harness export `health_script(spec)`.
pub fn health_script(spec: &Value) -> Result<Value, String> {
    let (m, config) = spec_of(spec)?;
    let responses = list(m, "responses")?;
    check_outcomes(responses)?;
    let calls: Shared<Vec<Value>> = Arc::default();
    let mut scripted = Scripted::new(responses, calls.clone(), None, Arc::default());
    if let Some(p) = m.get("last_protocol") {
        scripted.last_protocol = p.as_str().map(str::to_string);
    }
    let (retries, retry_delay) = retries_of(m, 1)?;
    let url = match m.get("url") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(malformed("spec")),
    };
    let seen: Shared<Seen> = Arc::default();
    let network: Option<Arc<dyn NetworkBackend>> = Some(Arc::new(Refusing(calls.clone())));
    let options = HealthOptions {
        url,
        transport: (!refused(m)).then(|| Arc::new(scripted) as Arc<dyn Transport>),
        retries,
        retry_delay,
        network_backend: network.filter(|_| refused(m)),
        ..HealthOptions::default()
    };
    let rt = runtime()?;
    let result = rt
        .block_on(api::check_proxy_health(&config, options, &hooks(&seen)))
        .map_err(|e| e.to_text())?;
    let mut out = Map::new();
    out.insert(
        "result".into(),
        py_value::bridge::to_bridge(&result.to_py()),
    );
    out.insert(
        "calls".into(),
        Value::Array(std::mem::take(&mut *lock(&calls))),
    );
    out.extend(take(&seen));
    Ok(Value::Object(out))
}
