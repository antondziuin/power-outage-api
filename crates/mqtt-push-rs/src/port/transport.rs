//! `PahoTransport` over rumqttc v5 (ADR-018): the broker connection of the service.
//!
//! As the original: MQTT 5 over TLS (at least 1.2, the host name checked, the CA file of
//! `mqtt_ca_file` or the system store), keepalive 30 s, the clean-start flag on the first
//! connection only, reconnection after 1, 2, 4, ... 60 s, readiness only after the SUBACK of the
//! control response subscription, QoS 1 publishes that succeed only on a PUBACK without a failure
//! reason, and Dynamic Security commands matched to their response by correlation id and
//! command. No broker response or payload is logged: control messages carry secrets.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use indexmap::{IndexMap, IndexSet};
use rumqttc::v5::mqttbytes::QoS;
use rumqttc::v5::mqttbytes::v5::{Packet, PubAckReason, SubscribeReasonCode};
use rumqttc::v5::{AsyncClient, Event, EventLoop, MqttOptions};
use rumqttc::{Outgoing, TlsConfiguration, Transport as Wire};
use tokio::sync::watch;
use tokio::time::Instant;

use super::api::{
    CONTROL_TOPIC, MqttSettings, Pending, PyError, PyValue, RESPONSE_TOPIC, Tokens, Transport,
    json, unavailable,
};

/// How long a publish waits for its PUBACK, and a command for its response (seconds).
pub const ACK_TIMEOUT: Duration = Duration::from_secs(10);
pub const KEEPALIVE: Duration = Duration::from_secs(30);
/// `reconnect_delay_set(1, 60)`.
pub const RECONNECT: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(60));
/// `max_queued_messages_set(32)`: requests waiting for the network loop.
const QUEUE: usize = 32;
/// Unsolicited publish results kept at most.
const RESULTS: usize = 64;
/// Control response payloads read at most.
const RESPONSE_LIMIT: usize = 65536;
static NULL: PyValue = PyValue::Null;

#[derive(Default)]
struct State {
    subscribing: bool,
    subscription: Option<u16>,
    /// A publish waits for the packet id the network loop gives it.
    waiting: bool,
    sent: Option<u16>,
    /// Publishes that timed out unacknowledged (a reconnection may send them again).
    unresolved: IndexSet<u16>,
    results: IndexMap<u16, bool>,
    /// correlation id -> (command, response)
    responses: HashMap<String, (PyValue, Option<PyValue>)>,
    disconnected: bool,
}

struct Shared {
    ready: AtomicBool,
    state: Mutex<State>,
    changed: watch::Sender<u64>,
}

impl Shared {
    fn update<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let out = f(&mut self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner));
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
        out
    }

    /// Waits until `f` gives a value or `deadline` passes.
    async fn until<R>(
        &self,
        deadline: Instant,
        mut f: impl FnMut(&mut State) -> Option<R>,
    ) -> Option<R> {
        let mut changes = self.changed.subscribe();
        loop {
            if let Some(found) = f(&mut self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner))
            {
                return Some(found);
            }
            match tokio::time::timeout_at(deadline, changes.changed()).await {
                Ok(Ok(())) => {}
                _ => return None,
            }
        }
    }

    /// `_on_message`: a Dynamic Security response for a pending command.
    fn on_message(&self, topic: &[u8], payload: &[u8]) {
        if topic != RESPONSE_TOPIC.as_bytes() || payload.len() > RESPONSE_LIMIT {
            return;
        }
        // ValueError, TypeError, AttributeError and RecursionError (a body nested past the JSON
        // limit) are ignored.
        let Ok(PyValue::Dict(ref body)) = py_codecs::json::loads_bytes(payload) else {
            return;
        };
        let responses = match body.get("responses") {
            None => return,
            Some(PyValue::List(items)) => items,
            Some(_) => return,
        };
        self.update(|state| {
            for response in responses.iter().take(100) {
                let PyValue::Dict(fields) = response else {
                    continue;
                };
                let Some(PyValue::Str(correlation)) = fields.get("correlationData") else {
                    continue;
                };
                if let Some((command, slot)) = state.responses.get_mut(correlation) {
                    let given = fields.get("command").unwrap_or(&NULL);
                    if py_ops::py_eq(given, command) {
                        *slot = Some(response.clone());
                    }
                }
            }
        });
    }
}

/// The TLS client configuration of `ssl.create_default_context(cafile=mqtt_ca_file or None)`
/// with TLS 1.2 or later and no ALPN.
pub fn tls_config(ca_file: &str) -> Result<rustls::ClientConfig, PyError> {
    if !ca_file.is_empty() {
        let context = py_ssl::default_context(Some(std::path::Path::new(ca_file)), None)?;
        let mut config = (*context.client_config()).clone();
        config.alpn_protocols.clear();
        return Ok(config);
    }
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| PyError::new("SSLError", e.to_string()))?;
    Ok(builder.with_root_certificates(roots).with_no_client_auth())
}

/// `PahoTransport(settings, namespace)` started (`connect_async` and `loop_start`).
pub struct BrokerTransport {
    client: AsyncClient,
    shared: Arc<Shared>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    serial: tokio::sync::Mutex<()>,
    tokens: Tokens,
    /// [`ACK_TIMEOUT`]; tests shorten it.
    pub timeout: Duration,
}

impl BrokerTransport {
    /// Connects in the background to `settings.host:port` over TLS, as client
    /// `dtek-api-<namespace>-<token_hex(6)>` (needs a tokio runtime).
    pub fn start(
        settings: &MqttSettings,
        namespace: &str,
        tokens: &Tokens,
    ) -> Result<Arc<Self>, PyError> {
        let tls = tls_config(&settings.ca_file)?;
        Self::start_with(settings, namespace, tokens, tls, ACK_TIMEOUT, RECONNECT)
    }

    /// [`BrokerTransport::start`] with the TLS configuration, the acknowledgment timeout and the
    /// reconnection delays given.
    pub fn start_with(
        settings: &MqttSettings,
        namespace: &str,
        tokens: &Tokens,
        tls: rustls::ClientConfig,
        timeout: Duration,
        reconnect: (Duration, Duration),
    ) -> Result<Arc<Self>, PyError> {
        let client_id = format!("dtek-api-{namespace}-{}", tokens(6)?);
        let port = u16::try_from(settings.port)
            .map_err(|_| PyError::new("OverflowError", "port must be 0-65535."))?;
        let mut options = MqttOptions::new(client_id, settings.host.clone(), port);
        options.set_credentials(settings.username.clone(), settings.password.clone());
        options.set_transport(Wire::tls_with_config(TlsConfiguration::Rustls(Arc::new(
            tls,
        ))));
        options.set_keep_alive(KEEPALIVE);
        options.set_clean_start(true);
        options.set_outgoing_inflight_upper_limit(8);
        let (client, events) = AsyncClient::new(options, QUEUE);
        let shared = Arc::new(Shared {
            ready: AtomicBool::new(false),
            state: Mutex::new(State::default()),
            changed: watch::channel(0).0,
        });
        let task = tokio::spawn(network_loop(
            events,
            client.clone(),
            Arc::clone(&shared),
            reconnect,
        ));
        Ok(Arc::new(BrokerTransport {
            client,
            shared,
            task: Mutex::new(Some(task)),
            serial: tokio::sync::Mutex::new(()),
            tokens: Arc::clone(tokens),
            timeout,
        }))
    }

    async fn send(&self, topic: &str, payload: Vec<u8>, retain: bool) -> Result<(), PyError> {
        if !self.shared.ready.load(Ordering::SeqCst) {
            return Err(unavailable("MQTT broker is unavailable"));
        }
        // paho raises ValueError for these topics before queueing anything.
        if topic.is_empty() || topic.contains(['+', '#']) || topic.len() > 65535 {
            return Err(unavailable("MQTT delivery failed"));
        }
        struct SendGuard<'a> {
            shared: &'a Shared,
            done: bool,
        }
        impl Drop for SendGuard<'_> {
            fn drop(&mut self) {
                if !self.done {
                    self.shared.update(|s| {
                        if let Some(pkid) = s.sent.take() {
                            s.unresolved.insert(pkid);
                            while s.unresolved.len() > RESULTS {
                                s.unresolved.shift_remove_index(0);
                            }
                        }
                        s.waiting = false;
                    });
                }
            }
        }
        let _serial = self.serial.lock().await;
        let deadline = Instant::now() + self.timeout;
        self.shared.update(|s| (s.waiting, s.sent) = (true, None));
        let mut guard = SendGuard {
            shared: &self.shared,
            done: false,
        };
        if self
            .client
            .try_publish(topic, QoS::AtLeastOnce, retain, payload)
            .is_err()
        {
            guard.done = true;
            self.shared.update(|s| s.waiting = false);
            return Err(unavailable("MQTT publish was not accepted"));
        }
        let pkid = self.shared.until(deadline, |s| s.sent).await;
        let accepted = match pkid {
            Some(pkid) => {
                self.shared
                    .until(deadline, |s| s.results.shift_remove(&pkid))
                    .await
            }
            None => None,
        };
        guard.done = true;
        if let (Some(pkid), None) = (pkid, accepted) {
            self.shared.update(|s| {
                s.unresolved.insert(pkid);
                while s.unresolved.len() > RESULTS {
                    s.unresolved.shift_remove_index(0);
                }
            });
        }
        self.shared.update(|s| s.waiting = false);
        match accepted {
            Some(true) => Ok(()),
            _ => Err(unavailable("MQTT delivery was not acknowledged")),
        }
    }

    async fn command(
        &self,
        command: &PyValue,
        allow_error: Option<&str>,
    ) -> Result<PyValue, PyError> {
        let correlation = (self.tokens)(16)?;
        let name = match command {
            PyValue::Dict(map) => map.get("command").cloned(),
            _ => None,
        };
        let name = name.ok_or_else(|| PyError::new("KeyError", "'command'"))?;
        let PyValue::Dict(fields) = command else {
            return Err(PyError::new("TypeError", "command"));
        };
        let mut fields = fields.clone();
        fields.insert("correlationData".into(), PyValue::Str(correlation.clone()));
        let commands = PyValue::List(vec![PyValue::Dict(fields)]);
        let body = PyValue::Dict(IndexMap::from([("commands".to_string(), commands)]));
        struct CorrelationGuard {
            shared: Arc<Shared>,
            correlation: String,
        }
        impl Drop for CorrelationGuard {
            fn drop(&mut self) {
                self.shared
                    .update(|s| s.responses.remove(&self.correlation));
            }
        }
        self.shared
            .update(|s| s.responses.insert(correlation.clone(), (name, None)));
        let _guard = CorrelationGuard {
            shared: Arc::clone(&self.shared),
            correlation: correlation.clone(),
        };
        self.send(CONTROL_TOPIC, json(&body).into_bytes(), false)
            .await?;
        let deadline = Instant::now() + self.timeout;
        let found = self.shared.until(deadline, |s| {
            s.responses.get(&correlation).and_then(|r| r.1.clone())
        });
        let response = found
            .await
            .ok_or_else(|| unavailable("MQTT configuration was not acknowledged"))?;
        let error = response.get("error");
        let allowed = allow_error.map_or(PyValue::Null, |e| PyValue::Str(e.to_string()));
        if py_ops::truthy(error) && !error.is_some_and(|e| py_ops::py_eq(e, &allowed)) {
            return Err(unavailable("MQTT broker rejected configuration"));
        }
        Ok(response)
    }

    #[cfg(test)]
    pub(crate) fn pending_response_count(&self) -> usize {
        self.shared
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .responses
            .len()
    }
}

impl Transport for BrokerTransport {
    fn connected(&self) -> bool {
        self.shared.ready.load(Ordering::SeqCst)
    }

    fn publish<'a>(
        &'a self,
        topic: &'a str,
        payload: &'a str,
        retain: bool,
    ) -> Pending<'a, Result<(), PyError>> {
        Box::pin(self.send(topic, payload.as_bytes().to_vec(), retain))
    }

    fn control<'a>(
        &'a self,
        command: &'a PyValue,
        allow_error: Option<&'a str>,
    ) -> Pending<'a, Result<PyValue, PyError>> {
        Box::pin(self.command(command, allow_error))
    }

    /// `stop()`: not ready, DISCONNECT when connected, then the network loop ends.
    fn stop(&self) -> Pending<'_, ()> {
        Box::pin(async move {
            self.shared.ready.store(false, Ordering::SeqCst);
            if self.client.try_disconnect().is_ok() {
                let deadline = Instant::now() + Duration::from_secs(1);
                self.shared
                    .until(deadline, |s| s.disconnected.then_some(()))
                    .await;
            }
            let task = self
                .task
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(task) = task {
                task.abort();
                let _ = task.await;
            }
        })
    }
}

/// paho's network thread: connect, read and write, and reconnect after a delay. rumqttc
/// resolves and connects inside `poll` when it has no connection (after an error, and at the
/// start), so the broker is checked with the outbound guard (net-guard, ADR-033 D18) before
/// each such poll; a refusal counts as a failed connection attempt.
async fn network_loop(
    mut events: EventLoop,
    client: AsyncClient,
    shared: Arc<Shared>,
    reconnect: (Duration, Duration),
) {
    let mut delay: Option<Duration> = None;
    let mut connected = false;
    loop {
        let (host, port) = events.options.broker_address();
        let polled = if connected || net_guard::check_host(&host, port).is_ok() {
            events.poll().await.map_err(Some)
        } else {
            Err(None)
        };
        connected = polled.is_ok();
        match polled {
            Ok(event) => {
                if let Event::Incoming(Packet::ConnAck(_)) = &event {
                    events.options.set_clean_start(false);
                }
                if on_event(&event, &client, &shared) {
                    delay = None;
                }
            }
            Err(error) => {
                shared.ready.store(false, Ordering::SeqCst);
                shared.update(|s| s.subscribing = false);
                if matches!(
                    error,
                    Some(rumqttc::v5::ConnectionError::ConnectionRefused(_))
                ) {
                    // The clean-start flag is sent on the first acknowledged connection only.
                    events.options.set_clean_start(false);
                }
                let next = delay.map_or(reconnect.0, |d| (d * 2).min(reconnect.1));
                delay = Some(next);
                tokio::time::sleep(next).await;
            }
        }
    }
}

fn on_event(event: &Event, client: &AsyncClient, shared: &Shared) -> bool {
    match event {
        Event::Incoming(Packet::ConnAck(ack)) => {
            // `_on_connect`: subscribe to the control responses; ready only on their SUBACK.
            shared.ready.store(false, Ordering::SeqCst);
            let queued = client
                .try_subscribe(RESPONSE_TOPIC, QoS::AtLeastOnce)
                .is_ok();
            let clean = !ack.session_present;
            shared.update(|s| {
                if clean {
                    s.unresolved.clear();
                }
                (s.subscribing, s.subscription) = (queued, None);
            });
            false
        }
        Event::Outgoing(Outgoing::Subscribe(pkid)) => {
            shared.update(|s| {
                if s.subscribing {
                    (s.subscribing, s.subscription) = (false, Some(*pkid));
                }
            });
            false
        }
        Event::Incoming(Packet::SubAck(ack)) => {
            let granted = !ack.return_codes.is_empty()
                && ack
                    .return_codes
                    .iter()
                    .all(|c| matches!(c, SubscribeReasonCode::Success(_)));
            let ours = shared.update(|s| s.subscription == Some(ack.pkid));
            if ours && granted {
                shared.ready.store(true, Ordering::SeqCst);
                return true;
            }
            false
        }
        Event::Outgoing(Outgoing::Publish(pkid)) => {
            shared.update(|s| {
                if s.waiting && s.sent.is_none() && !s.unresolved.contains(pkid) {
                    s.sent = Some(*pkid);
                }
            });
            false
        }
        Event::Incoming(Packet::PubAck(ack)) => {
            let accepted = matches!(
                ack.reason,
                PubAckReason::Success | PubAckReason::NoMatchingSubscribers
            );
            shared.update(|s| {
                s.unresolved.shift_remove(&ack.pkid);
                s.results.insert(ack.pkid, accepted);
                while s.results.len() > RESULTS {
                    s.results.shift_remove_index(0);
                }
            });
            false
        }
        Event::Incoming(Packet::Publish(publish)) => {
            shared.on_message(&publish.topic, &publish.payload);
            false
        }
        Event::Incoming(Packet::Disconnect(_)) => {
            shared.ready.store(false, Ordering::SeqCst);
            false
        }
        Event::Outgoing(Outgoing::Disconnect) => {
            shared.update(|s| s.disconnected = true);
            false
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    #[tokio::test]
    async fn cancelled_command_removes_pending_correlation_entry() {
        let mut options = MqttOptions::new("test-client", "127.0.0.1", 1883);
        options.set_keep_alive(KEEPALIVE);
        let (client, _events) = AsyncClient::new(options, QUEUE);
        let shared = Arc::new(Shared {
            ready: AtomicBool::new(true),
            state: Mutex::new(State::default()),
            changed: watch::channel(0).0,
        });
        let transport = BrokerTransport {
            client,
            shared,
            task: Mutex::new(None),
            serial: tokio::sync::Mutex::new(()),
            tokens: Arc::new(|_| Ok("corr-1234567890abcdef".to_string())),
            timeout: Duration::from_secs(10),
        };
        let command = PyValue::Dict(IndexMap::from([(
            "command".to_string(),
            PyValue::Str("listRoles".to_string()),
        )]));
        {
            let mut fut = Box::pin(transport.command(&command, None));
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
            assert_eq!(transport.pending_response_count(), 1);
            // Dropping `fut` cancels the in-flight command; Drop guard must clean up.
        }
        assert_eq!(transport.pending_response_count(), 0);
    }
}
