//! The harness export `script` (`src/port.rs`): the Rust twin of
//! `record-env/request_security_twin.py`, which documents the steps. The monotonic clock starts
//! at 1000.0 and moves only on "tick" steps.

use super::api::{self, BodyCount, Clock, Limiters, PublicRateLimiter};
use admin_auth_rs::port::api::{RequestHead, route_path};
use serde_json::{Value, json};
use starlette_compat::headers::{from_latin1, latin1, lower_name};
use starlette_compat::response::Response;
use std::sync::{Arc, Mutex, PoisonError};

const INDEX: &str = "IndexError: list index out of range";

fn type_error(message: &str) -> String {
    format!("TypeError: {message}")
}

fn arg(args: &[Value], at: usize) -> Result<&Value, String> {
    args.get(at).ok_or_else(|| INDEX.to_string())
}

fn text(value: &Value) -> Result<&str, String> {
    value
        .as_str()
        .ok_or_else(|| type_error("a str is required"))
}

fn int(value: &Value) -> Result<i64, String> {
    value
        .as_i64()
        .ok_or_else(|| type_error("an int is required"))
}

fn count(value: &Value) -> Result<usize, String> {
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| type_error("an int is required"))
}

/// A window: a number, or a str read as `float(str)` ("nan", "inf", "-inf").
fn window(value: &Value) -> Result<f64, String> {
    match value {
        Value::Number(n) => n.as_f64().ok_or_else(|| type_error("not a number")),
        Value::String(s) => match s.to_ascii_lowercase().as_str() {
            "nan" => Ok(f64::NAN),
            "inf" => Ok(f64::INFINITY),
            "-inf" => Ok(f64::NEG_INFINITY),
            _ => s
                .parse()
                .map_err(|_| format!("ValueError: could not convert string to float: '{s}'")),
        },
        _ => Err(type_error("must be real number")),
    }
}

fn wait_json(wait: Option<i64>) -> Value {
    json!(wait)
}

fn request(value: &Value) -> Result<RequestHead, String> {
    let Value::Object(fields) = value else {
        return Err(type_error("a request is a dict"));
    };
    let field = |name: &str, default: &str| -> Result<String, String> {
        fields
            .get(name)
            .map_or(Ok(default.to_string()), |v| text(v).map(str::to_string))
    };
    let encode = |s: &str| latin1(s).map_err(|e| format!("UnicodeEncodeError: {e}"));
    let mut headers = Vec::new();
    for pair in fields
        .get("headers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let [name, value] = pair.as_array().map(Vec::as_slice).unwrap_or_default() else {
            return Err(type_error("a header is [name, value]"));
        };
        headers.push((lower_name(&encode(text(name)?)?), encode(text(value)?)?));
    }
    let client = match fields.get("client") {
        None => Some("127.0.0.1".to_string()),
        Some(Value::Null) => None,
        Some(other) => Some(text(other)?.to_string()),
    };
    Ok(RequestHead {
        method: field("method", "GET")?,
        path: field("path", "/")?,
        root_path: field("root_path", "")?,
        query: Vec::new(),
        scheme: "http".to_string(),
        client,
        headers,
    })
}

fn response_json(answer: &Response) -> Value {
    let headers: Vec<Value> = answer
        .headers
        .fields()
        .iter()
        .map(|(k, v)| json!([from_latin1(k), from_latin1(v)]))
        .collect();
    json!({"status": answer.status, "headers": headers, "body": String::from_utf8_lossy(&answer.body)})
}

struct Run {
    now: Arc<Mutex<f64>>,
    limiter: Option<PublicRateLimiter>,
    state: Option<Limiters>,
}

impl Run {
    fn clock(&self) -> Clock {
        let now = Arc::clone(&self.now);
        Arc::new(move || *now.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn body(&self, args: &[Value]) -> Result<Value, String> {
        let head = request(arg(args, 0)?)?;
        let chunks = arg(args, 1)?
            .as_array()
            .ok_or_else(|| type_error("chunks is a list"))?;
        let limit = api::body_limit(route_path(&head.path, &head.root_path));
        if let Err(refusal) = api::check_content_length(&head.headers, limit) {
            return Ok(response_json(&refusal.response()));
        }
        let mut received = BodyCount::new(limit);
        for size in chunks {
            if size.as_i64() == Some(-1) {
                return Ok(json!("disconnected"));
            }
            if let Err(refusal) = received.add(count(size)?) {
                return Ok(response_json(&refusal.response()));
            }
        }
        Ok(json!({"pass": received.received}))
    }

    fn step(&mut self, step: &Value) -> Result<Value, String> {
        let malformed = || type_error("a step is a list that starts with its name");
        let (op, args) = step
            .as_array()
            .and_then(|s| s.split_first())
            .ok_or_else(malformed)?;
        let op = op.as_str().ok_or_else(malformed)?;
        match op {
            "tick" => {
                let dt = arg(args, 0)?
                    .as_f64()
                    .ok_or_else(|| type_error("unsupported operand type"))?;
                *self.now.lock().unwrap_or_else(PoisonError::into_inner) += dt;
                return Ok(Value::Null);
            }
            "limiter" => {
                let (limit, window, max_clients) = (
                    int(arg(args, 0)?)?,
                    window(arg(args, 1)?)?,
                    int(arg(args, 2)?)?,
                );
                self.limiter = None;
                return Ok(
                    match PublicRateLimiter::new(limit, window, max_clients, self.clock()) {
                        Ok(limiter) => {
                            self.limiter = Some(limiter);
                            Value::Null
                        }
                        Err(e) => json!({"error": e.split(':').next().unwrap_or_default()}),
                    },
                );
            }
            "state" => {
                self.state = None;
                return Ok(match Limiters::new(int(arg(args, 0)?)?, self.clock()) {
                    Ok(state) => {
                        self.state = Some(state);
                        Value::Null
                    }
                    Err(e) => json!({"error": e.split(':').next().unwrap_or_default()}),
                });
            }
            "request" => {
                let Some(state) = &self.state else {
                    return Ok(json!({"error": "NoState"}));
                };
                let head = request(arg(args, 0)?)?;
                return Ok(match state.check(&head) {
                    Some(wait) => response_json(&api::too_many_requests(wait)),
                    None => json!({"pass": 0}),
                });
            }
            "body" => return self.body(args),
            _ => {}
        }
        let Some(limiter) = &self.limiter else {
            return Ok(json!({"error": "NoLimiter"}));
        };
        Ok(match op {
            "hit" => wait_json(limiter.retry_after(text(arg(args, 0)?)?)),
            "hits" => {
                let (client, n) = (text(arg(args, 0)?)?, count(arg(args, 1)?)?);
                Value::Array(
                    (0..n)
                        .map(|_| wait_json(limiter.retry_after(client)))
                        .collect(),
                )
            }
            "fill" => {
                let (prefix, n) = (text(arg(args, 0)?)?, count(arg(args, 1)?)?);
                let limited = (0..n)
                    .filter(|index| limiter.retry_after(&format!("{prefix}{index}")).is_some())
                    .count();
                json!([n - limited, limited])
            }
            "clear" => {
                limiter.clear();
                Value::Null
            }
            "clients" => {
                let snapshot = limiter.snapshot();
                let clients: Vec<Value> = snapshot
                    .clients
                    .into_iter()
                    .map(|(c, t, s)| json!([c, t, s]))
                    .collect();
                json!({"clients": clients, "overflow": snapshot.overflow.map(|(t, s)| json!([t, s]))})
            }
            other => return Err(format!("ValueError: unknown step '{other}'")),
        })
    }
}

/// Runs the steps; a failed step gives `{"error": class}`, a malformed one fails the script.
pub fn run(steps: Value) -> Result<Value, String> {
    let Value::Array(steps) = steps else {
        return Err(type_error("steps must be a list"));
    };
    let mut run = Run {
        now: Arc::new(Mutex::new(1000.0)),
        limiter: None,
        state: None,
    };
    let out = steps
        .iter()
        .map(|step| run.step(step))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Value::Array(out))
}
