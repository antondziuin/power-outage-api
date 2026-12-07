//! The SSE loop of `GET /api/kd/stream` (app/kd_api.py:198-230) and `GET /api/yasno/stream`
//! (app/yasno_api.py:240-264), for any push source.
//!
//! The original, per stream:
//!
//! ```text
//! queue = svc.subscribe()            # when the body starts, not when the route is called
//! try:
//!     yield ready frame              # KD only
//!     while True:
//!         event = await wait_for(queue.get(), KEEPALIVE)  or None on timeout
//!         if still_authorized is not None and not still_authorized(request): break
//!         yield heartbeat frame if event is None else data frame
//! except CancelledError: pass
//! finally:
//!     svc.unsubscribe(queue)
//! ```
//!
//! KD pads every frame with a 16 KiB comment (`SSE_FLUSH_PADDING`) for IIS's buffer and sends
//! `event: heartbeat` frames every 15 s; YASNO sends bare `: keepalive` comments every 30 s.
//! A push source keeps a queue of [`QUEUE_SIZE`] events per subscriber and drops what does not
//! fit (`put_nowait` / `QueueFull: pass`); [`Fanout`] is that source in Rust (kd-service-rs and
//! yasno-service-rs keep their own, with the same bound).
//!
//! The end of the server's drain (30 s, ADR-016) is uvicorn's `timeout_graceful_shutdown`:
//! every task still running is cancelled. Both streams swallow the cancel and end cleanly, so
//! the body gets its chunked end (kd_api.py has done so since Task C; before, a KD stream failed
//! and its connection was cut without one). [`events`] does the same when its [`Drain`] fires
//! while it waits for an event. (A cancel that lands while a frame is being written cuts both;
//! this stream only produces the frames.)

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use bytes::Bytes;
use futures_core::Stream;
use starlette_compat::headers::{NotLatin1, RawHeaders};
use starlette_compat::response::init_headers;
use tokio::sync::mpsc;
pub use tokio_util::sync::CancellationToken as Drain;

/// `asyncio.Queue(maxsize=50)` of a subscriber.
pub const QUEUE_SIZE: usize = 50;
/// `KEEPALIVE_SECONDS` of kd_api.py.
pub const KD_KEEPALIVE: Duration = Duration::from_secs(15);
/// `KEEPALIVE_SECONDS` of yasno_api.py.
pub const YASNO_KEEPALIVE: Duration = Duration::from_secs(30);

/// `SSE_FLUSH_PADDING`: `":" + " " * (16 * 1024 - 3) + "\n\n"`.
pub fn flush_padding() -> String {
    let mut padding = String::with_capacity(16 * 1024);
    padding.push(':');
    padding.extend(std::iter::repeat_n(' ', 16 * 1024 - 3));
    padding.push_str("\n\n");
    padding
}

/// Which of the two streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flavor {
    Kd,
    Yasno,
}

impl Flavor {
    pub fn keepalive(self) -> Duration {
        match self {
            Flavor::Kd => KD_KEEPALIVE,
            Flavor::Yasno => YASNO_KEEPALIVE,
        }
    }

    /// `_sse_frame(frame)` for KD, the frame as it is for YASNO.
    fn frame(self, frame: &str) -> String {
        match self {
            Flavor::Kd => frame.to_string() + &flush_padding(),
            Flavor::Yasno => frame.to_string(),
        }
    }

    /// The first frame: KD's `event: ready`.
    pub fn ready(self) -> Option<String> {
        (self == Flavor::Kd).then(|| self.frame("event: ready\ndata: {}\n\n"))
    }

    /// The frame after a wait with no event.
    pub fn heartbeat(self) -> String {
        match self {
            Flavor::Kd => self.frame("event: heartbeat\ndata: {}\n\n"),
            Flavor::Yasno => ": keepalive\n\n".to_string(),
        }
    }

    /// The frame of an event; `json` is `json.dumps(event, ensure_ascii=False)`.
    pub fn data(self, json: &str) -> String {
        self.frame(&format!("data: {json}\n\n"))
    }

    /// The response head before `date` and the security headers: `StreamingResponse(...,
    /// media_type="text/event-stream", headers=...)`.
    pub fn head(self) -> Result<RawHeaders, NotLatin1> {
        let kd = [
            ("Cache-Control", "no-cache, no-store, no-transform"),
            ("X-Accel-Buffering", "no"),
            ("Content-Encoding", "identity"),
        ];
        let headers: &[(&str, &str)] = if self == Flavor::Kd { &kd } else { &[] };
        init_headers(200, headers, None, Some("text/event-stream"))
    }
}

/// One subscriber's queue of a push source. Dropping it unsubscribes (`svc.unsubscribe`).
pub trait Subscription: Send + 'static {
    type Event: Send;

    /// `await queue.get()`; `None` once the source is gone, which then never delivers again.
    fn recv(&mut self) -> impl Future<Output = Option<Self::Event>> + Send;
}

/// Why a stream failed instead of ending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseError {
    /// The drain ended the stream: the request's task was cancelled. [`events`] itself never
    /// yields it (both streams swallow the cancel); a server logs it for a stream the drain
    /// ended, as uvicorn's `run_asgi` logs the cancel of Starlette's `listen_for_disconnect`.
    Cancelled,
    /// Encoding an event raised (the text names the exception).
    Encode(String),
}

impl std::fmt::Display for SseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SseError::Cancelled => {
                f.write_str("Task cancelled, timeout graceful shutdown exceeded")
            }
            SseError::Encode(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for SseError {}

struct State<S, F, A, J> {
    flavor: Flavor,
    subscribe: Option<F>,
    queue: Option<S>,
    still_valid: A,
    encode: J,
    drain: Drain,
}

enum Waited<E> {
    Event(E),
    Timeout,
    Drained,
}

/// The body of one stream. `subscribe` runs on the first poll (when the body starts);
/// `still_valid` is `still_authorized(request)`, asked after every wait; `encode` is
/// `json.dumps(event, ensure_ascii=False)`. The stream ends, and the queue is dropped, when
/// `still_valid` says no or the stream is drained; it fails with [`SseError::Encode`] when an
/// event cannot be encoded.
pub fn events<S, F, A, J>(
    flavor: Flavor,
    subscribe: F,
    still_valid: A,
    encode: J,
    drain: Drain,
) -> impl Stream<Item = Result<Bytes, SseError>> + Send
where
    S: Subscription,
    F: FnOnce() -> S + Send + 'static,
    A: FnMut() -> bool + Send + 'static,
    J: FnMut(&S::Event) -> Result<String, String> + Send + 'static,
{
    let state = State {
        flavor,
        subscribe: Some(subscribe),
        queue: None,
        still_valid,
        encode,
        drain,
    };
    futures_util::stream::unfold(state, |mut state| async move {
        if let Some(subscribe) = state.subscribe.take() {
            state.queue = Some(subscribe());
            if let Some(ready) = flavor_ready(&state) {
                return Some((Ok(ready), state));
            }
        }
        let flavor = state.flavor;
        let queue = state.queue.as_mut()?;
        let waited = tokio::select! {
            biased;
            () = state.drain.cancelled() => Waited::Drained,
            event = tokio::time::timeout(flavor.keepalive(), next(queue)) => {
                event.map_or(Waited::Timeout, Waited::Event)
            }
        };
        let event = match waited {
            Waited::Drained => {
                // `except CancelledError: pass`, then `finally: unsubscribe`.
                return None;
            }
            Waited::Timeout => None,
            Waited::Event(event) => Some(event),
        };
        if !(state.still_valid)() {
            // `break`: the state and its queue are dropped (`finally: unsubscribe`).
            return None;
        }
        let frame = match event {
            None => flavor.heartbeat(),
            Some(event) => match (state.encode)(&event) {
                Ok(json) => flavor.data(&json),
                Err(error) => {
                    state.queue = None;
                    return Some((Err(SseError::Encode(error)), state));
                }
            },
        };
        Some((Ok(Bytes::from(frame)), state))
    })
}

fn flavor_ready<S, F, A, J>(state: &State<S, F, A, J>) -> Option<Bytes> {
    state.flavor.ready().map(Bytes::from)
}

/// `queue.get()`, which never returns once the source is gone (an `asyncio.Queue` never closes).
async fn next<S: Subscription>(queue: &mut S) -> S::Event {
    match queue.recv().await {
        Some(event) => event,
        None => std::future::pending().await,
    }
}

type Queues<E> = Vec<(u64, mpsc::Sender<E>)>;

struct Subscribers<E> {
    next: u64,
    queues: Queues<E>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A push source's subscribers (`self._subscribers` of KdService and YasnoService).
pub struct Fanout<E> {
    subscribers: Arc<Mutex<Subscribers<E>>>,
}

impl<E> Clone for Fanout<E> {
    /// Another handle on the same subscribers.
    fn clone(&self) -> Self {
        Fanout {
            subscribers: Arc::clone(&self.subscribers),
        }
    }
}

impl<E> Default for Fanout<E> {
    fn default() -> Self {
        let subscribers = Subscribers {
            next: 0,
            queues: Vec::new(),
        };
        Fanout {
            subscribers: Arc::new(Mutex::new(subscribers)),
        }
    }
}

impl<E: Clone + Send + 'static> Fanout<E> {
    pub fn new() -> Self {
        Self::default()
    }

    /// `subscribe()`: a new queue of [`QUEUE_SIZE`] at the end of the list.
    pub fn subscribe(&self) -> Queue<E> {
        let (tx, rx) = mpsc::channel(QUEUE_SIZE);
        let mut subscribers = lock(&self.subscribers);
        let id = subscribers.next;
        subscribers.next += 1;
        subscribers.queues.push((id, tx));
        Queue {
            id,
            rx,
            subscribers: Arc::downgrade(&self.subscribers),
        }
    }

    /// `for queue in list(self._subscribers): queue.put_nowait(event)`, a full queue skipped.
    pub fn publish(&self, event: &E) {
        let queues: Queues<E> = lock(&self.subscribers).queues.clone();
        for (_, queue) in queues {
            let _ = queue.try_send(event.clone());
        }
    }

    /// `len(self._subscribers)`.
    pub fn len(&self) -> usize {
        lock(&self.subscribers).queues.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One subscriber of a [`Fanout`]; dropping it is `unsubscribe(queue)`.
pub struct Queue<E> {
    id: u64,
    rx: mpsc::Receiver<E>,
    subscribers: Weak<Mutex<Subscribers<E>>>,
}

impl<E: Send + 'static> Subscription for Queue<E> {
    type Event = E;

    fn recv(&mut self) -> impl Future<Output = Option<E>> + Send {
        self.rx.recv()
    }
}

impl<E> Drop for Queue<E> {
    fn drop(&mut self) {
        if let Some(subscribers) = self.subscribers.upgrade() {
            lock(&subscribers).queues.retain(|(id, _)| *id != self.id);
        }
    }
}
