//! `check_proxy_health` (`proxy.py:1297`) and its helpers.

use std::sync::Arc;

use indexmap::IndexMap;
use logs_rs::port::api::{ProviderRequest, RequestError};
use py_value::{PyInt, PyValue};

use super::client::{ClientOptions, ClientResponse, create_proxy_client};
use super::config::ProxyConfig;
use super::error::ProxyError;
use super::http::Transport;
use super::transports::{AutoProxyTransport, Hooks, Verify};
use super::wire::NetworkBackend;

/// Maximum response body size accepted by [`check_proxy_health`] (256 KiB).
pub const HEALTHCHECK_MAX_RESPONSE_BYTES: usize = 256 * 1024;

/// `_healthcheck_request_url(url)`: api.ipify.org without a query asks for JSON.
pub fn healthcheck_request_url(url: &str) -> Result<String, ProxyError> {
    let parts = py_net::urlsplit::urlsplit(url).map_err(|e| ProxyError::value(e.message))?;
    if parts.hostname().as_deref() == Some("api.ipify.org") && parts.query.is_empty() {
        let path = if parts.path.is_empty() {
            "/"
        } else {
            &parts.path
        };
        return Ok(urlunsplit(
            &parts.scheme,
            &parts.netloc,
            path,
            "format=json",
        ));
    }
    Ok(url.to_string())
}

/// `urlunsplit((scheme, netloc, path, query, ""))` (CPython 3.13).
fn urlunsplit(scheme: &str, netloc: &str, path: &str, query: &str) -> String {
    let mut url = path.to_string();
    if !netloc.is_empty() {
        if !url.is_empty() && !url.starts_with('/') {
            url.insert(0, '/');
        }
        url = format!("//{netloc}{url}");
    } else if url.starts_with("//") {
        url = format!("//{url}");
    }
    if !scheme.is_empty() {
        url = format!("{scheme}:{url}");
    }
    format!("{url}?{query}")
}

/// `_extract_ip(response)`: the address of a plain-text or `{"ip": ...}` answer.
pub fn extract_ip(headers: &py_httpx::Headers, content: &[u8]) -> Result<String, ProxyError> {
    let text = py_httpx::text(headers, content);
    let text = py_text::strip(&text);
    let mut candidate = text.to_string();
    if text.starts_with('{') {
        match &py_httpx::json(content) {
            Ok(PyValue::Dict(d)) => {
                if let Some(PyValue::Str(ip)) = d.get("ip") {
                    candidate = py_text::strip(ip).to_string();
                }
            }
            Ok(_) => {}
            Err(e) if py_httpx::is_value_error(e.class) => {}
            Err(e) => return Err(ProxyError::new(e.class, e.message.clone())),
        }
    }
    py_net::ipaddress::ip_address(&candidate)
        .map(|ip| ip.to_string())
        .map_err(|_| ProxyError::value("Сервіс перевірки IP повернув некоректну адресу"))
}

/// What `check_proxy_health` returns.
#[derive(Clone, Debug, PartialEq)]
pub struct HealthResult {
    pub ok: bool,
    pub enabled: bool,
    pub host: String,
    pub port: i64,
    pub proxy_type: String,
    pub protocol: String,
    pub proxy_url: String,
    pub external_ip: Option<String>,
    pub latency_ms: f64,
    pub checked_at: String,
    pub error: Option<String>,
    pub error_code: Option<String>,
}

impl HealthResult {
    /// The original's dict.
    pub fn to_py(&self) -> PyValue {
        let s = |t: &str| PyValue::Str(t.to_string());
        let opt = |t: &Option<String>| t.as_deref().map_or(PyValue::Null, s);
        let mut d = IndexMap::new();
        d.insert("ok".into(), PyValue::Bool(self.ok));
        d.insert("enabled".into(), PyValue::Bool(self.enabled));
        d.insert("host".into(), s(&self.host));
        d.insert("port".into(), PyValue::Int(PyInt::Small(self.port)));
        d.insert("proxy_type".into(), s(&self.proxy_type));
        d.insert("protocol".into(), s(&self.protocol));
        d.insert("proxy_url".into(), s(&self.proxy_url));
        d.insert("external_ip".into(), opt(&self.external_ip));
        d.insert("ip".into(), opt(&self.external_ip));
        d.insert("latency_ms".into(), PyValue::Float(self.latency_ms));
        d.insert("response_time_ms".into(), PyValue::Float(self.latency_ms));
        d.insert("checked_at".into(), s(&self.checked_at));
        d.insert("error".into(), opt(&self.error));
        d.insert("error_code".into(), opt(&self.error_code));
        PyValue::Dict(d)
    }
}

/// The options of `check_proxy_health`.
#[derive(Clone)]
pub struct HealthOptions {
    pub url: Option<String>,
    pub transport: Option<Arc<dyn Transport>>,
    pub retries: i64,
    pub retry_delay: Option<f64>,
    pub verify: Verify,
    /// The `network_backend` of the `AutoProxyTransport` made when no transport is given
    /// (default: TCP).
    pub network_backend: Option<Arc<dyn NetworkBackend>>,
}

impl Default for HealthOptions {
    fn default() -> Self {
        HealthOptions {
            url: None,
            transport: None,
            retries: 1,
            retry_delay: None,
            verify: Verify::Default,
            network_backend: None,
        }
    }
}

/// `round(x, 1)`.
fn round1(x: f64) -> f64 {
    (x * 10.0).round_ties_even() / 10.0
}

/// `check_proxy_health(config, url=..., transport=..., retries=..., retry_delay=...)`: GET the
/// health-check URL through the proxy, the external IP and the latency.
pub async fn check_proxy_health(
    config: &ProxyConfig,
    options: HealthOptions,
    hooks: &Hooks,
) -> Result<HealthResult, ProxyError> {
    let url = options
        .url
        .as_deref()
        .filter(|u| !u.is_empty())
        .unwrap_or(&config.healthcheck_url);
    let target_url = healthcheck_request_url(url)?;
    let started = (hooks.perf_counter)();
    let transport: Arc<dyn Transport> = match options.transport {
        Some(t) => t,
        None => Arc::new(AutoProxyTransport::with_backend(
            config.clone(),
            options.verify,
            options.retries,
            options.retry_delay,
            options.network_backend,
            hooks.clone(),
        )?),
    };
    let headers = vec![
        (
            "Accept".to_string(),
            "application/json, text/plain;q=0.9, */*;q=0.8".to_string(),
        ),
        ("User-Agent".to_string(), "dtek-data-api/2.0".to_string()),
    ];
    let client = create_proxy_client(
        config,
        ClientOptions {
            headers: Some(headers),
            follow_redirects: true,
            transport: Some(transport.clone()),
            ..ClientOptions::default()
        },
    )?
    .with_max_response_bytes(HEALTHCHECK_MAX_RESPONSE_BYTES);
    let outcome = async {
        let response: ClientResponse = client.get(&target_url).await?;
        response.raise_for_status()?;
        extract_ip(&response.py_headers(), &response.content)
    }
    .await;
    transport.close();
    let latency_ms = round1(((hooks.perf_counter)() - started) * 1000.0);
    let default = match config.proxy_type.as_str() {
        "http" => "http",
        "socks4" => "socks4",
        _ => "socks5h",
    };
    let protocol = transport
        .last_protocol()
        .unwrap_or_else(|| default.to_string());
    let proxy_url = config.url_of(&protocol);
    let proxy_server = format!("{}:{}", config.host, config.port);
    let mut result = HealthResult {
        ok: true,
        enabled: config.enabled,
        host: config.host.clone(),
        port: config.port,
        proxy_type: config.proxy_type.clone(),
        protocol: protocol.clone(),
        proxy_url: proxy_url.clone(),
        external_ip: None,
        latency_ms,
        checked_at: db_rs::port::api::iso((hooks.utcnow)()),
        error: None,
        error_code: None,
    };
    let request = ProviderRequest {
        source_id: "proxy".into(),
        operation: "healthcheck".into(),
        transport: "http".into(),
        channel: "proxy".into(),
        proxy_protocol: Some(protocol),
        proxy_server: Some(proxy_server),
        attempt: Some("1/1".into()),
        duration_ms: Some(latency_ms),
        target: target_url,
        ..ProviderRequest::default()
    };
    match outcome {
        Ok(ip) => {
            (hooks.log)(
                "INFO",
                format!(
                    "Перевірка проксі {proxy_url} успішна: зовнішній мобільний IP {ip}, час відгуку {latency_ms:.1} мс"
                ),
            );
            (hooks.record)(ProviderRequest {
                status: "ok".into(),
                reason: Some(format!("Зовнішній мобільний IP: {ip}")),
                ..request
            });
            result.external_ip = Some(ip);
        }
        Err(exc) => {
            let safe = config.redact_text(&exc.message);
            let code = exc.error_code().unwrap_or_else(|| {
                let code = if exc.is_a("ConnectTimeout") {
                    "CONNECT_TIMEOUT"
                } else if exc.is_a("ReadTimeout") {
                    "READ_TIMEOUT"
                } else if exc.is_a("WriteTimeout") {
                    "WRITE_TIMEOUT"
                } else if exc.is_a("ConnectError") {
                    "CONNECT_ERROR"
                } else {
                    &exc.class
                };
                code.to_string()
            });
            (hooks.log)(
                "WARNING",
                format!(
                    "Перевірка проксі {proxy_url} не вдалася за {latency_ms:.1} мс ({code}): {safe}"
                ),
            );
            (hooks.record)(ProviderRequest {
                status: "error".into(),
                reason: Some("Перевірка зв'язку через проксі не вдалася".into()),
                error: Some(RequestError::Text(safe.clone())),
                error_code: Some(code.clone()),
                ..request
            });
            result.ok = false;
            result.error = Some(safe);
            result.error_code = Some(code);
        }
    }
    Ok(result)
}
