//! uvicorn's `100 Continue` where hyper writes none (core mode, routes plan slice E1).
//!
//! uvicorn writes `HTTP/1.1 100 Continue` when the application first calls `receive()` on a
//! request that carries `Expect: 100-continue`, whatever its version and body. The original's
//! `BodyLimitMiddleware` calls it for every request the admin gate lets through, so the router's
//! answer to `HEAD /health` with that field comes after the interim answer. hyper writes it only
//! when a body that is not empty is first read on an HTTP/1.1 connection. For the other requests
//! the service asks [`Interim::send_continue`], and the connection's [`Writer`] puts the interim
//! answer in front of the next bytes hyper writes, which are that request's answer.
//!
//! hyper hands its bytes to the connection in its own buffer's order. The interim answer is only
//! taken when the connection's last flush left none of an earlier answer unwritten (pipelined
//! requests under back-pressure), so it can never land inside one; such a request then gets no
//! interim answer (rust/app/README.md, known limits of core mode).

use std::io::{self, IoSlice};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// The interim answer, as uvicorn writes it.
pub const CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";

/// A connection's interim answers, shared by its [`Writer`] and the requests it serves (in
/// their extensions).
#[derive(Clone, Debug)]
pub struct Interim(Arc<Mutex<State>>);

#[derive(Debug)]
struct State {
    /// Whether every byte hyper wrote went out with its last flush.
    flushed: bool,
    /// Whether [`CONTINUE`] goes in front of the next write.
    pending: bool,
}

impl Default for Interim {
    fn default() -> Interim {
        Interim(Arc::new(Mutex::new(State {
            flushed: true,
            pending: false,
        })))
    }
}

impl Interim {
    /// Asks for [`CONTINUE`] in front of the answer hyper writes next on this connection;
    /// whether it was taken (not while bytes of an earlier answer may still be unwritten).
    pub fn send_continue(&self) -> bool {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.pending = state.flushed;
        state.pending
    }

    fn take_pending(&self) -> bool {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut state.pending)
    }

    fn set_flushed(&self, flushed: bool) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .flushed = flushed;
    }
}

/// A connection that writes the interim answers its [`Interim`] asks for.
#[derive(Debug)]
pub struct Writer<S> {
    inner: S,
    interim: Interim,
    /// How much of [`CONTINUE`] is written, while it is being written.
    sending: Option<usize>,
}

impl<S> Writer<S> {
    pub fn new(inner: S, interim: Interim) -> Writer<S> {
        Writer {
            inner,
            interim,
            sending: None,
        }
    }
}

impl<S: AsyncWrite + Unpin> Writer<S> {
    /// Writes what is asked of [`CONTINUE`] before anything else.
    fn poll_interim(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.sending.is_none() && self.interim.take_pending() {
            self.sending = Some(0);
        }
        while let Some(at) = self.sending {
            let written = ready!(Pin::new(&mut self.inner).poll_write(cx, &CONTINUE[at..]))?;
            if written == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.sending = Some(at + written).filter(|at| *at < CONTINUE.len());
        }
        Poll::Ready(Ok(()))
    }

    fn wrote(&self, result: &Poll<io::Result<usize>>) {
        if matches!(result, Poll::Ready(Ok(written)) if *written > 0) {
            self.interim.set_flushed(false);
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Writer<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Writer<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        ready!(this.poll_interim(cx))?;
        let result = Pin::new(&mut this.inner).poll_write(cx, buf);
        this.wrote(&result);
        result
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        ready!(this.poll_interim(cx))?;
        let result = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        this.wrote(&result);
        result
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        ready!(Pin::new(&mut this.inner).poll_flush(cx))?;
        // hyper flushes its connection only once its own buffer is empty.
        if this.sending.is_none() {
            this.interim.set_flushed(true);
        }
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt as _;

    /// A writer that takes at most `step` bytes per write, as a slow socket does.
    struct Trickle {
        out: Vec<u8>,
        step: usize,
    }

    impl AsyncWrite for Trickle {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let take = buf.len().min(self.step);
            self.out.extend_from_slice(&buf[..take]);
            Poll::Ready(Ok(take))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn the_interim_answer_goes_in_front_of_the_next_answer_only() {
        for step in [1, 5, 1000] {
            let interim = Interim::default();
            let mut out = Writer::new(
                Trickle {
                    out: Vec::new(),
                    step,
                },
                interim.clone(),
            );
            out.write_all(b"HTTP/1.1 200 OK\r\n\r\n")
                .await
                .expect("a write");
            out.flush().await.expect("a flush");
            assert!(interim.send_continue());
            out.write_all(b"HTTP/1.1 405 Method Not Allowed\r\n\r\n")
                .await
                .expect("a write");
            out.write_all(b"HTTP/1.1 200 OK\r\n\r\n")
                .await
                .expect("a write");
            assert_eq!(
                String::from_utf8_lossy(&out.inner.out),
                "HTTP/1.1 200 OK\r\n\r\nHTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 405 Method Not Allowed\r\n\r\nHTTP/1.1 200 OK\r\n\r\n",
                "{step}"
            );
        }
    }

    #[tokio::test]
    async fn no_interim_answer_while_an_earlier_answer_is_unflushed() {
        let interim = Interim::default();
        let mut out = Writer::new(Vec::new(), interim.clone());
        out.write_all(b"HTTP/1.1 200 OK\r\n")
            .await
            .expect("a write");
        assert!(!interim.send_continue());
        out.write_all(b"\r\n").await.expect("a write");
        out.flush().await.expect("a flush");
        assert_eq!(out.inner, b"HTTP/1.1 200 OK\r\n\r\n");
        // The first answer of a connection may have one.
        assert!(Interim::default().send_continue());
    }
}
