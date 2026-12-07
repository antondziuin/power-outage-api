//! `normalize_proxy_type` and `ProxyConfig` (`proxy.py:173-377`).

use std::fmt;

use base64::Engine;
use config_rs::port::api::Settings;
use indexmap::IndexMap;
use py_value::PyValue;

use super::error::ProxyError;

pub const DEFAULT_PROXY_HOST: &str = "192.168.0.2";
pub const DEFAULT_PROXY_PORT: i64 = 1086;
pub const DEFAULT_PROXY_TYPE: &str = "socks5h";
pub const DEFAULT_CONNECT_TIMEOUT: f64 = 15.0;
pub const DEFAULT_READ_TIMEOUT: f64 = 60.0;
pub const DEFAULT_WRITE_TIMEOUT: f64 = 60.0;
pub const DEFAULT_HEALTHCHECK_URL: &str = "https://api.ipify.org";
/// Pause between retries while the phone's mobile network is down (502 / 0x04).
pub const PROXY_RETRY_DELAY: f64 = 2.0;
pub const PROXY_RETRIES: i64 = 2;

/// `normalize_proxy_type(value)` of a `str` (`(value or "")` is the caller's).
pub fn normalize_proxy_type(value: &str) -> Result<String, ProxyError> {
    let raw = py_case::lower(py_text::strip(value));
    Ok(match raw.as_str() {
        "socks5" => "socks5h".into(),
        "socks4a" => "socks4".into(),
        "https" => "http".into(),
        "socks5h" | "socks4" | "http" | "auto" => raw,
        _ => {
            return Err(ProxyError::value(
                "PROXY_TYPE має бути socks5h, socks4, http або auto",
            ));
        }
    })
}

/// A timeout argument of `ProxyConfig` as `__post_init__` sees it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TimeoutArg {
    /// An `int` or `float` (not a `bool`), as a float.
    Number(f64),
    /// An `int` too large for a float (`math.isfinite` raises `OverflowError`).
    TooLarge,
    /// Anything else.
    Other,
}

/// The arguments of `ProxyConfig(...)` before `__post_init__`. A field that is not of the
/// type the check expects is `None` / `Err(type name)`: the original raises where it checks it.
#[derive(Clone, PartialEq)]
pub struct ProxyFields {
    /// `None`: not a `bool`.
    pub enabled: Option<bool>,
    /// `(host or "")`; `Err(type name)`: a truthy non-`str` (`AttributeError` at `.strip()`).
    pub host: Result<String, String>,
    /// `None`: not an `int` in 1..=65535 range terms (a `bool`, a float, or out of `i64`).
    pub port: Option<i64>,
    /// `(proxy_type or "")`; `Err(type name)` as for `host`.
    pub proxy_type: Result<String, String>,
    pub connect_timeout: TimeoutArg,
    pub read_timeout: TimeoutArg,
    pub write_timeout: TimeoutArg,
    /// `None`: not a `str`.
    pub healthcheck_url: Option<String>,
    /// `None`: not a `str`.
    pub username: Option<String>,
    pub password: Option<String>,
}

fn redact_opt(value: &Option<String>) -> Option<&'static str> {
    value
        .as_deref()
        .map(|s| if s.is_empty() { "" } else { "[redacted]" })
}

fn redact_str(value: &str) -> &'static str {
    if value.is_empty() { "" } else { "[redacted]" }
}

impl fmt::Debug for ProxyFields {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyFields")
            .field("enabled", &self.enabled)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("proxy_type", &self.proxy_type)
            .field("connect_timeout", &self.connect_timeout)
            .field("read_timeout", &self.read_timeout)
            .field("write_timeout", &self.write_timeout)
            .field("healthcheck_url", &self.healthcheck_url)
            .field("username", &redact_opt(&self.username))
            .field("password", &redact_opt(&self.password))
            .finish()
    }
}

impl Default for ProxyFields {
    /// The dataclass defaults.
    fn default() -> Self {
        ProxyFields {
            enabled: Some(true),
            host: Ok(DEFAULT_PROXY_HOST.into()),
            port: Some(DEFAULT_PROXY_PORT),
            proxy_type: Ok(DEFAULT_PROXY_TYPE.into()),
            connect_timeout: TimeoutArg::Number(DEFAULT_CONNECT_TIMEOUT),
            read_timeout: TimeoutArg::Number(DEFAULT_READ_TIMEOUT),
            write_timeout: TimeoutArg::Number(DEFAULT_WRITE_TIMEOUT),
            healthcheck_url: Some(DEFAULT_HEALTHCHECK_URL.into()),
            username: Some(String::new()),
            password: Some(String::new()),
        }
    }
}

/// `httpx.Timeout` / `timeout_extensions()`: connect, read, write, pool (seconds).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Timeouts {
    pub connect: Option<f64>,
    pub read: Option<f64>,
    pub write: Option<f64>,
    pub pool: Option<f64>,
}

/// `ProxyConfig`: a validated, frozen proxy endpoint (GLOSSARY: proxy config).
#[derive(Clone, PartialEq)]
pub struct ProxyConfig {
    pub enabled: bool,
    pub host: String,
    pub port: i64,
    pub proxy_type: String,
    pub connect_timeout: f64,
    pub read_timeout: f64,
    pub write_timeout: f64,
    pub healthcheck_url: String,
    pub username: String,
    pub password: String,
}

impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("enabled", &self.enabled)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("proxy_type", &self.proxy_type)
            .field("connect_timeout", &self.connect_timeout)
            .field("read_timeout", &self.read_timeout)
            .field("write_timeout", &self.write_timeout)
            .field("healthcheck_url", &self.healthcheck_url)
            .field("username", &redact_str(&self.username))
            .field("password", &redact_str(&self.password))
            .finish()
    }
}

fn invalid(message: &str) -> ProxyError {
    ProxyError::value(message)
}

fn no_strip(type_name: &str) -> ProxyError {
    ProxyError::new(
        "AttributeError",
        format!("'{type_name}' object has no attribute 'strip'"),
    )
}

impl Default for ProxyConfig {
    fn default() -> Self {
        // INFALLIBLE: the dataclass defaults pass every check.
        ProxyConfig::new(ProxyFields::default()).expect("defaults are valid")
    }
}

impl ProxyConfig {
    /// `ProxyConfig(...)` with `__post_init__`'s checks and normalisation, in its order.
    pub fn new(f: ProxyFields) -> Result<ProxyConfig, ProxyError> {
        let enabled = f
            .enabled
            .ok_or_else(|| invalid("PROXY_ENABLED має бути true або false"))?;
        let host = f.host.map_err(|t| no_strip(&t))?;
        let mut host = py_text::strip(&host);
        if host.starts_with('[') && host.ends_with(']') {
            host = &host[1..host.len() - 1];
        }
        let host = host.to_string();
        if enabled && host.is_empty() {
            return Err(invalid("PROXY_HOST не може бути порожнім"));
        }
        if !host.is_empty()
            && host.chars().any(|c| {
                py_text::is_space(c)
                    || matches!(c, '/' | '\\' | '@' | '\0' | ',' | ';' | '?' | '#')
            })
        {
            return Err(invalid(
                "PROXY_HOST має бути ім'ям хоста або IP-адресою без URL",
            ));
        }
        let port = f
            .port
            .filter(|p| (1..=65535).contains(p))
            .ok_or_else(|| invalid("PROXY_PORT має бути від 1 до 65535"))?;
        let proxy_type = normalize_proxy_type(&f.proxy_type.map_err(|t| no_strip(&t))?)?;
        for credential in [&f.username, &f.password] {
            let Some(text) = credential
                .as_deref()
                .filter(|t| !t.chars().any(|c| (c as u32) < 32 || c == '\x7f'))
            else {
                return Err(invalid(
                    "Параметри авторизації проксі мають бути рядками без керівних символів",
                ));
            };
            if text.len() > 255 {
                return Err(invalid(
                    "Параметри авторизації проксі мають бути не довші 255 байтів",
                ));
            }
        }
        let (username, password) = (
            f.username.unwrap_or_default(),
            f.password.unwrap_or_default(),
        );
        if !password.is_empty() && username.is_empty() {
            return Err(invalid("Пароль проксі потребує імені користувача"));
        }
        if proxy_type == "http" && username.contains(':') {
            return Err(invalid(
                "Ім'я користувача HTTP Basic не може містити двокрапку",
            ));
        }
        if proxy_type == "socks4" && !password.is_empty() {
            return Err(invalid("SOCKS4 підтримує лише USERID, без пароля"));
        }
        if !username.is_empty()
            && password.is_empty()
            && matches!(proxy_type.as_str(), "socks5h" | "auto")
        {
            return Err(invalid(
                "Авторизація SOCKS5 потребує імені користувача та пароля",
            ));
        }
        let mut timeouts = [0.0; 3];
        let args = [f.connect_timeout, f.read_timeout, f.write_timeout];
        for (i, name) in ["connect_timeout", "read_timeout", "write_timeout"]
            .into_iter()
            .enumerate()
        {
            timeouts[i] = match args[i] {
                TimeoutArg::TooLarge => {
                    return Err(ProxyError::new(
                        "OverflowError",
                        "int too large to convert to float",
                    ));
                }
                TimeoutArg::Number(v) if v.is_finite() && v > 0.0 => v,
                _ => {
                    return Err(invalid(&format!(
                        "{name} має бути додатним скінченним числом"
                    )));
                }
            };
        }
        let healthcheck_url = f
            .healthcheck_url
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
            .ok_or_else(|| {
                invalid("PROXY_HEALTHCHECK_URL має починатися з http:// або https://")
            })?;
        Ok(ProxyConfig {
            enabled,
            host,
            port,
            proxy_type,
            connect_timeout: timeouts[0],
            read_timeout: timeouts[1],
            write_timeout: timeouts[2],
            healthcheck_url,
            username,
            password,
        })
    }

    /// `ProxyConfig.from_settings(settings)` of the service settings.
    pub fn from_settings(s: &Settings) -> Result<ProxyConfig, ProxyError> {
        let or_default =
            |text: &str, default: &str| if text.is_empty() { default } else { text }.to_string();
        ProxyConfig::new(ProxyFields {
            enabled: Some(s.proxy_enabled),
            host: Ok(or_default(&s.proxy_host, DEFAULT_PROXY_HOST)),
            port: Some(s.proxy_port),
            proxy_type: Ok(or_default(&s.proxy_type, DEFAULT_PROXY_TYPE)),
            connect_timeout: TimeoutArg::Number(s.proxy_connect_timeout),
            read_timeout: TimeoutArg::Number(s.proxy_read_timeout),
            write_timeout: TimeoutArg::Number(s.proxy_write_timeout),
            healthcheck_url: Some(or_default(
                &s.proxy_healthcheck_url,
                DEFAULT_HEALTHCHECK_URL,
            )),
            username: Some(s.proxy_username.clone()),
            password: Some(s.proxy_password.clone()),
        })
    }

    /// `apply_to_settings(settings)`: `dataclasses.replace`, so the settings' own checks run
    /// again (`ValueError` with their text).
    pub fn apply_to_settings(
        &self,
        settings: &Settings,
        project_root: &std::path::Path,
    ) -> Result<Settings, ProxyError> {
        let mut out = settings.clone();
        out.proxy_enabled = self.enabled;
        out.proxy_host = self.host.clone();
        out.proxy_port = self.port;
        out.proxy_type = self.proxy_type.clone();
        out.proxy_connect_timeout = self.connect_timeout;
        out.proxy_read_timeout = self.read_timeout;
        out.proxy_write_timeout = self.write_timeout;
        out.proxy_healthcheck_url = self.healthcheck_url.clone();
        out.proxy_username = self.username.clone();
        out.proxy_password = self.password.clone();
        out.validated(project_root)
            .map_err(|e| ProxyError::value(e.0))
    }

    fn url_host(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }

    pub fn socks5h_url(&self) -> String {
        format!("socks5h://{}:{}", self.url_host(), self.port)
    }

    pub fn socks4_url(&self) -> String {
        format!("socks4://{}:{}", self.url_host(), self.port)
    }

    pub fn http_url(&self) -> String {
        format!("http://{}:{}", self.url_host(), self.port)
    }

    /// `url`: the URL of the configured protocol.
    pub fn url(&self) -> String {
        self.url_of(&self.proxy_type)
    }

    /// The URL of `protocol` as `check_proxy_health` picks it (socks5h for anything else).
    pub fn url_of(&self, protocol: &str) -> String {
        match protocol {
            "http" => self.http_url(),
            "socks4" => self.socks4_url(),
            _ => self.socks5h_url(),
        }
    }

    /// `candidate_protocols()`: socks5h, socks4, http in the order tried on one port.
    pub fn candidate_protocols(&self) -> Vec<&'static str> {
        match self.proxy_type.as_str() {
            "http" => vec!["http"],
            "socks4" => vec!["socks4"],
            "auto" if !self.password.is_empty() => {
                if self.username.contains(':') {
                    vec!["socks5h"]
                } else {
                    vec!["socks5h", "http"]
                }
            }
            "auto" => vec!["socks5h", "socks4", "http"],
            _ if self.username.contains(':') => vec!["socks5h"],
            _ => vec!["socks5h", "http"],
        }
    }

    /// `playwright_url(protocol)`: Chromium's proxy URL (`socks5://`, remote DNS already).
    pub fn playwright_url(&self, protocol: Option<&str>) -> Result<String, ProxyError> {
        let protocol = protocol
            .filter(|p| !p.is_empty())
            .unwrap_or(&self.proxy_type);
        Ok(match normalize_proxy_type(protocol)?.as_str() {
            "http" => self.http_url(),
            "socks4" => self.socks4_url(),
            _ => format!("socks5://{}:{}", self.url_host(), self.port),
        })
    }

    /// `playwright_candidates()`: Chromium cannot authenticate SOCKS proxies.
    pub fn playwright_candidates(&self) -> Vec<(String, String)> {
        self.candidate_protocols()
            .into_iter()
            .filter(|p| !self.has_auth() || *p == "http")
            .filter_map(|p| Some((p.to_string(), self.playwright_url(Some(p)).ok()?)))
            .collect()
    }

    pub fn has_auth(&self) -> bool {
        !self.username.is_empty()
    }

    /// `redact_text(str(value))`: the Basic token, the password and the user name masked.
    pub fn redact_text(&self, text: &str) -> String {
        let mut text = text.to_string();
        if self.has_auth() {
            let pair = format!("{}:{}", self.username, self.password);
            let encoded = base64::engine::general_purpose::STANDARD.encode(pair.as_bytes());
            for secret in [encoded.as_str(), &self.password, &self.username] {
                if !secret.is_empty() {
                    text = text.replace(secret, "[redacted]");
                }
            }
        }
        text
    }

    /// `playwright_proxy(protocol)`: `{"server", "username"?, "password"?}`.
    pub fn playwright_proxy(&self, protocol: &str) -> Result<Vec<(String, String)>, ProxyError> {
        let proto = normalize_proxy_type(protocol)?;
        if self.has_auth() && proto != "http" {
            return Err(ProxyError::value(
                "Chromium не підтримує авторизацію SOCKS-проксі",
            ));
        }
        let mut out = vec![("server".to_string(), self.playwright_url(Some(&proto))?)];
        if self.has_auth() {
            out.push(("username".into(), self.username.clone()));
            out.push(("password".into(), self.password.clone()));
        }
        Ok(out)
    }

    /// `timeout()` / `timeout_extensions()`; pool is the connect timeout.
    pub fn timeout(&self) -> Timeouts {
        Timeouts {
            connect: Some(self.connect_timeout),
            read: Some(self.read_timeout),
            write: Some(self.write_timeout),
            pool: Some(self.connect_timeout),
        }
    }

    /// `public_dict()`.
    pub fn public_dict(&self) -> PyValue {
        let s = |t: &str| PyValue::Str(t.to_string());
        let mut d = IndexMap::new();
        d.insert("enabled".into(), PyValue::Bool(self.enabled));
        d.insert("host".into(), s(&self.host));
        d.insert(
            "port".into(),
            PyValue::Int(py_value::PyInt::Small(self.port)),
        );
        d.insert("proxy_type".into(), s(&self.proxy_type));
        let auth = if self.has_auth() {
            "username_password"
        } else {
            "none"
        };
        d.insert("auth".into(), s(auth));
        d.insert("has_auth".into(), PyValue::Bool(self.has_auth()));
        d.insert("url".into(), s(&self.url()));
        d.insert("socks5h_url".into(), s(&self.socks5h_url()));
        d.insert("socks4_url".into(), s(&self.socks4_url()));
        d.insert("http_url".into(), s(&self.http_url()));
        d.insert(
            "connect_timeout".into(),
            PyValue::Float(self.connect_timeout),
        );
        d.insert("read_timeout".into(), PyValue::Float(self.read_timeout));
        d.insert("write_timeout".into(), PyValue::Float(self.write_timeout));
        d.insert("healthcheck_url".into(), s(&self.healthcheck_url));
        PyValue::Dict(d)
    }

    /// `repr(config)` (the credentials are `repr=False`).
    pub fn repr(&self) -> String {
        let f = py_value::float_str;
        format!(
            "ProxyConfig(enabled={}, host={}, port={}, proxy_type={}, connect_timeout={}, \
             read_timeout={}, write_timeout={}, healthcheck_url={})",
            if self.enabled { "True" } else { "False" },
            py_text::repr(&self.host),
            self.port,
            py_text::repr(&self.proxy_type),
            f(self.connect_timeout),
            f(self.read_timeout),
            f(self.write_timeout),
            py_text::repr(&self.healthcheck_url),
        )
    }
}
