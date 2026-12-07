//! The typed Rust API of the port (GLOSSARY names). Depend with
//! `proxy-rs = { path = "../proxy-rs", features = ["port-only"] }`.

mod client;
mod config;
mod cookies;
mod error;
mod health;
mod http;
mod socks;
mod store;
mod transports;
mod url;
mod wire;

pub use client::{
    ACCEPT_ENCODING, ClientOptions, ClientResponse, ClientStream, ContentDecoder,
    DEFAULT_MAX_RESPONSE_BYTES, MAX_CONTENT_ENCODINGS, MAX_REDIRECTS, ProxyClient,
    REDIRECT_MAX_RESPONSE_BYTES, USER_AGENT, create_proxy_client, decode_content,
    decode_content_with_limit,
};
pub use config::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_HEALTHCHECK_URL, DEFAULT_PROXY_HOST, DEFAULT_PROXY_PORT,
    DEFAULT_PROXY_TYPE, DEFAULT_READ_TIMEOUT, DEFAULT_WRITE_TIMEOUT, PROXY_RETRIES,
    PROXY_RETRY_DELAY, ProxyConfig, ProxyFields, TimeoutArg, Timeouts, normalize_proxy_type,
};
pub use cookies::{CookieJar, CookieJarError, http2time};
pub use error::{ProxyError, hex2};
pub use health::{
    HEALTHCHECK_MAX_RESPONSE_BYTES, HealthOptions, HealthResult, check_proxy_health, extract_ip,
    healthcheck_request_url,
};
pub use http::{
    BoxFuture, HeaderList, Request, Response, Transport, from_latin1, get_header, latin1,
    merge_headers, with_default_timeouts,
};
pub use socks::{
    BackendConfig, PortArg, ResolveFn, Socks4Backend, Socks5hBackend, build_socks4_connect_request,
    build_socks5h_connect_request, clean_host, is_domain_host, resolve_public_proxy_host,
    socks4_reason, socks4_request, socks5_reason, socks5h_request, system_resolver,
};
pub use store::{Cell, PROXY_SCHEMA, load_proxy_settings, save_proxy_settings};
pub use transports::{
    AutoProxyTransport, DirectTransport, Hooks, HttpProxyTransport, ProxyEndpoint, RecordFn,
    SleepFn, Socks4Transport, Socks5hTransport, SocksTransport, Verify,
};
pub use url::{Url, urljoin};
pub use wire::{
    Body, Conn, CountingBackend, Io, LogFn, NetworkBackend, Pool, TcpBackend, TrafficCounter,
    default_log,
};
