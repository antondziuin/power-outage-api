//! The CDP connection: JSON messages over the browser's DevTools WebSocket, with flat sessions
//! (`sessionId` on each message). Replies are routed to their caller by `id`, events to the
//! listener of their session; events of a session nobody listens to yet are kept until a
//! listener comes, so none is lost between `Target.attachToTarget` and the listener.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::{IntoClientRequest, uri_mode};
use tokio_tungstenite::tungstenite::error::{Error as WsError, UrlError};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::stream::Mode;

use crate::error::Error;

/// Maximum CDP WebSocket message and frame size (64 MiB).
pub const MAX_WS_MESSAGE_BYTES: usize = 64 << 20;
/// Maximum buffered outgoing CDP commands awaiting socket write.
const MAX_OUTGOING_MESSAGES: usize = 1024;
/// Maximum buffered incoming events per active session listener.
const MAX_LISTENER_EVENTS: usize = 4096;
/// Maximum buffered unclaimed events per unattached session before dropping oldest.
const MAX_UNCLAIMED_EVENTS_PER_SESSION: usize = 1024;
/// Maximum distinct unattached sessions tracked in `unclaimed`.
const MAX_UNCLAIMED_SESSIONS: usize = 256;

/// Which way a message went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Sent,
    Received,
}

/// Sees every CDP message as it is sent or received (the raw JSON text).
pub type MessageLog = Arc<dyn Fn(Direction, &str) + Send + Sync>;

/// One CDP event.
#[derive(Clone, Debug)]
pub struct Event {
    pub method: String,
    pub params: Value,
    /// `None` for the browser's own session.
    pub session_id: Option<String>,
}

type Reply = Result<Value, Error>;

#[derive(Default)]
struct Routes {
    pending: HashMap<u64, (String, oneshot::Sender<Reply>)>,
    listeners: HashMap<String, mpsc::Sender<Event>>,
    unclaimed: HashMap<String, VecDeque<Event>>,
}

/// A connection to one browser.
pub struct Connection {
    routes: Mutex<Routes>,
    out: mpsc::Sender<String>,
    next_id: AtomicU64,
    closed: AtomicBool,
    closed_tx: watch::Sender<bool>,
    log: Option<MessageLog>,
}

/// Removes an in-flight request from `Routes::pending` if the caller's `send()` future is
/// cancelled or dropped before a reply arrives.
struct PendingGuard<'a> {
    routes: &'a Mutex<Routes>,
    id: u64,
    armed: bool,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            lock(self.routes).pending.remove(&self.id);
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `tokio_tungstenite::connect_async_with_config(ws_url, Some(config), false)` of 0.29 built
/// without TLS, step by step: the request, the host and port, the TCP connection (here through
/// the outbound guard, net-guard, ADR-033 D18), the scheme check and the handshake.
async fn open(
    ws_url: &str,
    config: WebSocketConfig,
) -> Result<WebSocketStream<TcpStream>, WsError> {
    let request = ws_url.into_client_request()?;
    let uri = request.uri();
    let host = uri.host().ok_or(WsError::Url(UrlError::NoHostName))?;
    let default_port = match uri.scheme_str() {
        Some("wss") => Some(443),
        Some("ws") => Some(80),
        _ => None,
    };
    let port = uri
        .port_u16()
        .or(default_port)
        .ok_or(WsError::Url(UrlError::UnsupportedUrlScheme))?;
    // tokio-tungstenite connects to "{host}:{port}", where an IPv6 host keeps its brackets.
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
    let socket = net_guard::connect_host(bare.unwrap_or(host), port)
        .await
        .map_err(WsError::Io)?;
    if let Mode::Tls = uri_mode(request.uri())? {
        return Err(WsError::Url(UrlError::TlsFeatureNotEnabled));
    }
    let (ws, _) =
        tokio_tungstenite::client_async_with_config(request, socket, Some(config)).await?;
    Ok(ws)
}

/// The key of the browser's own session in the routing tables.
const ROOT: &str = "";

impl Connection {
    /// Connects to `ws_url` (`ws://127.0.0.1:<port>/devtools/browser/<id>`).
    pub async fn connect(ws_url: &str, log: Option<MessageLog>) -> Result<Arc<Self>, Error> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_WS_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_WS_MESSAGE_BYTES));
        let ws = open(ws_url, config)
            .await
            .map_err(|e| Error::plain(format!("WebSocket error: {e}")))?;
        let (mut sink, mut stream) = ws.split();
        let (out, mut rx) = mpsc::channel::<String>(MAX_OUTGOING_MESSAGES);
        let (closed_tx, _) = watch::channel(false);
        let conn = Arc::new(Connection {
            routes: Mutex::new(Routes::default()),
            out,
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            closed_tx,
            log,
        });
        let mut writer_closed = conn.closed_tx.subscribe();
        tokio::spawn(async move {
            loop {
                let text = tokio::select! {
                    biased;
                    () = async { let _ = writer_closed.wait_for(|closed| *closed).await; } => break,
                    text = rx.recv() => match text {
                        Some(text) => text,
                        None => break,
                    }
                };
                if sink.send(Message::text(text)).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        let reader = Arc::downgrade(&conn);
        let mut reader_closed = conn.closed_tx.subscribe();
        tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    biased;
                    () = async { let _ = reader_closed.wait_for(|closed| *closed).await; } => break,
                    msg = stream.next() => match msg {
                        Some(msg) => msg,
                        None => break,
                    }
                };
                let Some(conn) = reader.upgrade() else {
                    return;
                };
                match message {
                    Ok(Message::Text(text)) => conn.dispatch(text.as_str()),
                    Ok(Message::Binary(bytes)) => {
                        conn.dispatch(&String::from_utf8_lossy(&bytes));
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            if let Some(conn) = reader.upgrade() {
                conn.shut();
            }
        });
        Ok(conn)
    }

    fn dispatch(&self, text: &str) {
        if let Some(log) = &self.log {
            log(Direction::Received, text);
        }
        // Fast-path drop of high-volume `Network.*` CDP events before full JSON DOM allocation:
        // Chromium emits `{"method":"Network...."` (optionally with `"sessionId":...` and never
        // with a top-level `"id"`). No listener consumes `Network.*` events.
        let trimmed = text.trim_start();
        if trimmed.starts_with("{\"method\":\"Network.")
            || (trimmed.starts_with("{\"sessionId\":")
                && trimmed.contains("\"method\":\"Network.")
                && !trimmed.starts_with("{\"id\":"))
        {
            return;
        }
        let Ok(Value::Object(mut message)) = serde_json::from_str::<Value>(text) else {
            return;
        };
        if let Some(id) = message.get("id").and_then(Value::as_u64) {
            let Some((method, reply)) = lock(&self.routes).pending.remove(&id) else {
                return;
            };
            let result = match message.remove("error") {
                Some(error) => Err(Error::protocol(
                    &method,
                    error.get("message").and_then(Value::as_str).unwrap_or(""),
                )),
                None => Ok(message.remove("result").unwrap_or_else(|| json!({}))),
            };
            let _ = reply.send(result);
            return;
        }
        let Some(Value::String(method)) = message.remove("method") else {
            return;
        };
        // `Network.enable` is sent only so Chromium honors `Fetch.enable` and
        // `Network.setBlockedURLs`; no listener consumes `Network.*` events, and dropping them
        // before allocation keeps high-volume resource chatter from overflowing session queues
        // and displacing `Fetch.*`, `Page.*`, or `Target.*` control events.
        if method.starts_with("Network.") {
            return;
        }
        let session_id = match message.remove("sessionId") {
            Some(Value::String(s)) => Some(s),
            _ => None,
        };
        let event = Event {
            method,
            params: message.remove("params").unwrap_or_else(|| json!({})),
            session_id: session_id.clone(),
        };
        let key = session_id.unwrap_or_default();
        let mut routes = lock(&self.routes);
        if event.method == "Target.detachedFromTarget"
            && let Some(gone) = event.params.get("sessionId").and_then(Value::as_str)
        {
            routes.unclaimed.remove(gone);
        }
        match routes.listeners.get(&key) {
            Some(listener) => match listener.try_send(event) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    routes.listeners.remove(&key);
                }
                Err(mpsc::error::TrySendError::Full(dropped)) => {
                    log::debug!(
                        "cdp listener queue full for session '{}'; dropping {}",
                        key,
                        dropped.method
                    );
                }
            },
            None if key != ROOT
                && (routes.unclaimed.contains_key(&key)
                    || routes.unclaimed.len() < MAX_UNCLAIMED_SESSIONS) =>
            {
                let queue = routes.unclaimed.entry(key).or_default();
                if queue.len() >= MAX_UNCLAIMED_EVENTS_PER_SESSION {
                    let _ = queue.pop_front();
                }
                queue.push_back(event);
            }
            None => {}
        }
    }

    /// Fails every pending call and ends every listener: the browser is gone.
    pub(crate) fn shut(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let mut routes = lock(&self.routes);
        for (_, (_, reply)) in routes.pending.drain() {
            let _ = reply.send(Err(Error::closed()));
        }
        routes.listeners.clear();
        routes.unclaimed.clear();
        drop(routes);
        self.closed_tx.send_replace(true);
    }

    /// Sends `method` with `params` on `session` (`None`: the browser's session) and waits for
    /// its reply. A protocol error is `Protocol error ({method}): {message}`.
    pub async fn send(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, Error> {
        if self.is_closed() {
            return Err(Error::closed());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let mut message = json!({"id": id, "method": method});
        if !params.as_object().is_some_and(serde_json::Map::is_empty) {
            message["params"] = params;
        }
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        let text = message.to_string();
        let (tx, rx) = oneshot::channel();
        {
            let mut routes = lock(&self.routes);
            if self.is_closed() {
                return Err(Error::closed());
            }
            routes.pending.insert(id, (method.to_string(), tx));
        }
        let mut guard = PendingGuard {
            routes: &self.routes,
            id,
            armed: true,
        };
        if let Some(log) = &self.log {
            log(Direction::Sent, &text);
        }
        if self.out.send(text).await.is_err() {
            return Err(Error::closed());
        }
        let reply = rx.await.unwrap_or_else(|_| Err(Error::closed()));
        guard.armed = false;
        reply
    }

    /// The events of `session` (`""`: the browser's own), starting with those that came before.
    pub fn listen(&self, session: &str) -> mpsc::Receiver<Event> {
        let (tx, rx) = mpsc::channel(MAX_LISTENER_EVENTS);
        let mut routes = lock(&self.routes);
        if !self.is_closed() {
            for event in routes.unclaimed.remove(session).unwrap_or_default() {
                let _ = tx.try_send(event);
            }
            routes.listeners.insert(session.to_string(), tx);
        }
        rx
    }

    /// Stops routing the events of `session`.
    pub fn forget(&self, session: &str) {
        let mut routes = lock(&self.routes);
        routes.listeners.remove(session);
        routes.unclaimed.remove(session);
    }

    /// Whether the connection is gone.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Waits until the connection is gone.
    pub async fn closed(&self) {
        let mut rx = self.closed_tx.subscribe();
        let _ = rx.wait_for(|closed| *closed).await;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::net::TcpListener;

    use super::*;

    async fn silent_ws_server() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let task = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            while let Some(Ok(msg)) = ws.next().await {
                if msg.is_close() {
                    break;
                }
            }
        });
        (format!("ws://127.0.0.1:{port}/devtools/browser/test"), task)
    }

    #[tokio::test]
    async fn cancelled_send_cleans_up_pending_and_shut_wakes_waiters() {
        let (url, server) = silent_ws_server().await;
        let conn = Connection::connect(&url, None).await.expect("connect");

        let timed_out = tokio::time::timeout(
            Duration::from_millis(40),
            conn.send(None, "Browser.getVersion", json!({})),
        )
        .await;
        assert!(timed_out.is_err());
        assert_eq!(
            lock(&conn.routes).pending.len(),
            0,
            "cancelled send() must remove its pending entry immediately"
        );

        let conn_for_shut = conn.clone();
        let waiter = tokio::spawn(async move {
            conn_for_shut
                .send(None, "Browser.getVersion", json!({}))
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(lock(&conn.routes).pending.len(), 1);

        conn.shut();
        let err = waiter.await.expect("join").unwrap_err();
        assert_eq!(err.class, "TargetClosedError");
        assert!(conn.is_closed());
        assert_eq!(lock(&conn.routes).pending.len(), 0);

        server.abort();
    }

    #[tokio::test]
    async fn unclaimed_events_and_sessions_are_bounded() {
        let (url, server) = silent_ws_server().await;
        let conn = Connection::connect(&url, None).await.expect("connect");

        for i in 0..(MAX_UNCLAIMED_EVENTS_PER_SESSION + 200) {
            let payload = json!({
                "method": "Page.frameNavigated",
                "sessionId": "sess-0",
                "params": { "seq": i }
            })
            .to_string();
            conn.dispatch(&payload);
        }
        {
            let routes = lock(&conn.routes);
            let q = routes.unclaimed.get("sess-0").expect("queue");
            assert_eq!(q.len(), MAX_UNCLAIMED_EVENTS_PER_SESSION);
            assert_eq!(q.front().expect("front").params["seq"], json!(200));
            assert_eq!(
                q.back().expect("back").params["seq"],
                json!(MAX_UNCLAIMED_EVENTS_PER_SESSION + 199)
            );
        }

        for i in 1..(MAX_UNCLAIMED_SESSIONS + 50) {
            let payload = json!({
                "method": "Page.loadEventFired",
                "sessionId": format!("sess-{i}"),
                "params": {}
            })
            .to_string();
            conn.dispatch(&payload);
        }
        assert_eq!(lock(&conn.routes).unclaimed.len(), MAX_UNCLAIMED_SESSIONS);

        let mut rx = conn.listen("sess-live");
        let paused = json!({
            "method": "Fetch.requestPaused",
            "sessionId": "sess-live",
            "params": { "requestId": "req-1" }
        })
        .to_string();
        conn.dispatch(&paused);
        for i in 0..(MAX_LISTENER_EVENTS + 500) {
            let chatter = json!({
                "method": "Network.dataReceived",
                "sessionId": "sess-live",
                "params": { "dataLength": i }
            })
            .to_string();
            conn.dispatch(&chatter);
        }
        let lifecycle = json!({
            "method": "Page.lifecycleEvent",
            "sessionId": "sess-live",
            "params": { "name": "DOMContentLoaded" }
        })
        .to_string();
        conn.dispatch(&lifecycle);
        assert_eq!(rx.try_recv().expect("paused").method, "Fetch.requestPaused");
        assert_eq!(
            rx.try_recv().expect("lifecycle").method,
            "Page.lifecycleEvent"
        );
        assert!(rx.try_recv().is_err());

        conn.shut();
        server.abort();
    }
}
