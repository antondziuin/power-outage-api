//! `HyperDisconnect` over a real loopback connection served by hyper as rust/app serves one
//! (`http1::Builder`, no half-close): a long poll's handler asks `is_disconnected()` between
//! waits, as `telegram_changes_rs::port::api::wait_for_changes` does, and the client goes away.

use std::convert::Infallible;
use std::time::Duration;

use bytes::Bytes;
use core_runtime::disconnect::{HyperDisconnect, WithDisconnect, watch};
use http::{Request, Response};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use telegram_changes_rs::port::api::Disconnect;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

/// What the handler reports.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Started(bool),
    Disconnected,
    Dropped,
}

struct DropGuard(mpsc::UnboundedSender<Seen>);

impl Drop for DropGuard {
    fn drop(&mut self) {
        let _ = self.0.send(Seen::Dropped);
    }
}

/// A long poll: reports the handle, then polls `is_disconnected()` every 10 ms; answers
/// `ready` when asked with `/short`.
#[derive(Clone)]
struct LongPoll {
    seen: mpsc::UnboundedSender<Seen>,
    handles: mpsc::UnboundedSender<HyperDisconnect>,
}

impl tower_service::Service<Request<Incoming>> for LongPoll {
    type Response = Response<Full<Bytes>>;
    type Error = Infallible;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Self::Response, Infallible>> + Send>,
    >;

    fn poll_ready(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Infallible>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<Incoming>) -> Self::Future {
        let (seen, handles) = (self.seen.clone(), self.handles.clone());
        Box::pin(async move {
            let disconnect = request.extensions().get::<HyperDisconnect>().cloned();
            let Some(disconnect) = disconnect else {
                return Ok(Response::new(Full::from("no handle")));
            };
            if request.uri().path() == "/short" {
                let _ = handles.send(disconnect.clone());
                return Ok(Response::new(Full::from("ready")));
            }
            let _guard = DropGuard(seen.clone());
            let _ = handles.send(disconnect.clone());
            let _ = seen.send(Seen::Started(disconnect.is_disconnected().await));
            for _ in 0..1000 {
                if disconnect.is_disconnected().await {
                    let _ = seen.send(Seen::Disconnected);
                    return Ok(Response::new(Full::from("gone")));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok(Response::new(Full::from("timeout")))
        })
    }
}

async fn server() -> (
    std::net::SocketAddr,
    mpsc::UnboundedReceiver<Seen>,
    mpsc::UnboundedReceiver<HyperDisconnect>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await;
    let Ok(listener) = listener else {
        unreachable!("no loopback listener")
    };
    let address = listener.local_addr().unwrap_or_else(|_| unreachable!());
    let (seen, seen_rx) = mpsc::unbounded_channel();
    let (handles, handles_rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (io, disconnect) = watch(stream);
            let service = WithDisconnect::new(
                LongPoll {
                    seen: seen.clone(),
                    handles: handles.clone(),
                },
                disconnect,
            );
            tokio::spawn(async move {
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(io), TowerToHyperService::new(service))
                    .await;
            });
        }
    });
    (address, seen_rx, handles_rx, task)
}

async fn next(seen: &mut mpsc::UnboundedReceiver<Seen>) -> Option<Seen> {
    tokio::time::timeout(Duration::from_secs(10), seen.recv())
        .await
        .ok()
        .flatten()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_closes_is_disconnected() {
    let (address, mut seen, mut handles, server) = server().await;
    let Ok(mut client) = TcpStream::connect(address).await else {
        unreachable!("no connection")
    };
    let request = b"GET /changes?wait=30 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
    assert!(client.write_all(request).await.is_ok());
    assert_eq!(next(&mut seen).await, Some(Seen::Started(false)));
    let handle = handles.recv().await.unwrap_or_default();
    // Still connected after a while.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!handle.is_disconnected().await);
    drop(client);
    // hyper sees the end of the connection and drops the handler, or the handler sees it first.
    let ended = next(&mut seen).await;
    assert!(
        matches!(ended, Some(Seen::Dropped | Seen::Disconnected)),
        "{ended:?}"
    );
    assert!(handle.is_disconnected().await);
    assert!(handle.gone());
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_half_close_is_a_disconnect_too() {
    let (address, mut seen, mut handles, server) = server().await;
    let Ok(mut client) = TcpStream::connect(address).await else {
        unreachable!("no connection")
    };
    let request = b"GET /changes HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
    assert!(client.write_all(request).await.is_ok());
    assert_eq!(next(&mut seen).await, Some(Seen::Started(false)));
    let handle = handles.recv().await.unwrap_or_default();
    // uvicorn closes a connection whose client shut down its sending side.
    assert!(client.shutdown().await.is_ok());
    let ended = next(&mut seen).await;
    assert!(
        matches!(ended, Some(Seen::Dropped | Seen::Disconnected)),
        "{ended:?}"
    );
    assert!(handle.is_disconnected().await);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_alive_connection_is_not_disconnected() {
    let (address, _seen, mut handles, server) = server().await;
    let Ok(mut client) = TcpStream::connect(address).await else {
        unreachable!("no connection")
    };
    let mut last = HyperDisconnect::default();
    for _ in 0..2 {
        let request = b"GET /short HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
        assert!(client.write_all(request).await.is_ok());
        let mut answer = vec![0; 1024];
        let read = tokio::time::timeout(Duration::from_secs(10), client.read(&mut answer)).await;
        let n = read.ok().and_then(Result::ok).unwrap_or(0);
        let text = String::from_utf8_lossy(&answer[..n]).into_owned();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
        assert!(text.ends_with("ready"), "{text}");
        let handle = handles.recv().await.unwrap_or_default();
        assert!(!handle.is_disconnected().await);
        last = handle;
    }
    // The client closes the idle connection: hyper reads its end, and the handle says so.
    drop(client);
    let mut waited = 0;
    while !last.gone() && waited < 500 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        waited += 1;
    }
    assert!(last.is_disconnected().await);
    server.abort();
}
