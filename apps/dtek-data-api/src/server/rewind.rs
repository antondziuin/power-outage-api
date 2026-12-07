//! A connection's first request head, read before hyper gets the connection (core mode, routes
//! plan slice E1; `super::serve_core`), and the stream that gives hyper those bytes back.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};

use super::{HEAD_READ_TIME, MAX_HEAD_BYTES};

/// What a refused connection's body is read for at most, after the answer (so the client
/// gets it and not a reset): `BodyLimitMiddleware`'s limit, in at most this time.
const DRAIN_BYTES: usize = 1024 * 1024;
const DRAIN_TIME: Duration = Duration::from_secs(10);

/// The bytes read from a connection before hyper gets it.
#[derive(Debug, Default)]
pub struct FirstRead {
    pub bytes: Vec<u8>,
    /// Where the first request head ends in `bytes` (`crate::core::wire::head_end`); `None`
    /// when the connection ended, or the head grew past `MAX_HEAD_BYTES`, before it ended.
    end: Option<usize>,
}

impl FirstRead {
    /// The first request head, through its empty line.
    pub fn head(&self) -> Option<&[u8]> {
        self.bytes.get(..self.end?)
    }
}

/// Reads until the first request head is complete, the connection ends (EOF or an error: hyper
/// then sees what was read and the end), or the head is larger than hyper takes (hyper then
/// answers its `431`). `None` when no head came within [`HEAD_READ_TIME`]: the connection is
/// closed, as hyper closes one whose head does not arrive.
pub async fn first_head<S: AsyncRead + Unpin>(mut stream: S) -> Option<(S, FirstRead)> {
    let mut read = FirstRead::default();
    let reading = async {
        let mut chunk = vec![0u8; 16 * 1024];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(count) => read.bytes.extend_from_slice(&chunk[..count]),
            }
            read.end = crate::core::wire::head_end(&read.bytes);
            if read.end.is_some() || read.bytes.len() > MAX_HEAD_BYTES {
                return;
            }
        }
    };
    tokio::time::timeout(HEAD_READ_TIME, reading).await.ok()?;
    Some((stream, read))
}

/// Writes `answer` and closes the connection, reading what the client still sends first (at
/// most [`DRAIN_BYTES`] for at most [`DRAIN_TIME`]), so that the close does not reset the
/// connection before the client has read the answer.
pub async fn refuse<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, answer: &[u8]) {
    if stream.write_all(answer).await.is_err() || stream.shutdown().await.is_err() {
        return;
    }
    let draining = async {
        let mut chunk = vec![0u8; 16 * 1024];
        let mut drained = 0usize;
        while drained <= DRAIN_BYTES {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(count) => drained += count,
            }
        }
    };
    let _ = tokio::time::timeout(DRAIN_TIME, draining).await;
}

/// `inner` with `prefix` read first: what [`first_head`] took from the connection.
#[derive(Debug)]
pub struct Rewind<S> {
    prefix: Vec<u8>,
    at: usize,
    inner: S,
}

impl<S> Rewind<S> {
    pub fn new(prefix: Vec<u8>, inner: S) -> Rewind<S> {
        Rewind {
            prefix,
            at: 0,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Rewind<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if this.at < this.prefix.len() {
            let take = buf.remaining().min(this.prefix.len() - this.at);
            buf.put_slice(&this.prefix[this.at..this.at + take]);
            this.at += take;
            if this.at == this.prefix.len() {
                this.prefix = Vec::new();
                this.at = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Rewind<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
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

    const HEAD: &[u8] = b"GET / HTTP/1.1\r\nHost: h\r\n\r\n";

    #[tokio::test]
    async fn the_read_bytes_come_first_then_the_stream() {
        let mut stream = Rewind::new(b"GET / HTTP/1.1\r\n".to_vec(), &b"\r\nbody"[..]);
        let mut all = Vec::new();
        stream.read_to_end(&mut all).await.expect("a read");
        assert_eq!(all, b"GET / HTTP/1.1\r\n\r\nbody");
        let mut empty = Rewind::new(Vec::new(), &b"x"[..]);
        let mut all = Vec::new();
        empty.read_to_end(&mut all).await.expect("a read");
        assert_eq!(all, b"x");
    }

    #[tokio::test]
    async fn the_first_head_is_read_up_to_its_empty_line() {
        let (mut client, server) = tokio::io::duplex(64);
        let sending = tokio::spawn(async move {
            for piece in [&b"GET / HT"[..], b"TP/1.1\r\nHost: h\r\n", b"\r\nbody"] {
                client.write_all(piece).await.expect("a write");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            client
        });
        let (rest, read) = first_head(server).await.expect("a head");
        assert_eq!(read.head(), Some(HEAD));
        // What came with the head is given back before the rest of the stream.
        let client = sending.await.expect("the client");
        drop(client);
        let mut stream = Rewind::new(read.bytes, rest);
        let mut all = Vec::new();
        stream.read_to_end(&mut all).await.expect("a read");
        assert_eq!(all, [HEAD, b"body"].concat());
    }

    #[tokio::test]
    async fn a_connection_that_ends_early_is_handed_over_as_it_is() {
        let (client, server) = tokio::io::duplex(64);
        drop(client);
        let (_, read) = first_head(server).await.expect("a read");
        assert_eq!(read.head(), None);
        assert!(read.bytes.is_empty());
    }

    #[tokio::test]
    async fn a_head_past_the_limit_is_handed_over_unjudged() {
        let (mut client, server) = tokio::io::duplex(1 << 20);
        let long = [
            &b"GET / HTTP/1.1\r\nX-Pad: "[..],
            &vec![b'a'; MAX_HEAD_BYTES],
        ]
        .concat();
        let sending = tokio::spawn(async move {
            client.write_all(&long).await.expect("a write");
            client
        });
        let (_, read) = first_head(server).await.expect("a read");
        assert_eq!(read.head(), None);
        assert!(read.bytes.len() > MAX_HEAD_BYTES);
        drop(sending.await);
    }

    #[tokio::test]
    async fn a_refused_connection_gets_the_answer_and_is_read_to_its_end() {
        let (mut client, server) = tokio::io::duplex(1024);
        client.write_all(b"body").await.expect("a write");
        let answer = b"HTTP/1.1 400 x\r\n\r\n";
        let refusing = tokio::spawn(async move { refuse(server, answer).await });
        let mut got = vec![0u8; answer.len()];
        client.read_exact(&mut got).await.expect("the answer");
        assert_eq!(got, answer);
        drop(client);
        refusing.await.expect("the refusal");
    }
}
