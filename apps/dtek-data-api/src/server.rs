//! The HTTP server: accept loop, shutdown signals and the graceful stop (ADR-016, ADR-025).
//! This file stays after `app lift`.

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Router;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::log::log;

mod chunks;
mod interim;
mod rewind;
mod status_line;

pub use interim::Interim;

/// The TCP peer address of an accepted connection, attached to every request's extensions so
/// the edge and `/mcp` gateway can verify whether `X-Forwarded-For` / `X-Forwarded-Proto` came
/// from a trusted loopback proxy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerAddr(pub std::net::SocketAddr);

/// How long open requests and streams get to end after a shutdown signal (ADR-016).
pub const DRAIN: Duration = Duration::from_secs(30);
/// Header fields the door takes in one request head. hyper stops at 100 unless told otherwise
/// and answers a request with more by itself (431); uvicorn has no such limit. The value is
/// arbitrary, far above anything a client of the app sends. What still bounds a head is
/// `MAX_HEAD_BYTES`.
///
/// Until `app lift`, the same limit applies to the answers of the original
/// (`original/pool.rs`).
pub const MAX_HEADERS: usize = 4096;
/// The largest request head the door takes, counted as it arrives: the request line, the
/// header fields and the blank line. A longer one gets hyper's own `431` (`connection: close`,
/// no body) and reaches neither the Rust gate nor the original; uvicorn has no such limit.
///
/// The value is hyper's default read buffer (`8192 + 4096 * 100`, about 400 KB). That buffer
/// alone is checked only while a head is still incomplete, so a head between this size and
/// about twice it passed or got `431` depending on how the reads of one connection split it
/// (the review of the httptools change saw both for one 500 KB head). hyper's
/// `max_header_size` also checks a complete head, so with it the limit is exact. It also bounds
/// the trailer section of a chunked request body, which the door does not relay (16 KiB
/// without it).
pub const MAX_HEAD_BYTES: usize = 8192 + 4096 * 100;
/// The pause after an accept error that will not go away by itself (out of file handles).
const ACCEPT_RETRY: Duration = Duration::from_secs(1);
/// Global concurrent TCP connection cap across accepted sockets so slow-client floods cannot
/// exhaust file descriptors or memory.
pub const MAX_CONNECTIONS: usize = 512;

/// hyper's HTTP/1 server as both modes configure it.
fn builder() -> http1::Builder {
    let mut http = http1::Builder::new();
    // The timer drives hyper's limit on reading a request head (30 s).
    http.timer(TokioTimer::new());
    // hyper would stamp answers with the real clock. The Date header belongs to whoever
    // answers: the original now, the units later, through the one clock of ADR-020.
    http.auto_date_header(false);
    http.max_headers(MAX_HEADERS);
    http.max_buf_size(MAX_HEAD_BYTES);
    http.max_header_size(MAX_HEAD_BYTES);
    http
}

/// Core mode's screen of what a connection sent until its first request head was complete:
/// `Ok` with the bytes hyper is to read in their place, or `Err` with the bytes to write instead
/// of serving the connection (uvicorn's own 400).
pub type Screen = Arc<dyn Fn(&[u8]) -> Result<Vec<u8>, Vec<u8>> + Send + Sync>;

/// How long the streams get to write their end once the drain is over (slice R9).
const STREAM_END: Duration = Duration::from_secs(2);

/// How long a connection's first request head may take to arrive (hyper's own limit).
const HEAD_READ_TIME: Duration = Duration::from_secs(30);

/// [`serve`] for core mode (routes plan slice E1), with two differences that make its answers
/// uvicorn's:
///
/// * the first request head of every connection is read before hyper gets the connection, and
///   `screen` decides on the bytes read so far (`crate::core::wire`: what uvicorn's httptools
///   parser refuses and hyper would take or answer otherwise); a refused connection gets the
///   screen's answer and is closed, any other gets the screen's bytes in front of the rest
///   ([`rewind::Rewind`]);
/// * every answer goes out through [`status_line::Http11`], so an HTTP/1.0 client gets the
///   `HTTP/1.1` status line uvicorn writes (hyper writes `HTTP/1.0` to it), and through
///   [`interim::Writer`], which writes uvicorn's `100 Continue` where hyper writes none (the
///   request's [`Interim`], in its extensions);
/// * the stop is uvicorn's `shutdown()` of each connection (slice R7): an idle connection closes
///   at once, and one with a request in flight (a long poll) closes once that request's answer
///   has gone out, an answer written as any other. hyper's graceful shutdown of a busy
///   connection would add its own `connection: close` field to that answer, which uvicorn does
///   not write, so a connection is told to shut down only when no request of it is in flight
///   ([`Busy`]). A request the client sent after it on that connection is not run, as uvicorn
///   turns keep-alive off and starts no pipelined cycle on a closing transport. What is still
///   open after `drain` is cut, as uvicorn's `timeout_graceful_shutdown` cancels it, with
///   uvicorn's `Cancel N running task(s), timeout graceful shutdown exceeded` record first;
/// * a request's work runs on its own task ([`detach`], slice R7 review): a client that closes
///   its connection right after sending a write does not cancel it (hyper would drop the
///   request's future with the connection), and the stop waits for it as uvicorn waits for its
///   tasks.
///
/// Every request gets the connection's `HyperDisconnect` (core-runtime): the long poll's
/// `request.is_disconnected()`, which ends a poll whose client left.
///
/// Door mode keeps [`serve`]: its answers are hyper's, the original's included.
pub async fn serve_core(
    listener: TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()>,
    drain: Duration,
    screen: Screen,
) {
    serve_core_with_limit(listener, app, shutdown, drain, screen, MAX_CONNECTIONS).await;
}

/// [`serve_core`] with an explicit concurrent connection cap (at least 1).
async fn serve_core_with_limit(
    listener: TcpListener,
    app: Router,
    shutdown: impl Future<Output = ()>,
    drain: Duration,
    screen: Screen,
    max_connections: usize,
) {
    let http = builder();
    let mut connections = JoinSet::new();
    let slots = Arc::new(tokio::sync::Semaphore::new(max_connections.max(1)));
    let mut pending_permit: Option<tokio::sync::OwnedSemaphorePermit> = None;
    // Set once the stop begins: a connection still waiting for its first head is closed then.
    let (stopping, stopped) = tokio::sync::watch::channel(false);
    // Every request's work, detached from its connection ([`detach`]), and the drain's cut of it.
    let requests = Busy::default();
    // uvicorn's tasks: every request from the call of the service until both its work has ended
    // and hyper has let go of its answer's body (a stream's body included).
    let cycles = Busy::default();
    let (cutting, cut) = tokio::sync::watch::channel(false);
    // The end of the drain for the streams (slice R9): uvicorn cancels its tasks then, which ends
    // a KD or YASNO stream with its chunked end (Task C: kd_api.py swallows the cancel too).
    let streams = core_runtime::sse::Drain::new();
    tokio::pin!(shutdown);
    loop {
        if pending_permit.is_none() {
            tokio::select! {
                () = &mut shutdown => break,
                permit = Arc::clone(&slots).acquire_owned() => match permit {
                    Ok(permit) => pending_permit = Some(permit),
                    Err(_) => break,
                },
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
            }
            continue;
        }
        tokio::select! {
            () = &mut shutdown => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => {
                    let permit = pending_permit.take();
                    // Without this, small writes (an SSE frame) wait for Nagle's algorithm.
                    let _ = stream.set_nodelay(true);
                    let interim = Interim::default();
                    let app = app.clone();
                    let http = http.clone();
                    let screen = Arc::clone(&screen);
                    let mut stopped = stopped.clone();
                    let (requests, cut) = (requests.clone(), cut.clone());
                    let cycles = cycles.clone();
                    let streams = streams.clone();
                    connections.spawn(async move {
                        let _permit = permit;
                        let first = tokio::select! {
                            first = rewind::first_head(stream) => first,
                            _ = stopped.wait_for(|stop| *stop) => None,
                        };
                        let Some((stream, read)) = first else {
                            return;
                        };
                        let bytes = match read.head() {
                            Some(_) => match screen(&read.bytes) {
                                Ok(bytes) => bytes,
                                Err(answer) => {
                                    rewind::refuse(stream, &answer).await;
                                    return;
                                }
                            },
                            None => read.bytes,
                        };
                        // `request.is_disconnected()` of the long poll (slice R7): the socket's
                        // end-of-file or failure, seen below hyper.
                        let (stream, disconnect) = core_runtime::disconnect::watch(stream);
                        let busy = Busy::default();
                        // Set when the stop finds a request of this connection in flight: the
                        // next request is not run (uvicorn's `keep_alive = False`).
                        let closing = Arc::new(AtomicBool::new(false));
                        // Whether each request it runs is a HEAD, for the chunk sizes' writer.
                        let methods = chunks::Requests::default();
                        let service = {
                            let methods = methods.clone();
                            let service = TowerToHyperService::new(app);
                            let (interim, busy) = (interim.clone(), busy.clone());
                            let closing = Arc::clone(&closing);
                            hyper::service::service_fn(move |mut request: hyper::Request<_>| {
                                let work = (!closing.load(Ordering::SeqCst)).then(|| {
                                    methods.push(request.method() == hyper::Method::HEAD);
                                    request.extensions_mut().insert(PeerAddr(peer));
                                    request.extensions_mut().insert(interim.clone());
                                    request.extensions_mut().insert(disconnect.clone());
                                    request.extensions_mut().insert(streams.clone());
                                    let held = (busy.enter(), Arc::new(cycles.enter()));
                                    let cycle = Arc::clone(&held.1);
                                    let call = hyper::service::Service::call(&service, request);
                                    let call = async move {
                                        let _cycle = cycle;
                                        call.await
                                    };
                                    (held, detach(call, &requests, cut.clone()))
                                });
                                async move {
                                    let Some((held, task)) = work else {
                                        return Ok(unanswered());
                                    };
                                    let response = match task.await {
                                        Ok(Some(answer)) => answer?,
                                        Err(error) if error.is_panic() => {
                                            std::panic::resume_unwind(error.into_panic())
                                        }
                                        Ok(None) | Err(_) => return Ok(unanswered()),
                                    };
                                    Ok::<_, std::convert::Infallible>(response.map(|body| {
                                        axum::body::Body::new(Held { body, _held: held })
                                    }))
                                }
                            })
                        };
                        let io = rewind::Rewind::new(bytes, stream);
                        let io = status_line::Http11::new(interim::Writer::new(io, interim));
                        let io = chunks::Lower::new(io, methods);
                        let connection = http
                            .serve_connection(TokioIo::new(io), service)
                            .with_upgrades();
                        let mut connection = std::pin::pin!(connection);
                        // An error here is one client's broken connection, not the server's.
                        tokio::select! {
                            _ = connection.as_mut() => return,
                            _ = stopped.wait_for(|stop| *stop) => {}
                        }
                        closing.store(true, Ordering::SeqCst);
                        tokio::select! {
                            _ = connection.as_mut() => return,
                            () = busy.idle() => {}
                        }
                        connection.as_mut().graceful_shutdown();
                        let _ = connection.await;
                    });
                }
                Err(error) if is_connection_error(&error) => {}
                Err(error) => {
                    log!("accept failed: {error}");
                    tokio::time::sleep(ACCEPT_RETRY).await;
                }
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    drop(pending_permit);
    drop(listener);
    stopping.send_replace(true);
    // Each connection ends as soon as it is idle (above), and the work of a request whose client
    // left runs to its end, as uvicorn's `_wait_tasks_to_complete` waits for its connections and
    // then its tasks; whatever is still open after `drain` is cut.
    let ended = tokio::time::timeout(drain, async {
        while connections.join_next().await.is_some() {}
        requests.idle().await;
    })
    .await;
    if ended.is_err() {
        // uvicorn's record before it cancels its tasks (`Server.shutdown`), through the
        // application log as uvicorn's records go there (app/logs.py adds its handlers to the
        // `uvicorn` logger).
        log_facade::error!(
            target: "uvicorn.error",
            "Cancel {} running task(s), timeout graceful shutdown exceeded",
            cycles.count()
        );
        // The streams end first (each writes its chunked end), as uvicorn's cancel lets each
        // task run its end; a connection whose stream ended closes as any other at the stop.
        // Whatever is still open a moment later is cut.
        streams.cancel();
        let _ = tokio::time::timeout(STREAM_END, async {
            while connections.join_next().await.is_some() {}
        })
        .await;
        log!(
            "closing {} connection(s) and {} request(s) still open {} s after the shutdown signal",
            connections.len(),
            requests.count(),
            drain.as_secs()
        );
    }
    cutting.send_replace(true);
    connections.shutdown().await;
    requests.idle().await;
}

/// Runs a request's work on its own task, so that it is not dropped with its connection: hyper
/// ends a connection whose client closed it (or its sending side) and drops the request's future
/// with it, where uvicorn lets the ASGI cycle run on (Starlette cancels nothing on
/// `http.disconnect`, and a `def` endpoint goes on in its worker thread) and only drops its
/// answer. The task holds an entry of `requests` until it ends, and ends early once the drain's
/// `cut` is set. `None` is a cut request.
fn detach<F, T>(
    work: F,
    requests: &Busy,
    mut cut: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<Option<T>>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let entered = requests.enter();
    tokio::spawn(async move {
        let _entered = entered;
        tokio::select! {
            done = work => Some(done),
            _ = cut.wait_for(|cut| *cut) => None,
        }
    })
}

/// The answer to a request that is not run: it writes nothing and ends the connection. Its body
/// fails at once, so hyper drops the connection before it writes the head it holds (the answers
/// before it are already out).
fn unanswered() -> hyper::Response<axum::body::Body> {
    hyper::Response::new(axum::body::Body::new(Unanswered))
}

/// The body of [`unanswered`].
struct Unanswered;

impl hyper::body::Body for Unanswered {
    type Data = axum::body::Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<axum::body::Bytes>, io::Error>>> {
        std::task::Poll::Ready(Some(Err(io::ErrorKind::ConnectionAborted.into())))
    }
}

/// How many requests are in flight: of one connection, from the call of the service until the
/// answer's body is let go by hyper (written out, or dropped with the connection); or of the
/// server, while their detached work runs ([`detach`]).
#[derive(Clone, Default)]
struct Busy(Arc<(std::sync::atomic::AtomicUsize, tokio::sync::Notify)>);

impl Busy {
    fn enter(&self) -> Entered {
        self.0.0.fetch_add(1, Ordering::SeqCst);
        Entered(self.clone())
    }

    fn count(&self) -> usize {
        self.0.0.load(Ordering::SeqCst)
    }

    /// Resolves once no request is in flight.
    async fn idle(&self) {
        loop {
            let notified = self.0.1.notified();
            if self.0.0.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }
}

/// One request in flight; its drop ends it.
struct Entered(Busy);

impl Drop for Entered {
    fn drop(&mut self) {
        (self.0).0.0.fetch_sub(1, Ordering::SeqCst);
        (self.0).0.1.notify_waiters();
    }
}

/// An answer's body that holds its request in flight until hyper lets go of it: in its
/// connection's count, and in the server's count of uvicorn's tasks (shared with the request's
/// work, see [`serve_core`]).
struct Held {
    body: axum::body::Body,
    _held: (Entered, Arc<Entered>),
}

impl hyper::body::Body for Held {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<axum::body::Bytes>, axum::Error>>> {
        std::pin::Pin::new(&mut self.body).poll_frame(context)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

/// An error of the connection that was being accepted, not of the listener.
fn is_connection_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

/// The signals that ask the process to stop, listened to for as long as this value lives.
///
/// Unix: SIGTERM (systemd, `kill`) and SIGINT (Ctrl-C). Windows: every console event, because
/// how IIS HttpPlatformHandler stops its process is not documented (rust/research/web-stack.md,
/// section 16).
///
/// While it lives, every such signal is the process's own: on Windows tokio's console handler
/// reports it as handled only while a listener of that event exists, and once none does, the
/// next event reaches the system's default handler, which ends the process at once. Core mode
/// keeps it from before its state is made until its stop chain has run (ADR-033 C1 note).
pub struct Signals {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(windows)]
    interrupt: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    r#break: tokio::signal::windows::CtrlBreak,
    #[cfg(windows)]
    close: tokio::signal::windows::CtrlClose,
    #[cfg(windows)]
    shutdown: tokio::signal::windows::CtrlShutdown,
}

impl Signals {
    /// Starts listening. Call it inside the runtime.
    pub fn register() -> io::Result<Signals> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};

            Ok(Signals {
                terminate: signal(SignalKind::terminate())?,
                interrupt: signal(SignalKind::interrupt())?,
            })
        }
        #[cfg(windows)]
        {
            use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_shutdown};

            Ok(Signals {
                interrupt: ctrl_c()?,
                r#break: ctrl_break()?,
                close: ctrl_close()?,
                shutdown: ctrl_shutdown()?,
            })
        }
    }

    /// The name of the next signal to arrive.
    pub async fn recv(&mut self) -> &'static str {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.terminate.recv() => "SIGTERM",
                _ = self.interrupt.recv() => "SIGINT",
            }
        }
        #[cfg(windows)]
        {
            tokio::select! {
                _ = self.interrupt.recv() => "Ctrl-C",
                _ = self.r#break.recv() => "Ctrl-Break",
                _ = self.close.recv() => "console close",
                _ = self.shutdown.recv() => "system shutdown",
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Request;
    use axum::routing::get;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn serve_and_serve_core_attach_peer_addr_and_cap_connections() {
        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let entered = Arc::new(tokio::sync::Notify::new());

        let app = {
            let active = Arc::clone(&active);
            let max_seen = Arc::clone(&max_seen);
            let release = Arc::clone(&release);
            let entered = Arc::clone(&entered);
            Router::new().route(
                "/hold",
                get(move |request: Request| {
                    let active = Arc::clone(&active);
                    let max_seen = Arc::clone(&max_seen);
                    let release = Arc::clone(&release);
                    let entered = Arc::clone(&entered);
                    async move {
                        let peer = request
                            .extensions()
                            .get::<PeerAddr>()
                            .map(|p| p.0.ip().to_string())
                            .unwrap_or_default();
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        max_seen.fetch_max(now, Ordering::SeqCst);
                        entered.notify_waiters();
                        release.notified().await;
                        active.fetch_sub(1, Ordering::SeqCst);
                        peer
                    }
                }),
            )
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let screen: Screen = Arc::new(|bytes: &[u8]| Ok(bytes.to_vec()));
        let server = tokio::spawn(serve_core_with_limit(
            listener,
            app,
            async move {
                let _ = stop_rx.await;
            },
            Duration::from_secs(2),
            screen,
            2,
        ));

        let send = |addr: std::net::SocketAddr| async move {
            let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
            stream
                .write_all(b"GET /hold HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await
                .expect("write");
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.expect("read");
            String::from_utf8_lossy(&buf).into_owned()
        };

        let c1 = tokio::spawn(send(addr));
        let c2 = tokio::spawn(send(addr));
        // Wait until both capped slots are occupied inside the handler.
        tokio::time::timeout(Duration::from_secs(2), async {
            while active.load(Ordering::SeqCst) < 2 {
                entered.notified().await;
            }
        })
        .await
        .expect("two requests active");

        // A 3rd connection must not enter the handler while 2 slots are occupied.
        let c3 = tokio::spawn(send(addr));
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(active.load(Ordering::SeqCst), 2);
        assert_eq!(max_seen.load(Ordering::SeqCst), 2);

        // Release all held requests; all 3 complete with peer IP 127.0.0.1.
        release.notify_waiters();
        let r1 = tokio::time::timeout(Duration::from_secs(2), c1)
            .await
            .expect("c1")
            .expect("join c1");
        let r2 = tokio::time::timeout(Duration::from_secs(2), c2)
            .await
            .expect("c2")
            .expect("join c2");
        // Release the 3rd request once it enters.
        tokio::time::timeout(Duration::from_secs(2), async {
            while active.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .ok();
        release.notify_waiters();
        let r3 = tokio::time::timeout(Duration::from_secs(2), c3)
            .await
            .expect("c3")
            .expect("join c3");
        for resp in [&r1, &r2, &r3] {
            assert!(resp.ends_with("127.0.0.1"), "{resp}");
        }
        assert_eq!(max_seen.load(Ordering::SeqCst), 2);

        let _ = stop_tx.send(());
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("server stopped")
            .expect("server join");
    }
}
