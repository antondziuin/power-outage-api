//! The status line of core mode's answers to an HTTP/1.0 client (routes plan slice E1).
//!
//! hyper answers an HTTP/1.0 request with an `HTTP/1.0` status line and cannot be told
//! otherwise (`Conn::enforce_version`); uvicorn writes `HTTP/1.1` to every client
//! (`STATUS_LINE` of its httptools protocol), and otherwise the same head. So the first answer of
//! a connection that begins with `HTTP/1.0 ` goes out as `HTTP/1.1 `: the one byte at offset 7
//! changes, nothing else, and every later byte passes as it is.
//!
//! Only the first answer of a connection is rewritten: a client that asks an HTTP/1.0 connection
//! to stay open (`Connection: keep-alive`) gets `HTTP/1.0` again from the second answer on, and
//! hyper's `connection: keep-alive`, which uvicorn does not write (rust/app/README.md, known
//! limits of core mode).

use std::io::{self, IoSlice};
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// The start of an answer to an HTTP/1.0 client, as hyper writes it.
const HTTP_10: &[u8] = b"HTTP/1.0 ";
/// The offset of the byte that differs from uvicorn's `HTTP/1.1 `.
const MINOR: usize = 7;

/// A connection whose first answer gets uvicorn's `HTTP/1.1` status line.
#[derive(Debug)]
pub struct Http11<S> {
    inner: S,
    /// Bytes written so far, counted up to [`MINOR`] + 1.
    written: usize,
    /// Whether the connection's first bytes are [`HTTP_10`]; decided by its first write.
    rewrite: bool,
}

impl<S> Http11<S> {
    pub fn new(inner: S) -> Http11<S> {
        Http11 {
            inner,
            written: 0,
            rewrite: false,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Http11<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Http11<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        if this.written > MINOR || buf.is_empty() {
            return Pin::new(&mut this.inner).poll_write(cx, buf);
        }
        if this.written == 0 {
            this.rewrite = buf.starts_with(HTTP_10);
        }
        let result = if this.rewrite && this.written + buf.len() > MINOR {
            let mut changed = buf.to_vec();
            changed[MINOR - this.written] = b'1';
            Pin::new(&mut this.inner).poll_write(cx, &changed)
        } else {
            Pin::new(&mut this.inner).poll_write(cx, buf)
        };
        if let Poll::Ready(Ok(written)) = &result {
            this.written = this.written.saturating_add(*written);
        }
        result
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if self.written > MINOR {
            return Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        }
        // Before the byte that may change: the first slice alone (a vectored write may always
        // write less than it was given).
        let first = bufs
            .iter()
            .find(|buf| !buf.is_empty())
            .map_or(&[][..], |buf| &buf[..]);
        self.poll_write(cx, first)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt as _;

    async fn written(writes: &[&[u8]]) -> Vec<u8> {
        let mut out = Http11::new(Vec::new());
        for bytes in writes {
            out.write_all(bytes).await.expect("a write");
        }
        out.inner
    }

    #[tokio::test]
    async fn the_first_answer_to_an_http_1_0_client_gets_uvicorn_s_status_line() {
        assert_eq!(
            written(&[b"HTTP/1.0 200 OK\r\n\r\nHTTP/1.0 x"]).await,
            b"HTTP/1.1 200 OK\r\n\r\nHTTP/1.0 x"
        );
        // A body that says `HTTP/1.0 ` later is never touched, nor is a later answer.
        assert_eq!(
            written(&[b"HTTP/1.0 200 OK\r\n\r\n", b"HTTP/1.0 200 OK"]).await,
            b"HTTP/1.1 200 OK\r\n\r\nHTTP/1.0 200 OK"
        );
        assert_eq!(
            written(&[b"HTTP/1.1 400 Bad Request\r\n\r\n"]).await,
            b"HTTP/1.1 400 Bad Request\r\n\r\n"
        );
        assert_eq!(
            written(&[b"HTTP/1.1 200 OK\r\n\r\nHTTP/1.0 "]).await,
            b"HTTP/1.1 200 OK\r\n\r\nHTTP/1.0 "
        );
        // A first write too short to tell is left alone.
        assert_eq!(
            written(&[b"HTTP/", b"1.0 200 OK"]).await,
            b"HTTP/1.0 200 OK"
        );
    }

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
    async fn a_status_line_written_in_pieces_is_changed_once() {
        for step in 1..12 {
            let mut out = Http11::new(Trickle {
                out: Vec::new(),
                step,
            });
            out.write_all(b"HTTP/1.0 405 Method Not Allowed\r\n\r\n")
                .await
                .expect("a write");
            assert_eq!(
                out.inner.out, b"HTTP/1.1 405 Method Not Allowed\r\n\r\n",
                "{step}"
            );
        }
    }
}
