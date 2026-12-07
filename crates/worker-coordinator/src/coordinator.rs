use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use worker_protocol::{
    DEFAULT_HEARTBEAT_INTERVAL_SECS, JobOutcome, JobPayload, JobPriority, PROTOCOL_VERSION,
    PressureState, RejectReason, ServerToWorker, WorkerCapabilities, WorkerLimitsOverride,
    WorkerTelemetry, WorkerToServer,
};

use crate::auth::{AuthenticatedWorker, WorkerAuth};
use crate::config::WorkerServerConfig;

const OUTBOUND_QUEUE_CAP: usize = 64;
const BREAKER_FAIL_THRESHOLD: u32 = 3;
const BREAKER_COOLDOWN: Duration = Duration::from_secs(60);
const INTERACTIVE_MAX_AVG_LATENCY_MS: f64 = 4_500.0;

#[derive(Debug)]
pub struct CompletedJob {
    pub worker_id: String,
    pub outcome: JobOutcome,
    pub channel_used: String,
    pub proxy_country: Option<String>,
    pub elapsed_ms: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
}

#[derive(Debug)]
pub enum DispatchOutcome {
    Completed(Box<CompletedJob>),
    OverflowLocal(String),
}

struct PendingJob {
    worker_id: String,
    reply: oneshot::Sender<DispatchOutcome>,
}

struct WorkerRuntime {
    worker_id: String,
    conn_seq: u64,
    online: bool,
    peer_ip: String,
    version: String,
    arch: String,
    capabilities: WorkerCapabilities,
    telemetry: WorkerTelemetry,
    last_seen: Instant,
    connected_at: Option<i64>,
    last_seen_unix: Option<i64>,
    paused_override: bool,
    limits_override: Option<WorkerLimitsOverride>,
    reserved_slots: u32,
    tx: Option<mpsc::Sender<ServerToWorker>>,
    // Per-worker stats
    jobs_dispatched: u64,
    jobs_completed: u64,
    jobs_failed: u64,
    jobs_rejected_pressure: u64,
    jobs_rejected_busy: u64,
    avg_latency_ms: f64,
    consecutive_errors: u32,
    breaker_until: Option<Instant>,
    bytes_sent: u64,
    bytes_received: u64,
    last_error: Option<String>,
}

impl WorkerRuntime {
    fn effective_available_slots(&self) -> u32 {
        self.telemetry
            .available_browser_slots
            .saturating_sub(self.reserved_slots)
    }

    fn is_breaker_open(&self) -> bool {
        self.breaker_until
            .is_some_and(|until| Instant::now() < until)
    }

    fn is_eligible(&self, priority: JobPriority, stale_after: Duration) -> bool {
        if !self.online
            || self.tx.is_none()
            || self.paused_override
            || self.telemetry.paused
            || !self.capabilities.browser_cdp
            || self.last_seen.elapsed() > stale_after
            || self.is_breaker_open()
            || self.telemetry.pressure_state == PressureState::Shedding
            || self.effective_available_slots() == 0
        {
            return false;
        }
        match priority {
            JobPriority::Scheduled => true,
            JobPriority::Background => self.telemetry.pressure_state == PressureState::Ok,
            JobPriority::Interactive => {
                self.telemetry.pressure_state == PressureState::Ok
                    && (self.jobs_completed == 0
                        || self.avg_latency_ms < INTERACTIVE_MAX_AVG_LATENCY_MS)
            }
        }
    }

    fn has_potential_capacity(&self, stale_after: Duration) -> bool {
        self.online
            && self.tx.is_some()
            && !self.paused_override
            && !self.telemetry.paused
            && self.capabilities.browser_cdp
            && self.last_seen.elapsed() <= stale_after
            && !self.is_breaker_open()
            && self.telemetry.pressure_state != PressureState::Shedding
            && self.telemetry.max_browser_slots > 0
    }

    fn status_label(&self, stale_after: Duration) -> &'static str {
        if !self.online || self.last_seen.elapsed() > stale_after {
            "offline"
        } else if self.paused_override || self.telemetry.paused {
            "paused"
        } else if self.is_breaker_open() {
            "cooldown"
        } else {
            match self.telemetry.pressure_state {
                PressureState::Ok => "online",
                PressureState::Tight => "tight",
                PressureState::Shedding => "shedding",
            }
        }
    }
}

#[derive(Default)]
struct CoordinatorMetrics {
    total_dispatched: AtomicU64,
    total_completed: AtomicU64,
    total_overflowed_local: AtomicU64,
    total_rejected_pressure: AtomicU64,
    total_failed: AtomicU64,
}

pub struct WorkerCoordinator {
    config: WorkerServerConfig,
    auth: Arc<WorkerAuth>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    workers: Mutex<HashMap<String, WorkerRuntime>>,
    pending: Mutex<HashMap<String, PendingJob>>,
    slot_notify: Notify,
    metrics: CoordinatorMetrics,
    seq: AtomicU64,
    shutdown_tx: watch::Sender<bool>,
}

impl WorkerCoordinator {
    pub fn new(
        config: WorkerServerConfig,
        auth: Arc<WorkerAuth>,
        clock: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Arc<Self> {
        let (shutdown_tx, _) = watch::channel(false);
        Arc::new(Self {
            config,
            auth,
            clock,
            workers: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            slot_notify: Notify::new(),
            metrics: CoordinatorMetrics::default(),
            seq: AtomicU64::new(1),
            shutdown_tx,
        })
    }

    pub fn config(&self) -> &WorkerServerConfig {
        &self.config
    }

    pub fn auth(&self) -> &Arc<WorkerAuth> {
        &self.auth
    }

    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        // Fail any still-pending jobs immediately as local overflow.
        let drained: Vec<PendingJob> = {
            let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, v)| v).collect()
        };
        for job in drained {
            let _ = job.reply.send(DispatchOutcome::OverflowLocal(
                "coordinator shutting down".into(),
            ));
        }
    }

    fn next_job_id(&self) -> String {
        let mut rnd = [0u8; 6];
        let _ = getrandom::fill(&mut rnd);
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        format!(
            "j{n}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            rnd[0], rnd[1], rnd[2], rnd[3], rnd[4], rnd[5]
        )
    }

    fn stale_after(&self) -> Duration {
        Duration::from_secs(self.config.heartbeat_stale_secs)
    }

    /// Serves an already-authenticated WebSocket connection from a remote worker.
    pub async fn handle_connection<S>(
        self: &Arc<Self>,
        mut ws: WebSocketStream<S>,
        identity: AuthenticatedWorker,
        peer_ip: String,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        // First message must be Hello within 10s.
        let hello = match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
            Ok(Some(Ok(Message::Text(txt)))) => serde_json::from_str::<WorkerToServer>(&txt).ok(),
            _ => None,
        };
        let Some(WorkerToServer::Hello {
            protocol_version,
            worker_id,
            version,
            arch,
            capabilities,
            telemetry,
        }) = hello
        else {
            log::warn!(target: "dtek.workers", "worker from {peer_ip} did not send valid Hello");
            let _ = ws.close(None).await;
            return;
        };
        if protocol_version != PROTOCOL_VERSION {
            log::warn!(
                target: "dtek.workers",
                "worker '{worker_id}' protocol version mismatch: {protocol_version} != {PROTOCOL_VERSION}"
            );
            let _ = ws.close(None).await;
            return;
        }
        let worker_id = worker_id.trim().to_string();
        if worker_id.is_empty() || worker_id.len() > 64 {
            let _ = ws.close(None).await;
            return;
        }
        if let Some(bound) = identity.bound_worker_id.as_deref()
            && bound != worker_id
        {
            log::warn!(
                target: "dtek.workers",
                "worker token bound to '{bound}' attempted Hello as '{worker_id}'"
            );
            let _ = ws.close(None).await;
            return;
        }

        let (tx, mut rx) = mpsc::channel::<ServerToWorker>(OUTBOUND_QUEUE_CAP);
        let conn_seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let now_unix = (self.clock)();
        let assigned_limits = {
            let mut map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            let prev = map.get(&worker_id);
            let paused_override = prev.is_some_and(|p| p.paused_override);
            let limits_override = prev
                .and_then(|p| p.limits_override.clone())
                .or_else(|| identity.limits.clone());
            let jobs_dispatched = prev.map_or(0, |p| p.jobs_dispatched);
            let jobs_completed = prev.map_or(0, |p| p.jobs_completed);
            let jobs_failed = prev.map_or(0, |p| p.jobs_failed);
            let jobs_rejected_pressure = prev.map_or(0, |p| p.jobs_rejected_pressure);
            let jobs_rejected_busy = prev.map_or(0, |p| p.jobs_rejected_busy);
            let avg_latency_ms = prev.map_or(0.0, |p| p.avg_latency_ms);
            let bytes_sent = prev.map_or(0, |p| p.bytes_sent);
            let bytes_received = prev.map_or(0, |p| p.bytes_received);
            map.insert(
                worker_id.clone(),
                WorkerRuntime {
                    worker_id: worker_id.clone(),
                    conn_seq,
                    online: true,
                    peer_ip: peer_ip.clone(),
                    version: version.clone(),
                    arch: arch.clone(),
                    capabilities,
                    telemetry,
                    last_seen: Instant::now(),
                    connected_at: Some(now_unix),
                    last_seen_unix: Some(now_unix),
                    paused_override,
                    limits_override: limits_override.clone(),
                    reserved_slots: 0,
                    tx: Some(tx),
                    jobs_dispatched,
                    jobs_completed,
                    jobs_failed,
                    jobs_rejected_pressure,
                    jobs_rejected_busy,
                    avg_latency_ms,
                    consecutive_errors: 0,
                    breaker_until: None,
                    bytes_sent,
                    bytes_received,
                    last_error: None,
                },
            );
            limits_override
        };

        log::info!(
            target: "dtek.workers",
            "worker '{worker_id}' connected (v{version}, {arch}, peer={peer_ip})"
        );
        self.slot_notify.notify_waiters();

        let welcome = ServerToWorker::Welcome {
            protocol_version: PROTOCOL_VERSION,
            heartbeat_interval_secs: DEFAULT_HEARTBEAT_INTERVAL_SECS,
            assigned_limits,
        };
        if let Ok(txt) = serde_json::to_string(&welcome)
            && ws.send(Message::Text(txt.into())).await.is_err()
        {
            self.mark_disconnected(&worker_id, conn_seq);
            return;
        }

        let mut shutdown_rx = self.shutdown_tx.subscribe();
        let mut ping_interval = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(15),
            Duration::from_secs(15),
        );
        ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let stale_limit = self.stale_after();

        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        let _ = ws.close(None).await;
                        break;
                    }
                }
                _ = ping_interval.tick() => {
                    let stale = {
                        let map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
                        map.get(&worker_id)
                            .is_some_and(|w| w.conn_seq == conn_seq && w.last_seen.elapsed() > stale_limit)
                    };
                    if stale {
                        log::warn!(target: "dtek.workers", "worker '{worker_id}' heartbeat timed out");
                        let _ = ws.close(None).await;
                        break;
                    }
                    if ws.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
                outbound = rx.recv() => {
                    match outbound {
                        Some(msg) => {
                            if let Ok(txt) = serde_json::to_string(&msg)
                                && ws.send(Message::Text(txt.into())).await.is_err()
                            {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                inbound = ws.next() => {
                    match inbound {
                        Some(Ok(Message::Text(txt))) => {
                            match serde_json::from_str::<WorkerToServer>(&txt) {
                                Ok(msg) => self.handle_worker_message(&worker_id, conn_seq, msg),
                                Err(e) => {
                                    log::warn!(target: "dtek.workers", "invalid message from '{worker_id}': {e}");
                                }
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            self.touch_worker(&worker_id, conn_seq);
                            if ws.send(Message::Pong(payload)).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Pong(_))) => {
                            self.touch_worker(&worker_id, conn_seq);
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Err(e)) => {
                            log::debug!(target: "dtek.workers", "ws read error for '{worker_id}': {e}");
                            break;
                        }
                        Some(Ok(_)) => {}
                    }
                }
            }
        }

        self.mark_disconnected(&worker_id, conn_seq);
        log::info!(target: "dtek.workers", "worker '{worker_id}' disconnected");
    }

    fn touch_worker(&self, worker_id: &str, conn_seq: u64) {
        let now_unix = (self.clock)();
        let mut map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = map.get_mut(worker_id)
            && w.conn_seq == conn_seq
        {
            w.last_seen = Instant::now();
            w.last_seen_unix = Some(now_unix);
        }
    }

    fn handle_worker_message(&self, worker_id: &str, conn_seq: u64, msg: WorkerToServer) {
        let now_unix = (self.clock)();
        match msg {
            WorkerToServer::Heartbeat { telemetry }
            | WorkerToServer::CapacityUpdate { telemetry } => {
                let notify = {
                    let mut map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(w) = map.get_mut(worker_id)
                        && w.conn_seq == conn_seq
                    {
                        w.last_seen = Instant::now();
                        w.last_seen_unix = Some(now_unix);
                        w.telemetry = telemetry;
                        w.effective_available_slots() > 0
                            && w.telemetry.pressure_state != PressureState::Shedding
                    } else {
                        false
                    }
                };
                if notify {
                    self.slot_notify.notify_waiters();
                }
            }
            WorkerToServer::JobAccepted { .. } => {
                self.touch_worker(worker_id, conn_seq);
            }
            WorkerToServer::JobRejected {
                job_id,
                reason,
                telemetry,
            } => {
                {
                    let mut map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(w) = map.get_mut(worker_id)
                        && w.conn_seq == conn_seq
                    {
                        w.last_seen = Instant::now();
                        w.last_seen_unix = Some(now_unix);
                        w.reserved_slots = w.reserved_slots.saturating_sub(1);
                        w.telemetry = telemetry;
                        match reason {
                            RejectReason::MemoryPressure | RejectReason::SwapGuard => {
                                w.jobs_rejected_pressure += 1;
                                self.metrics
                                    .total_rejected_pressure
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                            _ => {
                                w.jobs_rejected_busy += 1;
                            }
                        }
                    }
                }
                let pending = self
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&job_id);
                if let Some(p) = pending {
                    let _ = p.reply.send(DispatchOutcome::OverflowLocal(format!(
                        "worker '{worker_id}' rejected job ({reason:?})"
                    )));
                }
            }
            WorkerToServer::JobResult {
                job_id,
                outcome,
                channel_used,
                proxy_country,
                elapsed_ms,
                bytes_sent,
                bytes_received,
                telemetry,
            } => {
                let is_ok = !matches!(outcome, JobOutcome::Error { .. });
                let err_text = match &outcome {
                    JobOutcome::Error { message, .. } => Some(message.clone()),
                    _ => None,
                };
                {
                    let mut map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(w) = map.get_mut(worker_id)
                        && w.conn_seq == conn_seq
                    {
                        w.last_seen = Instant::now();
                        w.last_seen_unix = Some(now_unix);
                        w.reserved_slots = w.reserved_slots.saturating_sub(1);
                        w.telemetry = telemetry;
                        w.bytes_sent = w.bytes_sent.saturating_add(bytes_sent);
                        w.bytes_received = w.bytes_received.saturating_add(bytes_received);
                        if is_ok {
                            w.jobs_completed += 1;
                            w.consecutive_errors = 0;
                            w.breaker_until = None;
                            w.last_error = None;
                            w.avg_latency_ms = if w.avg_latency_ms == 0.0 {
                                elapsed_ms as f64
                            } else {
                                w.avg_latency_ms * 0.7 + (elapsed_ms as f64) * 0.3
                            };
                        } else {
                            w.jobs_failed += 1;
                            w.consecutive_errors += 1;
                            w.last_error = err_text;
                            if w.consecutive_errors >= BREAKER_FAIL_THRESHOLD {
                                w.breaker_until = Some(Instant::now() + BREAKER_COOLDOWN);
                                log::warn!(
                                    target: "dtek.workers",
                                    "worker '{worker_id}' tripped circuit breaker for {}s",
                                    BREAKER_COOLDOWN.as_secs()
                                );
                            }
                        }
                    }
                }
                if is_ok {
                    self.metrics.total_completed.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.metrics.total_failed.fetch_add(1, Ordering::Relaxed);
                }
                self.slot_notify.notify_waiters();
                let pending = self
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&job_id);
                if let Some(p) = pending {
                    let _ = p
                        .reply
                        .send(DispatchOutcome::Completed(Box::new(CompletedJob {
                            worker_id: worker_id.to_string(),
                            outcome,
                            channel_used,
                            proxy_country,
                            elapsed_ms,
                            bytes_sent,
                            bytes_received,
                        })));
                }
            }
            WorkerToServer::Hello { .. } => {}
        }
    }

    fn mark_disconnected(&self, worker_id: &str, conn_seq: u64) {
        let should_drain = {
            let mut map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(w) = map.get_mut(worker_id)
                && w.conn_seq == conn_seq
            {
                w.online = false;
                w.tx = None;
                w.reserved_slots = 0;
                true
            } else {
                false
            }
        };
        if !should_drain {
            return;
        }
        let orphaned: Vec<PendingJob> = {
            let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            let ids: Vec<String> = map
                .iter()
                .filter(|(_, p)| p.worker_id == worker_id)
                .map(|(k, _)| k.clone())
                .collect();
            ids.into_iter().filter_map(|id| map.remove(&id)).collect()
        };
        for p in orphaned {
            let _ = p.reply.send(DispatchOutcome::OverflowLocal(format!(
                "worker '{worker_id}' disconnected mid-job"
            )));
        }
    }

    fn try_reserve_worker(
        &self,
        priority: JobPriority,
    ) -> Option<(String, mpsc::Sender<ServerToWorker>)> {
        let stale = self.stale_after();
        let mut map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        let chosen_id = map
            .values()
            .filter(|w| w.is_eligible(priority, stale))
            .max_by(|a, b| {
                // Prefer Ok over Tight, lowest swap, most available RAM, fewest in-flight.
                let pa = i32::from(a.telemetry.pressure_state == PressureState::Ok);
                let pb = i32::from(b.telemetry.pressure_state == PressureState::Ok);
                pa.cmp(&pb)
                    .then_with(|| b.telemetry.swap_used_mb.cmp(&a.telemetry.swap_used_mb))
                    .then_with(|| {
                        a.telemetry
                            .mem_available_mb
                            .cmp(&b.telemetry.mem_available_mb)
                    })
                    .then_with(|| {
                        b.telemetry
                            .in_flight_browser
                            .cmp(&a.telemetry.in_flight_browser)
                    })
            })
            .map(|w| w.worker_id.clone())?;
        let w = map.get_mut(&chosen_id)?;
        let tx = w.tx.clone()?;
        w.reserved_slots = w.reserved_slots.saturating_add(1);
        w.jobs_dispatched += 1;
        Some((chosen_id, tx))
    }

    fn any_potential_worker(&self) -> bool {
        let stale = self.stale_after();
        let map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        map.values().any(|w| w.has_potential_capacity(stale))
    }

    /// Dispatches a browser job to the best healthy remote worker, or returns
    /// `DispatchOutcome::OverflowLocal` when no memory-safe remote slot is available.
    pub async fn dispatch(
        &self,
        priority: JobPriority,
        timeout_ms: u64,
        payload: JobPayload,
    ) -> DispatchOutcome {
        if !self.config.enabled {
            return DispatchOutcome::OverflowLocal("remote workers disabled".into());
        }

        let mut reserved = self.try_reserve_worker(priority);
        if reserved.is_none()
            && priority == JobPriority::Scheduled
            && self.config.scheduled_wait_ms > 0
            && self.any_potential_worker()
        {
            let notified = self.slot_notify.notified();
            let _ = tokio::time::timeout(
                Duration::from_millis(self.config.scheduled_wait_ms),
                notified,
            )
            .await;
            reserved = self.try_reserve_worker(priority);
        }

        let Some((worker_id, tx)) = reserved else {
            self.metrics
                .total_overflowed_local
                .fetch_add(1, Ordering::Relaxed);
            return DispatchOutcome::OverflowLocal("no remote worker slot available".into());
        };

        let job_id = self.next_job_id();
        let (reply_tx, reply_rx) = oneshot::channel();
        {
            let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(
                job_id.clone(),
                PendingJob {
                    worker_id: worker_id.clone(),
                    reply: reply_tx,
                },
            );
        }

        let msg = ServerToWorker::JobDispatch {
            job_id: job_id.clone(),
            priority,
            timeout_ms,
            job: payload,
        };
        if tx.try_send(msg).is_err() {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&job_id);
            self.release_reservation(&worker_id);
            self.metrics
                .total_overflowed_local
                .fetch_add(1, Ordering::Relaxed);
            return DispatchOutcome::OverflowLocal(format!(
                "worker '{worker_id}' outbound queue full"
            ));
        }

        self.metrics
            .total_dispatched
            .fetch_add(1, Ordering::Relaxed);

        let wait_limit = Duration::from_millis(timeout_ms.saturating_add(3_000));
        match tokio::time::timeout(wait_limit, reply_rx).await {
            Ok(Ok(outcome)) => {
                if matches!(outcome, DispatchOutcome::OverflowLocal(_)) {
                    self.metrics
                        .total_overflowed_local
                        .fetch_add(1, Ordering::Relaxed);
                }
                outcome
            }
            Ok(Err(_)) => {
                self.release_reservation(&worker_id);
                self.metrics
                    .total_overflowed_local
                    .fetch_add(1, Ordering::Relaxed);
                DispatchOutcome::OverflowLocal(format!(
                    "worker '{worker_id}' dropped reply channel"
                ))
            }
            Err(_) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&job_id);
                self.release_reservation(&worker_id);
                let _ = tx.try_send(ServerToWorker::JobCancel { job_id });
                self.record_timeout(&worker_id);
                self.metrics
                    .total_overflowed_local
                    .fetch_add(1, Ordering::Relaxed);
                DispatchOutcome::OverflowLocal(format!(
                    "worker '{worker_id}' timed out after {timeout_ms}ms"
                ))
            }
        }
    }

    fn release_reservation(&self, worker_id: &str) {
        let mut map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = map.get_mut(worker_id) {
            w.reserved_slots = w.reserved_slots.saturating_sub(1);
        }
    }

    fn record_timeout(&self, worker_id: &str) {
        let mut map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = map.get_mut(worker_id) {
            w.jobs_failed += 1;
            w.consecutive_errors += 1;
            w.last_error = Some("job timeout".to_string());
            if w.consecutive_errors >= BREAKER_FAIL_THRESHOLD {
                w.breaker_until = Some(Instant::now() + BREAKER_COOLDOWN);
            }
        }
    }

    /// Sends runtime control commands (pause/resume, limits, browser recycle) to a worker.
    pub fn control_worker(
        &self,
        worker_id: &str,
        paused: Option<bool>,
        limits: Option<WorkerLimitsOverride>,
        recycle_browser: bool,
    ) -> Result<Value, String> {
        let (tx, online) = {
            let mut map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            let Some(w) = map.get_mut(worker_id) else {
                return Err(format!("worker '{worker_id}' not found"));
            };
            if let Some(p) = paused {
                w.paused_override = p;
                w.telemetry.paused = p;
                if !p {
                    w.breaker_until = None;
                    w.consecutive_errors = 0;
                }
            }
            if let Some(lim) = limits.clone() {
                w.limits_override = Some(lim);
            }
            (w.tx.clone(), w.online)
        };
        if let Some(tx) = tx {
            let _ = tx.try_send(ServerToWorker::Control {
                paused,
                limits,
                recycle_browser,
            });
        }
        self.slot_notify.notify_waiters();
        Ok(json!({
            "ok": true,
            "worker_id": worker_id,
            "online": online,
            "paused": paused,
            "recycle_browser": recycle_browser,
        }))
    }

    pub fn status_json(&self, local_browser_running: bool) -> Value {
        let stale = self.stale_after();
        let map = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        let mut workers: Vec<Value> = map
            .values()
            .map(|w| {
                let status = w.status_label(stale);
                json!({
                    "worker_id": w.worker_id,
                    "status": status,
                    "online": w.online && w.last_seen.elapsed() <= stale,
                    "peer_ip": w.peer_ip,
                    "version": w.version,
                    "arch": w.arch,
                    "connected_at": w.connected_at,
                    "last_seen_at": w.last_seen_unix,
                    "last_seen_ago_secs": w.last_seen.elapsed().as_secs(),
                    "paused": w.paused_override || w.telemetry.paused,
                    "breaker_open": w.is_breaker_open(),
                    "capabilities": w.capabilities,
                    "telemetry": w.telemetry,
                    "limits_override": w.limits_override,
                    "stats": {
                        "jobs_dispatched": w.jobs_dispatched,
                        "jobs_completed": w.jobs_completed,
                        "jobs_failed": w.jobs_failed,
                        "jobs_rejected_pressure": w.jobs_rejected_pressure,
                        "jobs_rejected_busy": w.jobs_rejected_busy,
                        "avg_latency_ms": w.avg_latency_ms.round() as u64,
                        "bytes_sent": w.bytes_sent,
                        "bytes_received": w.bytes_received,
                    },
                    "last_error": w.last_error,
                })
            })
            .collect();
        workers.sort_by(|a, b| a["worker_id"].as_str().cmp(&b["worker_id"].as_str()));

        let online_count = workers
            .iter()
            .filter(|w| w["online"].as_bool() == Some(true))
            .count();

        json!({
            "enabled": self.config.enabled,
            "auth_configured": self.auth.is_configured(),
            "local_fallback": self.config.local_fallback,
            "local_browser_running": local_browser_running,
            "online_workers": online_count,
            "total_workers": workers.len(),
            "metrics": {
                "total_dispatched": self.metrics.total_dispatched.load(Ordering::Relaxed),
                "total_completed": self.metrics.total_completed.load(Ordering::Relaxed),
                "total_overflowed_local": self.metrics.total_overflowed_local.load(Ordering::Relaxed),
                "total_rejected_pressure": self.metrics.total_rejected_pressure.load(Ordering::Relaxed),
                "total_failed": self.metrics.total_failed.load(Ordering::Relaxed),
            },
            "workers": workers,
        })
    }
}
