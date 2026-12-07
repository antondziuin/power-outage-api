//! `telegram_changes_rs::port::api::Disconnect` over a hyper connection:
//! `await request.is_disconnected()` of Starlette 1.0, which asks the server without waiting
//! whether the client is gone.
//!
//! Under uvicorn a client is gone once its connection is lost: the socket read end-of-file (a
//! half-close counts, uvicorn closes on `eof_received`) or failed. [`watch`] wraps the
//! connection's socket before hyper gets it and remembers either; [`WithDisconnect`] puts the
//! connection's [`HyperDisconnect`] into every request's extensions.
//!
//! hyper itself reads a busy connection for end-of-file (without `half_close`), and ends the
//! connection on it, dropping the handler's future unless the server runs it on a task of its
//! own (rust/app's core mode does, as uvicorn lets the ASGI cycle run on). A handler or task that
//! outlives the connection sees `is_disconnected()` turn true: a long poll ends at its next check.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use http::Request;
use telegram_changes_rs::port::api::Disconnect;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tower_service::Service;

/// Whether one connection's client is gone. Clones share the state.
#[derive(Clone, Debug, Default)]
pub struct HyperDisconnect {
    gone: Arc<AtomicBool>,
}

impl HyperDisconnect {
    /// The state without awaiting.
    pub fn gone(&self) -> bool {
        self.gone.load(Ordering::SeqCst)
    }

    fn mark(&self) {
        self.gone.store(true, Ordering::SeqCst);
    }
}

impl Disconnect for HyperDisconnect {
    fn is_disconnected(&self) -> impl Future<Output = bool> + Send {
        let gone = self.gone();
        async move { gone }
    }
}

pin_project_lite::pin_project! {
    /// A connection's socket that reports end-of-file and errors to its [`HyperDisconnect`].
    #[derive(Debug)]
    pub struct Watched<T> {
        #[pin]
        io: T,
        disconnect: HyperDisconnect,
    }
}

/// Wraps an accepted socket; hand the first value to hyper, the second to [`WithDisconnect`].
pub fn watch<T>(io: T) -> (Watched<T>, HyperDisconnect) {
    let disconnect = HyperDisconnect::default();
    let watched = Watched {
        io,
        disconnect: disconnect.clone(),
    };
    (watched, disconnect)
}

impl<T: AsyncRead> AsyncRead for Watched<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.project();
        let (before, room) = (buf.filled().len(), buf.remaining());
        let result = this.io.poll_read(cx, buf);
        match &result {
            Poll::Ready(Ok(())) if room > 0 && buf.filled().len() == before => {
                this.disconnect.mark()
            }
            Poll::Ready(Err(_)) => this.disconnect.mark(),
            _ => {}
        }
        result
    }
}

impl<T: AsyncWrite> AsyncWrite for Watched<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.project();
        let result = this.io.poll_write(cx, data);
        if let Poll::Ready(Err(_)) = &result {
            this.disconnect.mark();
        }
        result
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.project();
        let result = this.io.poll_write_vectored(cx, data);
        if let Poll::Ready(Err(_)) = &result {
            this.disconnect.mark();
        }
        result
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.project();
        let result = this.io.poll_flush(cx);
        if let Poll::Ready(Err(_)) = &result {
            this.disconnect.mark();
        }
        result
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.project().io.poll_shutdown(cx)
    }
}

/// A service that puts its connection's [`HyperDisconnect`] into each request's extensions
/// (one per connection, made next to [`watch`]).
#[derive(Clone, Debug)]
pub struct WithDisconnect<S> {
    inner: S,
    disconnect: HyperDisconnect,
}

impl<S> WithDisconnect<S> {
    pub fn new(inner: S, disconnect: HyperDisconnect) -> Self {
        WithDisconnect { inner, disconnect }
    }
}

impl<S, B> Service<Request<B>> for WithDisconnect<S>
where
    S: Service<Request<B>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request<B>) -> Self::Future {
        request.extensions_mut().insert(self.disconnect.clone());
        self.inner.call(request)
    }
}
