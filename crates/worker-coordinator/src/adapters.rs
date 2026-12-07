use std::sync::Arc;

use address_service_rs::port::api::{
    AddressClient, Answer, BoxFuture as AddrFuture, Error as AddrError, LookupOptions,
};
use config_rs::port::api::Settings;
use fetchers_rs::port::api::{BoxFuture as FetchFuture, FetchResult, Fetcher, fetch_error};
use logs_rs::port::api::{ProviderRequest, record_provider_request};
use proxy_rs::port::api::ProxyError;
use py_value::{PyInt, PyValue};
use serde_json::Value;
use worker_protocol::{JobOutcome, JobPayload, JobPriority, decode_html_gzip};

use crate::coordinator::{DispatchOutcome, WorkerCoordinator};

/// Wraps a local `Fetcher` (e.g. `FallbackFetcher(BrowserFetcher, HttpFetcher)`) for DTEK sources.
/// Dispatches to a healthy remote worker when memory-safe capacity exists, transparently falling
/// back to the local lazy `BrowserPool` on overflow, memory shedding, disconnect, or retryable error.
pub struct RemoteFirstFetcher {
    source_id: String,
    coordinator: Arc<WorkerCoordinator>,
    local: Arc<dyn Fetcher>,
}

impl RemoteFirstFetcher {
    pub fn new(
        source_id: impl Into<String>,
        coordinator: Arc<WorkerCoordinator>,
        local: Arc<dyn Fetcher>,
    ) -> Self {
        Self {
            source_id: source_id.into(),
            coordinator,
            local,
        }
    }
}

impl Fetcher for RemoteFirstFetcher {
    fn name(&self) -> String {
        format!("remote+{}", self.local.name())
    }

    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a, Result<FetchResult, ProxyError>> {
        Box::pin(async move {
            if !self.coordinator.is_enabled() {
                return self.local.fetch(url).await;
            }
            let timeout_ms = self.coordinator.config().schedule_timeout_ms;
            let outcome = self
                .coordinator
                .dispatch(
                    JobPriority::Scheduled,
                    timeout_ms,
                    JobPayload::FetchDtekSchedule {
                        source_id: self.source_id.clone(),
                        url: url.to_string(),
                        allow_proxy: true,
                    },
                )
                .await;
            match outcome {
                DispatchOutcome::Completed(done) => match done.outcome {
                    JobOutcome::DtekSchedule {
                        html_gzip_b64,
                        messages_json,
                    } => match decode_html_gzip(&html_gzip_b64) {
                        Ok(html) => {
                            let mut req =
                                ProviderRequest::new(&self.source_id, "schedule", "browser");
                            req.channel = "remote-worker".to_string();
                            req.status = "ok".to_string();
                            req.duration_ms = Some(done.elapsed_ms as f64);
                            req.target = url.to_string();
                            req.proxy_protocol = Some(done.channel_used.clone());
                            req.proxy_server = Some(match done.proxy_country {
                                Some(ref cc) => format!("{} ({cc})", done.worker_id),
                                None => done.worker_id.clone(),
                            });
                            req.reason = Some(format!(
                                "Отримано віддаленим воркером {} ({})",
                                done.worker_id, done.channel_used
                            ));
                            record_provider_request(req, None);
                            return Ok(FetchResult {
                                html,
                                messages: json_to_py(&messages_json),
                            });
                        }
                        Err(e) => {
                            log::warn!(
                                target: "dtek.workers",
                                "failed to decode schedule HTML from '{}': {e}",
                                done.worker_id
                            );
                        }
                    },
                    JobOutcome::Error {
                        class,
                        message,
                        retryable,
                    } => {
                        log::warn!(
                            target: "dtek.workers",
                            "worker '{}' schedule fetch error for {}: {class}: {message} (retryable={retryable})",
                            done.worker_id,
                            self.source_id
                        );
                        if !retryable && !self.coordinator.config().local_fallback {
                            return Err(ProxyError::new(&class, message));
                        }
                    }
                    _ => {}
                },
                DispatchOutcome::OverflowLocal(reason) => {
                    log::debug!(
                        target: "dtek.workers",
                        "schedule {} overflowing to local Chromium: {reason}",
                        self.source_id
                    );
                }
            }

            if self.coordinator.config().local_fallback {
                self.local.fetch(url).await
            } else {
                Err(fetch_error(format!(
                    "Віддалений воркер недоступний для {}, локальний fallback вимкнено",
                    self.source_id
                )))
            }
        })
    }

    fn aclose(&self) -> FetchFuture<'_, ()> {
        self.local.aclose()
    }

    fn settings(&self) -> Option<Arc<Settings>> {
        self.local.settings()
    }

    fn set_settings(&self, settings: Arc<Settings>) {
        self.local.set_settings(settings);
    }
}

/// Wraps a local `DtekAddressClient` behind `AddressClient` for remote-first street lookups.
pub struct RemoteFirstDtekAddressClient {
    source_id: String,
    source_url: String,
    coordinator: Arc<WorkerCoordinator>,
    local: Arc<dyn AddressClient>,
}

impl RemoteFirstDtekAddressClient {
    pub fn new(
        source_id: impl Into<String>,
        source_url: impl Into<String>,
        coordinator: Arc<WorkerCoordinator>,
        local: Arc<dyn AddressClient>,
    ) -> Self {
        Self {
            source_id: source_id.into(),
            source_url: source_url.into(),
            coordinator,
            local,
        }
    }
}

impl AddressClient for RemoteFirstDtekAddressClient {
    fn catalog(&self) -> AddrFuture<'_, Result<PyValue, AddrError>> {
        self.local.catalog()
    }

    fn lookup<'a>(
        &'a self,
        settlement: &'a str,
        street: &'a str,
        options: LookupOptions,
    ) -> AddrFuture<'a, Result<Answer, AddrError>> {
        Box::pin(async move {
            if !self.coordinator.is_enabled() {
                return self.local.lookup(settlement, street, options).await;
            }
            let timeout_ms = self.coordinator.config().address_timeout_ms;
            let outcome = self
                .coordinator
                .dispatch(
                    JobPriority::Background,
                    timeout_ms,
                    JobPayload::LookupDtekStreet {
                        source_id: self.source_id.clone(),
                        url: self.source_url.clone(),
                        settlement: settlement.to_string(),
                        street: street.to_string(),
                        allow_proxy: options.allow_proxy,
                    },
                )
                .await;
            match outcome {
                DispatchOutcome::Completed(done) => match done.outcome {
                    JobOutcome::DtekStreetLookup {
                        raw_json,
                        context_json,
                        request_data,
                        invalid_json,
                    } => {
                        let req_data_py = PyValue::List(
                            request_data
                                .into_iter()
                                .map(|(name, value)| {
                                    let mut map = indexmap::IndexMap::new();
                                    map.insert("name".to_string(), PyValue::Str(name));
                                    map.insert("value".to_string(), PyValue::Str(value));
                                    PyValue::Dict(map)
                                })
                                .collect(),
                        );
                        let mut log_req =
                            ProviderRequest::new(&self.source_id, "address_lookup", "browser");
                        log_req.channel = "remote-worker".to_string();
                        log_req.status = if invalid_json { "error" } else { "ok" }.to_string();
                        log_req.duration_ms = Some(done.elapsed_ms as f64);
                        log_req.target = format!("{settlement}, {street}");
                        log_req.proxy_protocol = Some(done.channel_used.clone());
                        log_req.proxy_server = Some(match done.proxy_country {
                            Some(ref cc) => format!("{} ({cc})", done.worker_id),
                            None => done.worker_id.clone(),
                        });
                        log_req.reason = Some(format!(
                            "Адресна перевірка віддаленим воркером {} ({})",
                            done.worker_id, done.channel_used
                        ));
                        record_provider_request(log_req, None);
                        return Ok(Answer {
                            raw: json_to_py(&raw_json),
                            context: json_to_py(&context_json),
                            fetched_at: None,
                            request_data: req_data_py,
                            invalid_json,
                        });
                    }
                    JobOutcome::Error {
                        class,
                        message,
                        retryable,
                    } => {
                        log::warn!(
                            target: "dtek.workers",
                            "worker '{}' address lookup error for {}: {class}: {message} (retryable={retryable})",
                            done.worker_id,
                            self.source_id
                        );
                        if !retryable && !self.coordinator.config().local_fallback {
                            return Err(AddrError::new("FetchError", message));
                        }
                    }
                    _ => {}
                },
                DispatchOutcome::OverflowLocal(reason) => {
                    log::debug!(
                        target: "dtek.workers",
                        "address lookup {} ({street}) overflowing to local server: {reason}",
                        self.source_id
                    );
                }
            }

            if self.coordinator.config().local_fallback {
                self.local.lookup(settlement, street, options).await
            } else {
                Err(AddrError::new(
                    "FetchError",
                    format!(
                        "Віддалений воркер недоступний для адресної перевірки {}, локальний fallback вимкнено",
                        self.source_id
                    ),
                ))
            }
        })
    }

    fn take_fresh_catalog(&self) -> Option<PyValue> {
        self.local.take_fresh_catalog()
    }

    fn using_proxy(&self) -> bool {
        self.local.using_proxy()
    }

    fn targeted_lookup(&self) -> bool {
        self.local.targeted_lookup()
    }

    fn aclose(&self) -> AddrFuture<'_, Result<(), AddrError>> {
        self.local.aclose()
    }

    fn set_settings(&self, settings: Arc<Settings>) {
        self.local.set_settings(settings);
    }

    fn settings(&self) -> [Option<Arc<Settings>>; 2] {
        self.local.settings()
    }
}

pub fn json_to_py(v: &Value) -> PyValue {
    match v {
        Value::Null => PyValue::Null,
        Value::Bool(b) => PyValue::Bool(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                PyValue::Int(PyInt::Small(i))
            } else if let Some(u) = n.as_u64() {
                py_value::int_from_str(&u.to_string())
                    .map_or(PyValue::Float(u as f64), PyValue::Int)
            } else {
                PyValue::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(s) => PyValue::Str(s.clone()),
        Value::Array(items) => PyValue::List(items.iter().map(json_to_py).collect()),
        Value::Object(map) => PyValue::Dict(
            map.iter()
                .map(|(k, val)| (k.clone(), json_to_py(val)))
                .collect(),
        ),
    }
}
