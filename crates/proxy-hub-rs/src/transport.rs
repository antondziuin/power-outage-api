use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use proxy_rs::port::api::{
    Body, BoxFuture, CountingBackend, HttpProxyTransport, ProxyEndpoint, ProxyError, Request,
    Response, Socks4Transport, Socks5hTransport, TrafficCounter, Transport, Verify,
};

use crate::client::{ProxyHubClient, ProxyLease, UsageReport};
use crate::config::ProxyHubMode;

/// HTTP transport combining an optional primary transport (e.g. Home Proxy `127.0.0.1:18890`)
/// with automatic fallback to `ProxyHub` (with live reporting to `/api/v1/report`).
///
/// Never falls back to direct egress when `primary` is a mandatory proxy!
#[derive(Clone)]
pub struct ProxyHubFallbackTransport {
    primary: Option<Arc<dyn Transport>>,
    hub: Arc<ProxyHubClient>,
    verify: Verify,
    scope_key: String,
}

impl ProxyHubFallbackTransport {
    pub fn new(
        primary: Option<Arc<dyn Transport>>,
        hub: Arc<ProxyHubClient>,
        verify: Verify,
        scope_key: impl Into<String>,
    ) -> Self {
        Self {
            primary,
            hub,
            verify,
            scope_key: scope_key.into(),
        }
    }

    pub fn should_fallback_status(status: u16) -> bool {
        matches!(status, 403 | 429 | 502 | 503 | 520..=526)
    }

    async fn send_via_lease(
        &self,
        lease: &ProxyLease,
        request: &Request,
        counter: Arc<TrafficCounter>,
    ) -> Result<(Response, Body), ProxyError> {
        let mut endpoint = ProxyEndpoint::new(&lease.host, lease.port);
        endpoint.username = lease.username.clone().unwrap_or_default();
        endpoint.password = lease.password.clone().unwrap_or_default();
        endpoint.verify = self.verify.clone();
        endpoint.network_backend = Some(Arc::new(CountingBackend::tcp(counter)));
        endpoint.connect_timeout = 12.0;
        endpoint.read_timeout = 30.0;
        endpoint.write_timeout = 20.0;

        let transport: Arc<dyn Transport> = match lease.normalized_protocol().as_str() {
            "socks5" => Arc::new(Socks5hTransport::socks5h(endpoint)?),
            "socks4" => {
                endpoint.password.clear();
                Arc::new(Socks4Transport::socks4(endpoint, None)?)
            }
            _ => Arc::new(HttpProxyTransport::plain(endpoint)?),
        };
        transport.handle_stream(request.clone()).await
    }

    async fn try_proxyhub_stream(&self, request: &Request) -> Result<(Response, Body), ProxyError> {
        let cfg = self.hub.config();
        let max_attempts = cfg.max_retries.max(1);
        let mut excluded: Vec<i64> = Vec::new();
        let mut last_err: Option<ProxyError> = None;
        let target_host = request.url.host.clone();

        for attempt in 0..max_attempts {
            self.hub
                .metrics()
                .fallback_attempts
                .fetch_add(1, Ordering::Relaxed);
            let lease = match self
                .hub
                .acquire_sticky(&self.scope_key, &excluded, attempt > 0)
                .await
            {
                Ok(l) => l,
                Err(e) => {
                    self.hub
                        .metrics()
                        .fallback_fail
                        .fetch_add(1, Ordering::Relaxed);
                    last_err = Some(ProxyError::new("ProxyError", e.to_string()));
                    break;
                }
            };
            excluded.push(lease.id);
            let counter = Arc::new(TrafficCounter::new());
            let started = Instant::now();
            match self
                .send_via_lease(&lease, request, Arc::clone(&counter))
                .await
            {
                Ok((resp, body)) => {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    let (sent, recv) = counter.take_snapshot();
                    let ok = !Self::should_fallback_status(resp.status) && resp.status < 500;
                    let mut rep = UsageReport::for_lease(&lease, ok);
                    rep.latency_ms = Some(elapsed_ms);
                    rep.bytes_sent = Some(sent);
                    rep.bytes_received = Some(recv);
                    rep.status_code = Some(resp.status);
                    rep.target = Some(target_host.clone());
                    if !ok {
                        rep.error = Some(format!("HTTP {}", resp.status));
                        self.hub.invalidate_sticky(&self.scope_key, lease.id);
                    }
                    self.hub.enqueue_report(rep);
                    if ok || attempt + 1 >= max_attempts {
                        if ok {
                            self.hub
                                .metrics()
                                .fallback_ok
                                .fetch_add(1, Ordering::Relaxed);
                        } else {
                            self.hub
                                .metrics()
                                .fallback_fail
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        return Ok((resp, body));
                    }
                }
                Err(e) => {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    let (sent, recv) = counter.take_snapshot();
                    self.hub.invalidate_sticky(&self.scope_key, lease.id);
                    let mut rep = UsageReport::for_lease(&lease, false);
                    rep.latency_ms = Some(elapsed_ms);
                    rep.bytes_sent = Some(sent);
                    rep.bytes_received = Some(recv);
                    rep.error = Some(e.to_string());
                    rep.target = Some(target_host.clone());
                    self.hub.enqueue_report(rep);
                    self.hub
                        .metrics()
                        .fallback_fail
                        .fetch_add(1, Ordering::Relaxed);
                    last_err = Some(e);
                }
            }
        }

        Err(last_err
            .unwrap_or_else(|| ProxyError::new("ProxyError", "ProxyHub fallback exhausted")))
    }
}

impl Transport for ProxyHubFallbackTransport {
    fn handle(&self, request: Request) -> BoxFuture<'_, Result<Response, ProxyError>> {
        Box::pin(async move {
            let (resp, body) = self.handle_stream(request).await?;
            Ok(body.read_into(resp).await)
        })
    }

    fn handle_stream(
        &self,
        request: Request,
    ) -> BoxFuture<'_, Result<(Response, Body), ProxyError>> {
        Box::pin(async move {
            let mode = self.hub.mode();
            if mode == ProxyHubMode::Primary {
                return self.try_proxyhub_stream(&request).await;
            }
            let Some(primary) = &self.primary else {
                if mode == ProxyHubMode::Fallback {
                    return self.try_proxyhub_stream(&request).await;
                }
                return Err(ProxyError::new(
                    "ProxyError",
                    "no primary transport and ProxyHub is off",
                ));
            };
            match primary.handle_stream(request.clone()).await {
                Ok((resp, body)) => {
                    if mode == ProxyHubMode::Fallback && Self::should_fallback_status(resp.status) {
                        log::warn!(
                            target: "dtek.proxyhub",
                            "primary proxy returned HTTP {} for {}; trying ProxyHub fallback",
                            resp.status,
                            request.url.host
                        );
                        if let Ok(fallback) = self.try_proxyhub_stream(&request).await {
                            return Ok(fallback);
                        }
                    }
                    Ok((resp, body))
                }
                Err(primary_err) => {
                    if mode == ProxyHubMode::Fallback {
                        log::warn!(
                            target: "dtek.proxyhub",
                            "primary proxy error for {} ({}); trying ProxyHub fallback",
                            request.url.host,
                            primary_err
                        );
                        if let Ok(fallback) = self.try_proxyhub_stream(&request).await {
                            return Ok(fallback);
                        }
                    }
                    Err(primary_err)
                }
            }
        })
    }

    fn close(&self) {
        if let Some(primary) = &self.primary {
            primary.close();
        }
    }
}
