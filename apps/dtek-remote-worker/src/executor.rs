use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use address_client_rs::port::api::{AddressEnv, DtekAddressClient};
use config_rs::port::api::Settings;
use fetchers_rs::port::api::{BrowserEnv, BrowserFetcher, BrowserPool, FetchEnv};
use proxy_hub_rs::{LoopbackProxyBridge, ProxyHubClient, UpstreamRoute};
use proxy_rs::port::api::ProxyConfig;
use py_value::PyValue;
use serde_json::{Map, Value};
use tokio::sync::Mutex as AsyncMutex;
use worker_protocol::{JobOutcome, JobPayload, WorkerCapabilities, encode_html_gzip};

use crate::config::WorkerConfig;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug)]
pub struct JobExecution {
    pub outcome: JobOutcome,
    pub channel_used: String,
    pub proxy_country: Option<String>,
    pub bytes_sent: u64,
    pub bytes_received: u64,
}

/// Abstract job executor so unit/integration tests can test `ws_client` without launching Chromium.
pub trait WorkerExecutor: Send + Sync + 'static {
    fn execute(&self, job: JobPayload) -> BoxFuture<'_, JobExecution>;
    fn chromium_pid(&self) -> BoxFuture<'_, Option<u32>>;
    fn recycle_browser(&self) -> BoxFuture<'_, bool>;
    fn maintenance_tick(
        &self,
        idle_shutdown_secs: u64,
        force_rss_recycle: bool,
    ) -> BoxFuture<'_, ()>;
    fn probe_egress(&self) -> BoxFuture<'_, (Option<bool>, Option<bool>)>;
    fn capabilities(&self) -> WorkerCapabilities;
    fn shutdown(&self) -> BoxFuture<'_, ()>;
}

struct SourceHandles {
    schedule_fetcher: Arc<BrowserFetcher>,
    address_client: Arc<DtekAddressClient<BrowserFetcher>>,
}

/// Production executor running headless Chromium via `BrowserPool` + `LoopbackProxyBridge`
/// (`HomeProxy -> ProxyHub` fail-closed egress).
pub struct RealExecutor {
    base_settings: Arc<Settings>,
    home_proxy: Option<ProxyConfig>,
    proxy_hub: Arc<ProxyHubClient>,
    bridge: LoopbackProxyBridge,
    browsers: Arc<BrowserPool>,
    sources: AsyncMutex<HashMap<String, SourceHandles>>,
    last_job_finished: Mutex<Instant>,
    home_proxy_configured: bool,
}

impl RealExecutor {
    pub async fn new(cfg: &WorkerConfig) -> Result<Self, String> {
        let home_proxy = cfg.parsed_home_proxy()?;
        let hub_cfg = cfg.proxy_hub_config();
        let proxy_hub = ProxyHubClient::new(hub_cfg);
        if proxy_hub.is_active() {
            proxy_hub.start_reporter();
            http_client_rs::port::api::set_active_proxyhub(Some(Arc::clone(&proxy_hub)));
        } else {
            http_client_rs::port::api::set_active_proxyhub(None);
        }

        let initial_route = match &home_proxy {
            Some(hp) => UpstreamRoute::StaticHttp(hp.clone()),
            None => UpstreamRoute::Deny,
        };
        let bridge = LoopbackProxyBridge::start(initial_route).await?;

        let _ = std::fs::create_dir_all(&cfg.browser_state_dir);
        let base_settings = Arc::new(build_settings(cfg, home_proxy.as_ref(), None)?);

        let max_old_space = cfg.browser_max_old_space_mb.to_string();
        let recycle_secs = cfg.browser_recycle_secs.to_string();
        let exec_override = if cfg.browser_executable.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(cfg.browser_executable.trim()))
        };
        let mut browser_env = BrowserEnv {
            executable: exec_override,
            ..Default::default()
        };
        let orig_vars = browser_env.vars.clone();
        browser_env.vars = Arc::new(move |key: &str| match key {
            "POWER_BROWSER_DISPOSE_ON_PARK" => Some("1".to_string()),
            "POWER_BROWSER_DISABLE_SWIFTSHADER" => Some("1".to_string()),
            "POWER_BROWSER_BLOCK_THIRD_PARTY_URLS" => Some("1".to_string()),
            "POWER_BROWSER_MAX_OLD_SPACE_MB" => Some(max_old_space.clone()),
            "POWER_BROWSER_RECYCLE_SECONDS" => Some(recycle_secs.clone()),
            _ => (orig_vars)(key),
        });

        let browsers = Arc::new(BrowserPool::with_env(
            Some(Arc::clone(&base_settings)),
            browser_env,
            FetchEnv::default().log,
        ));
        browsers.set_bridge(Some(bridge.clone()));
        if proxy_hub.is_active() {
            browsers.set_proxy_hub(Some(Arc::clone(&proxy_hub)));
        }

        Ok(Self {
            base_settings,
            home_proxy_configured: home_proxy.is_some(),
            home_proxy,
            proxy_hub,
            bridge,
            browsers,
            sources: AsyncMutex::new(HashMap::new()),
            last_job_finished: Mutex::new(Instant::now()),
        })
    }

    async fn handles_for(&self, source_id: &str, url: &str) -> SourceHandles {
        let mut map = self.sources.lock().await;
        if let Some(existing) = map.get(source_id) {
            return SourceHandles {
                schedule_fetcher: Arc::clone(&existing.schedule_fetcher),
                address_client: Arc::clone(&existing.address_client),
            };
        }
        let mut s = (*self.base_settings).clone();
        if !url.is_empty() {
            s.source_url = url.to_string();
        }
        let settings = Arc::new(s);
        let sched = Arc::new(BrowserFetcher::new(
            Arc::clone(&settings),
            Some(Arc::clone(&self.browsers)),
            true,
            FetchEnv::default(),
        ));
        let addr_fetcher = BrowserFetcher::new(
            Arc::clone(&settings),
            Some(Arc::clone(&self.browsers)),
            false,
            FetchEnv::default(),
        );
        let addr = Arc::new(DtekAddressClient::new(
            settings,
            addr_fetcher,
            AddressEnv::default(),
        ));
        let handles = SourceHandles {
            schedule_fetcher: Arc::clone(&sched),
            address_client: Arc::clone(&addr),
        };
        map.insert(source_id.to_string(), handles);
        SourceHandles {
            schedule_fetcher: sched,
            address_client: addr,
        }
    }

    fn reset_bridge_primary(&self) {
        if let Some(ref hp) = self.home_proxy {
            self.bridge.set_route(UpstreamRoute::StaticHttp(hp.clone()));
        } else {
            self.bridge.set_route(UpstreamRoute::Deny);
        }
    }

    fn touch_activity(&self) {
        *self
            .last_job_finished
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }
}

impl WorkerExecutor for RealExecutor {
    fn execute(&self, job: JobPayload) -> BoxFuture<'_, JobExecution> {
        Box::pin(async move {
            self.reset_bridge_primary();
            let _ = self.bridge.take_total_traffic();
            let outcome = match job {
                JobPayload::FetchDtekSchedule {
                    source_id,
                    url,
                    allow_proxy,
                } => {
                    let handles = self.handles_for(&source_id, &url).await;
                    match handles.schedule_fetcher.fetch_with(&url, allow_proxy).await {
                        Ok(res) => match encode_html_gzip(&res.html) {
                            Ok(html_gzip_b64) => JobOutcome::DtekSchedule {
                                html_gzip_b64,
                                messages_json: py_to_json(&res.messages),
                            },
                            Err(e) => JobOutcome::Error {
                                class: "CodecError".into(),
                                message: format!("gzip encode failed: {e}"),
                                retryable: true,
                            },
                        },
                        Err(err) => JobOutcome::Error {
                            class: err.class,
                            message: err.message,
                            retryable: true,
                        },
                    }
                }
                JobPayload::LookupDtekStreet {
                    source_id,
                    url,
                    settlement,
                    street,
                    allow_proxy,
                } => {
                    let handles = self.handles_for(&source_id, &url).await;
                    match handles
                        .address_client
                        .lookup(&settlement, &street, None, allow_proxy)
                        .await
                    {
                        Ok(res) => JobOutcome::DtekStreetLookup {
                            raw_json: py_to_json(&res.raw),
                            context_json: py_to_json(&res.context),
                            request_data: res.request_data,
                            invalid_json: res.invalid_json,
                        },
                        Err(err) => JobOutcome::Error {
                            class: err.class,
                            message: err.message,
                            retryable: true,
                        },
                    }
                }
            };

            let route = self.bridge.current_route();
            let channel_used = route.channel_name().to_string();
            let proxy_country = route.lease().and_then(|l| l.country.clone());
            let (bytes_sent, bytes_received) = self.bridge.take_total_traffic();
            self.touch_activity();

            JobExecution {
                outcome,
                channel_used,
                proxy_country,
                bytes_sent,
                bytes_received,
            }
        })
    }

    fn chromium_pid(&self) -> BoxFuture<'_, Option<u32>> {
        Box::pin(async move { self.browsers.browser_pid().await })
    }

    fn recycle_browser(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move { self.browsers.recycle_if_idle_now().await })
    }

    fn maintenance_tick(
        &self,
        idle_shutdown_secs: u64,
        force_rss_recycle: bool,
    ) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if force_rss_recycle && self.browsers.recycle_if_idle_now().await {
                log::info!(
                    target: "dtek.worker",
                    "recycled idle Chromium due to RSS watermark"
                );
                return;
            }
            if idle_shutdown_secs > 0 && self.browsers.is_running().await {
                let idle_for = self
                    .last_job_finished
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .elapsed();
                if idle_for >= Duration::from_secs(idle_shutdown_secs)
                    && self.browsers.recycle_if_idle_now().await
                {
                    log::info!(
                        target: "dtek.worker",
                        "shut down idle Chromium after {}s without jobs",
                        idle_for.as_secs()
                    );
                }
            }
        })
    }

    fn probe_egress(&self) -> BoxFuture<'_, (Option<bool>, Option<bool>)> {
        Box::pin(async move {
            let home_ok = if let Some(ref hp) = self.home_proxy {
                let host = hp.host.clone();
                let port = u16::try_from(hp.port).unwrap_or(18890);
                let ok = tokio::time::timeout(
                    Duration::from_secs(3),
                    net_guard::connect_host(&host, port),
                )
                .await
                .is_ok_and(|r| r.is_ok());
                Some(ok)
            } else {
                None
            };
            let hub_ok = if self.proxy_hub.is_active() {
                Some(self.proxy_hub.stats(false).await.is_ok())
            } else {
                None
            };
            (home_ok, hub_ok)
        })
    }

    fn capabilities(&self) -> WorkerCapabilities {
        WorkerCapabilities {
            browser_cdp: true,
            http_fetch: false,
            home_proxy: self.home_proxy_configured,
            proxyhub: self.proxy_hub.is_active(),
        }
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let handles: Vec<SourceHandles> = {
                let mut map = self.sources.lock().await;
                map.drain().map(|(_, v)| v).collect()
            };
            for h in handles {
                let _ = h.address_client.aclose().await;
                let _ = h.schedule_fetcher.aclose().await;
            }
            self.browsers.aclose().await;
            self.bridge.shutdown();
            self.proxy_hub.stop_reporter().await;
        })
    }
}

fn build_settings(
    cfg: &WorkerConfig,
    home_proxy: Option<&ProxyConfig>,
    source_url: Option<&str>,
) -> Result<Settings, String> {
    let mut vars: HashMap<String, String> = HashMap::new();
    vars.insert(
        "POWER_BROWSER_STATE_DIR".into(),
        cfg.browser_state_dir.clone(),
    );
    vars.insert(
        "POWER_BROWSER_CONCURRENCY".into(),
        cfg.max_browser_slots.to_string(),
    );
    vars.insert("POWER_BROWSER_IMAGES".into(), "0".into());
    vars.insert("POWER_BROWSER_PARK_IDLE".into(), "1".into());
    vars.insert(
        "POWER_BROWSER_ADDRESS_IDLE_SECONDS".into(),
        cfg.browser_address_idle_secs.to_string(),
    );
    vars.insert(
        "POWER_PROVIDER_PROXY_REQUIRED".into(),
        if cfg.fail_closed { "1" } else { "0" }.into(),
    );
    if let Some(hp) = home_proxy {
        vars.insert("PROXY_ENABLED".into(), "1".into());
        vars.insert("PROXY_HOST".into(), hp.host.clone());
        vars.insert("PROXY_PORT".into(), hp.port.to_string());
        vars.insert("PROXY_TYPE".into(), "http".into());
        if !hp.username.is_empty() {
            vars.insert("PROXY_USERNAME".into(), hp.username.clone());
        }
        if !hp.password.is_empty() {
            vars.insert("PROXY_PASSWORD".into(), hp.password.clone());
        }
    } else {
        vars.insert("PROXY_ENABLED".into(), "0".into());
    }
    if let Some(url) = source_url {
        vars.insert("DTEK_SOURCE_URL".into(), url.to_string());
    }
    Settings::from_vars(&vars, Path::new(&cfg.browser_state_dir))
        .map_err(|e| format!("build worker Settings: {e}"))
}

pub fn py_to_json(val: &PyValue) -> Value {
    match val {
        PyValue::Null => Value::Null,
        PyValue::Bool(b) => Value::Bool(*b),
        PyValue::Int(i) => match i {
            py_value::PyInt::Small(n) => Value::from(*n),
            big => Value::String(big.to_string()),
        },
        PyValue::Float(f) => serde_json::Number::from_f64(*f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        PyValue::Str(s) => Value::String(s.clone()),
        PyValue::List(items) => Value::Array(items.iter().map(py_to_json).collect()),
        PyValue::Dict(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), py_to_json(v));
            }
            Value::Object(out)
        }
    }
}
