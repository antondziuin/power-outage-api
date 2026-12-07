//! The typed Rust API of the port of `app/http_client.py` (GLOSSARY names): the provider egress
//! policy (`required_provider_proxy`, `provider_http_options`) and the TLS context of the
//! provider clients (`prepare_ssl_context`). Depend with
//! `http-client-rs = { path = "../http-client-rs", features = ["port-only"] }`.

use std::sync::{Arc, OnceLock, RwLock};

use config_rs::port::api::Settings;
use proxy_hub_rs::{ProxyHubClient, ProxyHubFallbackTransport, ProxyHubMode};
use proxy_rs::port::api::{
    DirectTransport, HttpProxyTransport, ProxyConfig, ProxyEndpoint, ProxyError, Transport, Url,
    Verify,
};
pub use py_ssl::{CertArg, Env, Roots, SslContext, VerifyArg, VerifyMode};
use py_value::PyError;

static ACTIVE_PROXYHUB: OnceLock<RwLock<Option<Arc<ProxyHubClient>>>> = OnceLock::new();

fn proxyhub_slot() -> &'static RwLock<Option<Arc<ProxyHubClient>>> {
    ACTIVE_PROXYHUB.get_or_init(|| RwLock::new(None))
}

/// Registers (or clears) the process-wide `ProxyHubClient` used by provider transports.
pub fn set_active_proxyhub(client: Option<Arc<ProxyHubClient>>) {
    let mut guard = proxyhub_slot().write().unwrap_or_else(|e| e.into_inner());
    *guard = client;
}

/// Returns the active process-wide `ProxyHubClient`, if configured.
pub fn get_active_proxyhub() -> Option<Arc<ProxyHubClient>> {
    proxyhub_slot()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// The `ValueError` of `required_provider_proxy`.
pub const PROXY_REQUIRED_ERROR: &str =
    "POWER_PROVIDER_PROXY_REQUIRED потребує ввімкненого HTTP-проксі";

/// What `required_provider_proxy` reads of its `settings` argument.
pub trait ProviderSettings {
    /// `getattr(settings, "provider_proxy_required", False)`, as a truth value.
    fn provider_proxy_required(&self) -> bool;
    /// `ProxyConfig.from_settings(settings)`.
    fn proxy_config(&self) -> Result<ProxyConfig, ProxyError>;
}

impl ProviderSettings for Settings {
    fn provider_proxy_required(&self) -> bool {
        self.provider_proxy_required
    }

    fn proxy_config(&self) -> Result<ProxyConfig, ProxyError> {
        ProxyConfig::from_settings(self)
    }
}

/// `required_provider_proxy(settings)`: the configured HTTP proxy when provider egress must go
/// through it, `None` when it need not.
pub fn required_provider_proxy<S: ProviderSettings + ?Sized>(
    settings: Option<&S>,
) -> Result<Option<ProxyConfig>, ProxyError> {
    let Some(settings) = settings.filter(|s| s.provider_proxy_required()) else {
        return Ok(None);
    };
    let proxy = settings.proxy_config()?;
    if !proxy.enabled || proxy.proxy_type != "http" {
        return Err(ProxyError::value(PROXY_REQUIRED_ERROR));
    }
    Ok(Some(proxy))
}

/// The keyword arguments `provider_http_options` gives `httpx.AsyncClient`.
#[derive(Clone)]
pub enum ProviderHttpOptions {
    /// `{"transport": transport, "trust_env": trust_env}`: an injected transport is kept.
    Transport {
        transport: Arc<dyn Transport>,
        trust_env: bool,
    },
    /// `{"trust_env": trust_env}`: straight to the provider.
    Direct { trust_env: bool },
    /// `{"proxy": httpx.Proxy(url, auth=auth), "trust_env": False}`: through the mandatory
    /// HTTP proxy.
    Proxy {
        url: Url,
        auth: Option<(String, String)>,
    },
}

impl ProviderHttpOptions {
    /// The transport `httpx.AsyncClient(**options, verify=verify)` sends through: the injected
    /// one, a direct `AsyncHTTPTransport`, or httpx's HTTP proxy transport (forward requests for
    /// `http://`, a CONNECT tunnel for `https://`). The proxies of the environment that
    /// `trust_env=True` lets httpx read are not applied.
    pub fn transport(&self, verify: Verify) -> Result<Arc<dyn Transport>, ProxyError> {
        let hub = get_active_proxyhub().filter(|h| h.is_active());
        Ok(match self {
            ProviderHttpOptions::Transport { transport, .. } => transport.clone(),
            ProviderHttpOptions::Direct { .. } => {
                if let Some(hub) = hub.filter(|h| h.mode() == ProxyHubMode::Primary) {
                    Arc::new(ProxyHubFallbackTransport::new(
                        None,
                        hub,
                        verify,
                        "provider-http",
                    ))
                } else {
                    Arc::new(DirectTransport::new(verify))
                }
            }
            ProviderHttpOptions::Proxy { url, auth } => {
                // The port of a validated `ProxyConfig`: 1..=65535.
                let port = u16::try_from(url.port_or_default().unwrap_or(80)).unwrap_or(0);
                let mut endpoint = ProxyEndpoint::new(&url.host, port);
                (endpoint.username, endpoint.password) = auth.clone().unwrap_or_default();
                endpoint.verify = verify.clone();
                let primary: Arc<dyn Transport> = Arc::new(HttpProxyTransport::plain(endpoint)?);
                if let Some(hub) = hub {
                    Arc::new(ProxyHubFallbackTransport::new(
                        Some(primary),
                        hub,
                        verify,
                        "provider-http",
                    ))
                } else {
                    primary
                }
            }
        })
    }
}

/// `provider_http_options(settings, transport=..., trust_env=...)`: the required provider route,
/// an explicit transport kept as it is.
pub fn provider_http_options<S: ProviderSettings + ?Sized>(
    settings: Option<&S>,
    transport: Option<Arc<dyn Transport>>,
    trust_env: bool,
) -> Result<ProviderHttpOptions, ProxyError> {
    if let Some(transport) = transport {
        return Ok(ProviderHttpOptions::Transport {
            transport,
            trust_env,
        });
    }
    let Some(proxy) = required_provider_proxy(settings)? else {
        return Ok(ProviderHttpOptions::Direct { trust_env });
    };
    let url = Url::parse(&proxy.http_url())?;
    let auth = proxy.has_auth().then_some((proxy.username, proxy.password));
    Ok(ProviderHttpOptions::Proxy { url, auth })
}

/// `prepare_ssl_context(verify=..., cert=..., trust_env=...)`: a prepared context without
/// `cert` is returned as it is; anything else is built off the async runtime (certificate
/// files are read in a blocking task). The environment is the process's.
pub async fn prepare_ssl_context(
    verify: VerifyArg,
    cert: Option<CertArg>,
    trust_env: bool,
) -> Result<SslContext, PyError> {
    prepare_ssl_context_with(verify, cert, trust_env, py_ssl::process_env()).await
}

/// [`prepare_ssl_context`] with the environment read through `env`.
pub async fn prepare_ssl_context_with(
    verify: VerifyArg,
    cert: Option<CertArg>,
    trust_env: bool,
    env: Env,
) -> Result<SslContext, PyError> {
    prepare_ssl_context_on(&Default::default(), verify, cert, trust_env, env).await
}

/// [`prepare_ssl_context_with`] with the certificate files read on `pool` (`spawn_blocking`
/// by default; rust/app's core mode passes its tracked pool, routes plan 3.8).
pub async fn prepare_ssl_context_on(
    pool: &blocking_pool::BlockingPool,
    verify: VerifyArg,
    cert: Option<CertArg>,
    trust_env: bool,
    env: Env,
) -> Result<SslContext, PyError> {
    if let (VerifyArg::Context(ctx), None) = (&verify, &cert) {
        return Ok(ctx.clone());
    }
    pool.run(move || py_ssl::create_ssl_context(verify, cert.as_ref(), trust_env, &*env))
        .await
        .map_err(|e| PyError::new("RuntimeError", e.to_string()))?
}

/// An [`SslContext`] as proxy-rs's `verify` argument.
pub fn verify_of(ctx: &SslContext) -> Verify {
    match (&ctx.roots, ctx.client_cert) {
        (Roots::Certifi, false) => Verify::Default,
        (Roots::Nothing, false) => Verify::Insecure,
        _ => Verify::Config(ctx.client_config()),
    }
}
