//! The Rust drivers of the harness exports (record-env/http_client_twin.py holds their Python
//! twins): the settings object as `types.SimpleNamespace(**attrs)`, and prepare_ssl_context on a
//! folder made from tests/fixtures/pki.json.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use proxy_rs::port::api::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_HEALTHCHECK_URL, DEFAULT_PROXY_HOST, DEFAULT_PROXY_PORT,
    DEFAULT_PROXY_TYPE, DEFAULT_READ_TIMEOUT, DEFAULT_WRITE_TIMEOUT, ProxyConfig, ProxyError,
    ProxyFields, TimeoutArg, Transport,
};
use py_text::PyInt;
use serde_json::{Map, Value, json};

use crate::port::api::{
    CertArg, ProviderHttpOptions, ProviderSettings, Roots, SslContext, VerifyArg,
    prepare_ssl_context_with, provider_http_options, required_provider_proxy,
};

const PKI: &str = "{}";

fn malformed(what: &str) -> String {
    format!("TypeError: malformed {what}")
}

/// A JSON scalar of the recorder: `None`, `bool`, a 64-bit `int`, a `float` or a `str`.
#[derive(Clone, Debug, PartialEq)]
enum Scalar {
    None,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

impl Scalar {
    fn of(value: &Value) -> Option<Scalar> {
        Some(match value {
            Value::Null => Scalar::None,
            Value::Bool(b) => Scalar::Bool(*b),
            Value::String(s) => Scalar::Str(s.clone()),
            Value::Number(n) if n.is_f64() => Scalar::Float(n.as_f64()?),
            Value::Number(n) => Scalar::Int(n.as_i64()?),
            Value::Object(m) if m.len() == 1 && m.contains_key("$float") => {
                Scalar::Float(match m["$float"].as_str()? {
                    "nan" | "NaN" => f64::NAN,
                    "inf" | "Infinity" => f64::INFINITY,
                    "-inf" | "-Infinity" => f64::NEG_INFINITY,
                    other => other.parse().ok()?,
                })
            }
            _ => return None,
        })
    }

    /// `bool(x)`.
    fn truthy(&self) -> bool {
        match self {
            Scalar::None => false,
            Scalar::Bool(b) => *b,
            Scalar::Int(i) => *i != 0,
            Scalar::Float(f) => *f != 0.0,
            Scalar::Str(s) => !s.is_empty(),
        }
    }

    /// `str(x)`.
    fn str(&self) -> String {
        match self {
            Scalar::None => "None".into(),
            Scalar::Bool(b) => if *b { "True" } else { "False" }.into(),
            Scalar::Int(i) => i.to_string(),
            Scalar::Float(f) => py_value::float_str(*f),
            Scalar::Str(s) => s.clone(),
        }
    }

    /// `int(x)`; `None` for an int past 64 bits.
    fn int(&self) -> Result<Option<i64>, ProxyError> {
        match self {
            Scalar::Bool(b) => Ok(Some(i64::from(*b))),
            Scalar::Int(i) => Ok(Some(*i)),
            Scalar::Float(f) if f.is_nan() => {
                Err(ProxyError::value("cannot convert float NaN to integer"))
            }
            Scalar::Float(f) if f.is_infinite() => Err(ProxyError::new(
                "OverflowError",
                "cannot convert float infinity to integer",
            )),
            Scalar::Float(f) => Ok(i64::try_from(f.trunc() as i128).ok()),
            Scalar::Str(s) => match py_text::parse_int(s) {
                Ok(PyInt::Small(i)) => Ok(Some(i)),
                Ok(PyInt::Big(_)) => Ok(None),
                Err(e) => Err(ProxyError::value(e.int_message(s))),
            },
            Scalar::None => Err(ProxyError::new(
                "TypeError",
                "int() argument must be a string, a bytes-like object or a real number, not 'NoneType'",
            )),
        }
    }

    /// `float(x)`.
    fn float(&self) -> Result<f64, ProxyError> {
        match self {
            Scalar::Bool(b) => Ok(f64::from(u8::from(*b))),
            Scalar::Int(i) => Ok(*i as f64),
            Scalar::Float(f) => Ok(*f),
            Scalar::Str(s) => py_text::parse_float(s)
                .map_err(|_| ProxyError::value(py_text::NumberError::float_message(s))),
            Scalar::None => Err(ProxyError::new(
                "TypeError",
                "float() argument must be a string or a real number, not 'NoneType'",
            )),
        }
    }
}

/// `types.SimpleNamespace(**attrs)` as `required_provider_proxy` reads it.
struct Attrs(Map<String, Value>);

impl Attrs {
    fn of(attrs: &Value) -> Result<Option<Attrs>, String> {
        match attrs {
            Value::Null => Ok(None),
            Value::Object(map)
                if map.iter().all(|(k, v)| {
                    !k.is_empty()
                        && !k.starts_with(|c: char| c.is_ascii_digit())
                        && k.chars().all(|c| c == '_' || c.is_alphanumeric())
                        && Scalar::of(v).is_some()
                }) =>
            {
                Ok(Some(Attrs(map.clone())))
            }
            _ => Err(malformed("settings")),
        }
    }

    fn get(&self, name: &str) -> Option<Scalar> {
        self.0.get(name).and_then(Scalar::of)
    }

    /// `str(getattr(src, name, default) or default)`.
    fn text_or(&self, name: &str, default: &str) -> String {
        match self.get(name) {
            Some(v) if v.truthy() => v.str(),
            _ => default.to_string(),
        }
    }

    fn timeout(&self, name: &str, default: f64) -> Result<TimeoutArg, ProxyError> {
        let value = match self.get(name) {
            None => default,
            Some(v) => v.float()?,
        };
        Ok(TimeoutArg::Number(value))
    }

    fn credential(&self, name: &str) -> Option<String> {
        match self.get(name) {
            None => Some(String::new()),
            Some(Scalar::Str(s)) => Some(s),
            Some(_) => None,
        }
    }
}

impl ProviderSettings for Attrs {
    fn provider_proxy_required(&self) -> bool {
        self.get("provider_proxy_required")
            .is_some_and(|v| v.truthy())
    }

    /// `ProxyConfig.from_settings(src)`: each attribute converted in the original's order.
    fn proxy_config(&self) -> Result<ProxyConfig, ProxyError> {
        let enabled = self.get("proxy_enabled").is_some_and(|v| v.truthy());
        let host = self.text_or("proxy_host", DEFAULT_PROXY_HOST);
        let port = match self.get("proxy_port") {
            None => Some(DEFAULT_PROXY_PORT),
            Some(v) => v.int()?,
        };
        let proxy_type = self.text_or("proxy_type", DEFAULT_PROXY_TYPE);
        let connect_timeout = self.timeout("proxy_connect_timeout", DEFAULT_CONNECT_TIMEOUT)?;
        let read_timeout = self.timeout("proxy_read_timeout", DEFAULT_READ_TIMEOUT)?;
        let write_timeout = self.timeout("proxy_write_timeout", DEFAULT_WRITE_TIMEOUT)?;
        let healthcheck_url = self.text_or("proxy_healthcheck_url", DEFAULT_HEALTHCHECK_URL);
        ProxyConfig::new(ProxyFields {
            enabled: Some(enabled),
            host: Ok(host),
            port,
            proxy_type: Ok(proxy_type),
            connect_timeout,
            read_timeout,
            write_timeout,
            healthcheck_url: Some(healthcheck_url),
            username: self.credential("proxy_username"),
            password: self.credential("proxy_password"),
        })
    }
}

fn config_fields(c: &ProxyConfig) -> Value {
    json!({
        "enabled": c.enabled, "host": c.host, "port": c.port, "proxy_type": c.proxy_type,
        "connect_timeout": c.connect_timeout, "read_timeout": c.read_timeout,
        "write_timeout": c.write_timeout, "healthcheck_url": c.healthcheck_url,
        "username": c.username, "password": c.password,
    })
}

fn undefined(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|m| m.contains_key("$undefined"))
}

pub fn required_proxy(attrs: &Value) -> Result<Value, String> {
    let attrs = Attrs::of(attrs)?;
    let proxy = required_provider_proxy(attrs.as_ref()).map_err(|e| e.to_text())?;
    Ok(proxy.as_ref().map_or(Value::Null, config_fields))
}

/// A transport the harness passes for an injected one; never called.
struct Given;

impl Transport for Given {
    fn handle(
        &self,
        _: proxy_rs::port::api::Request,
    ) -> proxy_rs::port::api::BoxFuture<'_, Result<proxy_rs::port::api::Response, ProxyError>> {
        Box::pin(async { Err(ProxyError::new("RuntimeError", "not a transport")) })
    }
}

pub fn http_options(
    attrs: &Value,
    transport: Option<&Value>,
    trust_env: Option<&Value>,
) -> Result<Value, String> {
    let attrs = Attrs::of(attrs)?;
    let trust_env = match trust_env {
        Some(v) if !undefined(v) && !v.is_null() => v.clone(),
        _ => Value::Bool(true),
    };
    let transport = transport
        .filter(|v| !undefined(v))
        .cloned()
        .unwrap_or(Value::Null);
    let given = !transport.is_null();
    let injected: Option<Arc<dyn Transport>> = given.then(|| Arc::new(Given) as Arc<dyn Transport>);
    let options = provider_http_options(
        attrs.as_ref(),
        injected,
        py_value::bridge::truthy(&trust_env),
    )
    .map_err(|e| e.to_text())?;
    Ok(match options {
        ProviderHttpOptions::Transport { .. } => {
            json!({"transport": transport, "trust_env": trust_env})
        }
        ProviderHttpOptions::Direct { .. } => json!({"trust_env": trust_env}),
        ProviderHttpOptions::Proxy { url, auth } => json!({
            "proxy": {
                "url": url.to_string(),
                "auth": auth.map(|(u, p)| vec![u, p]),
                "headers": [],
            },
            "trust_env": false,
        }),
    })
}

static FOLDERS: AtomicUsize = AtomicUsize::new(0);

/// The twin's folder: the PEM files of tests/fixtures/pki.json, `cadir/` with the CA under a
/// `c_rehash` name, and an empty `emptydir/`.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Result<Folder, String> {
        let pki: Map<String, Value> =
            serde_json::from_str(PKI).map_err(|e| format!("RuntimeError: {e}"))?;
        let n = FOLDERS.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("http-client-harness-{}-{n}", std::process::id()));
        let io = |e: std::io::Error| format!("OSError: {e}");
        std::fs::create_dir_all(dir.join("cadir")).map_err(io)?;
        std::fs::create_dir_all(dir.join("emptydir")).map_err(io)?;
        for name in [
            "ca.pem",
            "junk.pem",
            "client.pem",
            "client-cert.pem",
            "client-key.pem",
        ] {
            let text = pki.get(name).and_then(Value::as_str).unwrap_or_default();
            std::fs::write(dir.join(name), text).map_err(io)?;
        }
        let ca = pki
            .get("ca.pem")
            .and_then(Value::as_str)
            .unwrap_or_default();
        std::fs::write(dir.join("cadir").join("0a1b2c3d.0"), ca).map_err(io)?;
        Ok(Folder(dir))
    }

    fn path(&self, name: &str) -> PathBuf {
        if name.is_empty() {
            PathBuf::new()
        } else {
            self.0.join(name)
        }
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn name_ok(value: &Value, empty: bool) -> Option<&str> {
    let name = value.as_str()?;
    let ok =
        !name.contains(['/', '\\']) && name != "." && name != ".." && (empty || !name.is_empty());
    ok.then_some(name)
}

fn observe(ctx: &SslContext, same: bool) -> Value {
    let ca = match &ctx.roots {
        Roots::Certifi => json!("certifi"),
        Roots::File(n) => json!(n),
        Roots::Directory(_) | Roots::Nothing => json!(0),
    };
    json!({
        "same": same,
        "verify_mode": ctx.verify_mode as i64,
        "check_hostname": ctx.check_hostname,
        "ca": ca,
    })
}

pub fn ssl_context(spec: &Value) -> Result<Value, String> {
    let Value::Object(spec) = spec else {
        return Err(malformed("spec"));
    };
    if !spec
        .keys()
        .all(|k| ["verify", "cert", "trust_env", "env"].contains(&k.as_str()))
    {
        return Err(malformed("spec"));
    }
    let verify = spec.get("verify").cloned().unwrap_or(Value::Bool(true));
    let cert = spec.get("cert").cloned().unwrap_or(Value::Null);
    let trust_env = spec.get("trust_env").cloned().unwrap_or(Value::Bool(true));
    let env = spec.get("env").cloned().unwrap_or_else(|| json!({}));
    let path_arg = verify
        .as_object()
        .filter(|m| m.len() == 1)
        .and_then(|m| m.get("path"))
        .and_then(|p| name_ok(p, false));
    if !(verify.is_boolean() || verify == "ctx" || path_arg.is_some()) {
        return Err(malformed("verify"));
    }
    let parts: Option<Vec<&str>> = match &cert {
        Value::Null => Some(Vec::new()),
        Value::String(s) if s.is_empty() => Some(Vec::new()),
        Value::String(_) => name_ok(&cert, false).map(|n| vec![n]),
        Value::Array(items) if (1..=3).contains(&items.len()) => {
            items.iter().map(|p| name_ok(p, false)).collect()
        }
        _ => None,
    };
    let Some(parts) = parts else {
        return Err(malformed("cert"));
    };
    let Some(trust_env) = trust_env.as_bool() else {
        return Err(malformed("env"));
    };
    let env_names = env.as_object().and_then(|m| {
        m.iter()
            .map(|(k, v)| {
                let known = k == "SSL_CERT_FILE" || k == "SSL_CERT_DIR";
                known
                    .then(|| name_ok(v, true).map(|n| (k.clone(), n.to_string())))
                    .flatten()
            })
            .collect::<Option<Vec<_>>>()
    });
    let Some(env_names) = env_names else {
        return Err(malformed("env"));
    };
    let folder = Folder::new()?;
    let vars: Vec<(String, String)> = env_names
        .iter()
        .map(|(k, n)| (k.clone(), folder.path(n).to_string_lossy().into_owned()))
        .collect();
    let env =
        Arc::new(move |name: &str| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()));
    let same = verify == "ctx";
    let arg = if same {
        let pem = std::fs::read(folder.path("ca.pem")).map_err(|e| format!("OSError: {e}"))?;
        VerifyArg::Context(SslContext::from_pem(&pem).map_err(|e| e.to_string())?)
    } else if let Some(name) = path_arg {
        VerifyArg::Path(folder.path(name))
    } else {
        VerifyArg::Bool(verify == true)
    };
    let cert = match parts.as_slice() {
        [] => None,
        [certfile, rest @ ..] => Some(CertArg {
            certfile: folder.path(certfile),
            keyfile: rest.first().map(|k| folder.path(k)),
            password: rest.get(1).map(|p| p.to_string()),
        }),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))?;
    let ctx = runtime
        .block_on(prepare_ssl_context_with(arg, cert, trust_env, env))
        .map_err(|e| e.to_string())?;
    Ok(observe(&ctx, same))
}
