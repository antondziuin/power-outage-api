use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use proxy_rs::port::api::Verify;
use py_net::urlsplit::urlsplit;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{WebSocketStream, client_async_with_config};
use worker_protocol::{
    MAX_WS_FRAME_BYTES, MAX_WS_MESSAGE_BYTES, PROTOCOL_VERSION, ServerToWorker, WorkerToServer,
};

use crate::config::WorkerConfig;
use crate::executor::WorkerExecutor;
use crate::memory_guard::{MemoryGuard, sample_host};

const USER_AGENT: &str = "dtek-remote-worker/0.1";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const INITIAL_BACKOFF: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const AUTH_ERROR_BACKOFF: Duration = Duration::from_secs(300);
const EGRESS_PROBE_INTERVAL: Duration = Duration::from_secs(60);

enum TransportStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for TransportStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TransportStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

enum ConnectError {
    AuthRejected(u16),
    Other(String),
}

async fn connect_ws(
    url: &str,
    token: &str,
) -> Result<WebSocketStream<TransportStream>, ConnectError> {
    let parts = urlsplit(url).map_err(|e| ConnectError::Other(e.message))?;
    let scheme = parts.scheme.to_ascii_lowercase();
    let is_tls = match scheme.as_str() {
        "wss" => true,
        "ws" => false,
        other => {
            return Err(ConnectError::Other(format!(
                "unsupported WebSocket scheme '{other}'"
            )));
        }
    };
    let host = parts
        .hostname()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| ConnectError::Other("missing host in server_ws_url".into()))?;
    let port = parts
        .port()
        .map_err(|e| ConnectError::Other(e.message))?
        .unwrap_or(if is_tls { 443 } else { 80 });

    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, net_guard::connect_host(&host, port))
        .await
        .map_err(|_| ConnectError::Other(format!("connect timeout to {host}:{port}")))?
        .map_err(|e| ConnectError::Other(format!("tcp connect {host}:{port}: {e}")))?;
    let _ = tcp.set_nodelay(true);

    let stream = if is_tls {
        let server_name = ServerName::try_from(host.clone())
            .map_err(|_| ConnectError::Other(format!("invalid TLS server name '{host}'")))?;
        let tls_cfg = Verify::Default.client_config();
        let connector = TlsConnector::from(tls_cfg);
        let tls = tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp))
            .await
            .map_err(|_| ConnectError::Other("TLS handshake timeout".into()))?
            .map_err(|e| ConnectError::Other(format!("TLS handshake failed: {e}")))?;
        TransportStream::Tls(Box::new(tls))
    } else {
        TransportStream::Plain(tcp)
    };

    let mut req = url
        .into_client_request()
        .map_err(|e| ConnectError::Other(format!("invalid WS request: {e}")))?;
    req.headers_mut().insert(
        "Authorization",
        format!("Bearer {token}")
            .parse()
            .map_err(|_| ConnectError::Other("invalid Authorization header".into()))?,
    );
    req.headers_mut()
        .insert("User-Agent", USER_AGENT.parse().unwrap());

    let mut ws_cfg = WebSocketConfig::default();
    ws_cfg.max_message_size = Some(MAX_WS_MESSAGE_BYTES);
    ws_cfg.max_frame_size = Some(MAX_WS_FRAME_BYTES);

    match tokio::time::timeout(
        CONNECT_TIMEOUT,
        client_async_with_config(req, stream, Some(ws_cfg)),
    )
    .await
    {
        Ok(Ok((ws, _resp))) => Ok(ws),
        Ok(Err(tokio_tungstenite::tungstenite::Error::Http(resp))) => {
            let status = resp.status().as_u16();
            if status == 401 || status == 403 {
                Err(ConnectError::AuthRejected(status))
            } else {
                Err(ConnectError::Other(format!(
                    "WS upgrade rejected with HTTP {status}"
                )))
            }
        }
        Ok(Err(e)) => Err(ConnectError::Other(format!("WS handshake failed: {e}"))),
        Err(_) => Err(ConnectError::Other("WS handshake timeout".into())),
    }
}

/// Runs the resilient reconnect loop until `shutdown_rx` becomes `true`.
pub async fn run_worker_loop(
    cfg: Arc<WorkerConfig>,
    guard: Arc<MemoryGuard>,
    executor: Arc<dyn WorkerExecutor>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    // Initial egress health probe (non-blocking if endpoints are down).
    let (home_ok, hub_ok) = executor.probe_egress().await;
    guard.set_egress_health(home_ok, hub_ok);

    let mut backoff = INITIAL_BACKOFF;
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        log::info!(
            target: "dtek.worker",
            "connecting worker '{}' to {}",
            cfg.worker_id,
            cfg.server_ws_url
        );
        match connect_ws(&cfg.server_ws_url, &cfg.token).await {
            Ok(ws) => {
                backoff = INITIAL_BACKOFF;
                run_session(
                    ws,
                    Arc::clone(&cfg),
                    Arc::clone(&guard),
                    Arc::clone(&executor),
                    &mut shutdown_rx,
                )
                .await;
            }
            Err(ConnectError::AuthRejected(status)) => {
                log::error!(
                    target: "dtek.worker",
                    "server rejected worker token (HTTP {status}); retrying in {}s",
                    AUTH_ERROR_BACKOFF.as_secs()
                );
                backoff = AUTH_ERROR_BACKOFF;
            }
            Err(ConnectError::Other(err)) => {
                log::warn!(
                    target: "dtek.worker",
                    "connect failed: {err}; retrying in {}s",
                    backoff.as_secs()
                );
            }
        }

        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
        if backoff < MAX_BACKOFF {
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }
}

async fn run_session(
    ws: WebSocketStream<TransportStream>,
    cfg: Arc<WorkerConfig>,
    guard: Arc<MemoryGuard>,
    executor: Arc<dyn WorkerExecutor>,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    let (mut sink, mut stream) = ws.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(64);

    // Send Hello immediately.
    let pid = executor.chromium_pid().await;
    let initial_tel = guard.refresh(pid);
    let hello = WorkerToServer::Hello {
        protocol_version: PROTOCOL_VERSION,
        worker_id: cfg.worker_id.clone(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        arch: std::env::consts::ARCH.to_string(),
        capabilities: executor.capabilities(),
        telemetry: initial_tel,
    };
    if let Ok(text) = serde_json::to_string(&hello)
        && sink.send(Message::Text(text.into())).await.is_err()
    {
        return;
    }

    // Writer task owns `sink`.
    let writer = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if sink.send(msg).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });

    let active_jobs: Arc<Mutex<HashMap<String, JoinHandle<()>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let mut hb_interval = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_secs(cfg.heartbeat_secs),
        Duration::from_secs(cfg.heartbeat_secs),
    );
    let mut probe_interval = tokio::time::interval_at(
        tokio::time::Instant::now() + EGRESS_PROBE_INTERVAL,
        EGRESS_PROBE_INTERVAL,
    );

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    log::info!(target: "dtek.worker", "shutdown signal received; draining session");
                    break;
                }
            }
            _ = hb_interval.tick() => {
                let pid = executor.chromium_pid().await;
                let tel = guard.refresh(pid);
                let need_rss_recycle = guard.should_recycle_chromium();
                executor
                    .maintenance_tick(cfg.browser_idle_shutdown_secs, need_rss_recycle)
                    .await;
                let msg = WorkerToServer::Heartbeat { telemetry: tel };
                if let Ok(text) = serde_json::to_string(&msg)
                    && out_tx.try_send(Message::Text(text.into())).is_err()
                {
                    break;
                }
            }
            _ = probe_interval.tick() => {
                let (home_ok, hub_ok) = executor.probe_egress().await;
                guard.set_egress_health(home_ok, hub_ok);
            }
            incoming = stream.next() => {
                let Some(Ok(frame)) = incoming else {
                    log::warn!(target: "dtek.worker", "WebSocket connection closed by server");
                    break;
                };
                match frame {
                    Message::Text(text) => {
                        let Ok(server_msg) = serde_json::from_str::<ServerToWorker>(&text) else {
                            log::warn!(target: "dtek.worker", "ignoring invalid JSON frame from server");
                            continue;
                        };
                        match server_msg {
                            ServerToWorker::Welcome {
                                protocol_version,
                                heartbeat_interval_secs,
                                assigned_limits,
                            } => {
                                log::info!(
                                    target: "dtek.worker",
                                    "registered with coordinator (protocol v{protocol_version}, heartbeat {heartbeat_interval_secs}s)"
                                );
                                if let Some(ref lim) = assigned_limits {
                                    guard.apply_limits(lim);
                                }
                                let clamped = heartbeat_interval_secs.clamp(2, 60);
                                hb_interval = tokio::time::interval_at(
                                    tokio::time::Instant::now() + Duration::from_secs(clamped),
                                    Duration::from_secs(clamped),
                                );
                            }
                            ServerToWorker::JobDispatch { job_id, priority, timeout_ms, job } => {
                                let pid = executor.chromium_pid().await;
                                let sample = sample_host(pid);
                                match guard.try_acquire_browser(priority, sample, Instant::now()) {
                                    Err((reason, telemetry)) => {
                                        log::info!(
                                            target: "dtek.worker",
                                            "rejecting job {job_id} ({reason:?}; avail={}MiB swap={}MiB)",
                                            telemetry.mem_available_mb,
                                            telemetry.swap_used_mb
                                        );
                                        send_json(&out_tx, &WorkerToServer::JobRejected {
                                            job_id,
                                            reason,
                                            telemetry,
                                        });
                                    }
                                    Ok(accepted_tel) => {
                                        let slot_guard = BrowserSlotGuard::new(Arc::clone(&guard));
                                        send_json(&out_tx, &WorkerToServer::JobAccepted {
                                            job_id: job_id.clone(),
                                        });
                                        send_json(&out_tx, &WorkerToServer::CapacityUpdate {
                                            telemetry: accepted_tel,
                                        });
                                        let out_bg = out_tx.clone();
                                        let exec_bg = Arc::clone(&executor);
                                        let jobs_bg = Arc::clone(&active_jobs);
                                        let jid = job_id.clone();
                                        let handle = tokio::spawn(async move {
                                            let started = Instant::now();
                                            let job_label = match &job {
                                                worker_protocol::JobPayload::FetchDtekSchedule { source_id, .. } => {
                                                    format!("schedule:{source_id}")
                                                }
                                                worker_protocol::JobPayload::LookupDtekStreet { source_id, .. } => {
                                                    format!("address:{source_id}")
                                                }
                                            };
                                            let limit = Duration::from_millis(timeout_ms.max(1_000));
                                            let execution = match tokio::time::timeout(limit, exec_bg.execute(job)).await {
                                                Ok(ex) => ex,
                                                Err(_) => crate::executor::JobExecution {
                                                    outcome: worker_protocol::JobOutcome::Error {
                                                        class: "TimeoutError".into(),
                                                        message: format!("worker job timed out after {timeout_ms}ms"),
                                                        retryable: true,
                                                    },
                                                    channel_used: "timeout".into(),
                                                    proxy_country: None,
                                                    bytes_sent: 0,
                                                    bytes_received: 0,
                                                },
                                            };
                                            let elapsed_ms = started.elapsed().as_millis() as u64;
                                            match &execution.outcome {
                                                worker_protocol::JobOutcome::Error { class, message, .. } => {
                                                    log::warn!(
                                                        target: "dtek.worker",
                                                        "job {jid} ({job_label}) failed in {elapsed_ms}ms via {} ({}B/{}B): {class}: {message}",
                                                        execution.channel_used,
                                                        execution.bytes_sent,
                                                        execution.bytes_received,
                                                    );
                                                }
                                                _ => {
                                                    log::info!(
                                                        target: "dtek.worker",
                                                        "job {jid} ({job_label}) ok in {elapsed_ms}ms via {} ({}B/{}B)",
                                                        execution.channel_used,
                                                        execution.bytes_sent,
                                                        execution.bytes_received,
                                                    );
                                                }
                                            }
                                            let pid_after = exec_bg.chromium_pid().await;
                                            let tel_after = slot_guard.release(pid_after);
                                            send_json(&out_bg, &WorkerToServer::JobResult {
                                                job_id: jid.clone(),
                                                outcome: execution.outcome,
                                                channel_used: execution.channel_used,
                                                proxy_country: execution.proxy_country,
                                                elapsed_ms,
                                                bytes_sent: execution.bytes_sent,
                                                bytes_received: execution.bytes_received,
                                                telemetry: tel_after,
                                            });
                                            jobs_bg.lock().await.remove(&jid);
                                        });
                                        active_jobs.lock().await.insert(job_id, handle);
                                    }
                                }
                            }
                            ServerToWorker::JobCancel { job_id } => {
                                if let Some(handle) = active_jobs.lock().await.remove(&job_id) {
                                    handle.abort();
                                    let _ = handle.await;
                                    let pid = executor.chromium_pid().await;
                                    let tel = guard.refresh(pid);
                                    send_json(&out_tx, &WorkerToServer::CapacityUpdate { telemetry: tel });
                                }
                            }
                            ServerToWorker::Control { paused, limits, recycle_browser } => {
                                if let Some(p) = paused {
                                    guard.set_paused(p);
                                    log::info!(target: "dtek.worker", "control: paused={p}");
                                }
                                if let Some(ref lim) = limits {
                                    guard.apply_limits(lim);
                                    log::info!(target: "dtek.worker", "control: updated limits {lim:?}");
                                }
                                if recycle_browser {
                                    let recycled = executor.recycle_browser().await;
                                    log::info!(target: "dtek.worker", "control: recycle_browser -> {recycled}");
                                }
                                let pid = executor.chromium_pid().await;
                                let tel = guard.refresh(pid);
                                send_json(&out_tx, &WorkerToServer::CapacityUpdate { telemetry: tel });
                            }
                        }
                    }
                    Message::Ping(payload) => {
                        let _ = out_tx.try_send(Message::Pong(payload));
                    }
                    Message::Close(_) => {
                        log::info!(target: "dtek.worker", "received WebSocket close frame");
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    // Wait briefly (up to 15s) for in-flight job on graceful shutdown; abort any remaining.
    let drain_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let count = active_jobs.lock().await.len();
        if count == 0 || Instant::now() >= drain_deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let leftover: Vec<JoinHandle<()>> = active_jobs.lock().await.drain().map(|(_, h)| h).collect();
    for h in leftover {
        h.abort();
        let _ = h.await;
    }
    drop(out_tx);
    let _ = writer.await;
}

struct BrowserSlotGuard {
    guard: Arc<MemoryGuard>,
    released: bool,
}

impl BrowserSlotGuard {
    fn new(guard: Arc<MemoryGuard>) -> Self {
        Self {
            guard,
            released: false,
        }
    }

    fn release(mut self, chromium_root_pid: Option<u32>) -> worker_protocol::WorkerTelemetry {
        self.released = true;
        self.guard.release_browser(chromium_root_pid)
    }
}

impl Drop for BrowserSlotGuard {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            self.guard.release_browser_slot();
        }
    }
}

fn send_json(tx: &mpsc::Sender<Message>, payload: &WorkerToServer) {
    if let Ok(text) = serde_json::to_string(payload) {
        let _ = tx.try_send(Message::Text(text.into()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_guard::{HostSample, MemoryLimits};
    use worker_protocol::JobPriority;

    #[tokio::test]
    async fn aborted_task_releases_browser_slot() {
        let guard = Arc::new(MemoryGuard::new(MemoryLimits {
            max_browser_slots: 1,
            min_mem_available_mb: 128,
            soft_mem_available_mb: 256,
            max_swap_used_mb: 512,
            max_swap_growth_30s_mb: 256,
            chromium_recycle_rss_mb: 512,
        }));
        let sample = HostSample {
            mem_total_mb: 1024,
            mem_available_mb: 700,
            swap_total_mb: 1024,
            swap_used_mb: 0,
            mem_psi_some_avg10: Some(0.0),
            worker_rss_mb: 32,
            chromium_rss_mb: 0,
            chromium_running: false,
            cpu_load_1m: Some(0.1),
        };
        let tel = guard
            .try_acquire_browser(JobPriority::Scheduled, sample.clone(), Instant::now())
            .expect("slot should be acquired");
        assert_eq!(tel.in_flight_browser, 1);
        assert_eq!(tel.available_browser_slots, 0);

        let slot = BrowserSlotGuard::new(Arc::clone(&guard));
        let handle = tokio::spawn(async move {
            let _slot = slot;
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        tokio::task::yield_now().await;
        handle.abort();
        let _ = handle.await;

        assert_eq!(guard.in_flight_browser(), 0);
        let refreshed = guard.update_sample(sample, Instant::now());
        assert_eq!(refreshed.in_flight_browser, 0);
        assert_eq!(refreshed.available_browser_slots, 1);
    }
}
