//! The chunk sizes of core mode's streamed answers (routes plan slice R9).
//!
//! hyper writes the size of each chunk of a chunked body in upper-case hex (`{len:X}`); uvicorn
//! writes it in lower case (`b"%x\r\n" % len(body)` in its httptools protocol). An answer whose
//! body is a stream (the SSE routes) is chunked, so a KD heartbeat of 16411 bytes goes out as
//! `401B` from hyper where the original writes `401b`. [`Lower`] follows what hyper writes on a
//! connection, answer by answer, and turns the hex letters of every chunk-size line into lower
//! case: a same-length change, so nothing else moves.
//!
//! To know where each answer ends it reads the heads hyper writes: an interim `1xx` head has no
//! body; a final head is followed by its chunks when it says `transfer-encoding: chunked`, by
//! `content-length` bytes otherwise, and by nothing for a `HEAD` request or a `204`/`304`
//! answer. Whether a request was `HEAD` the server tells it in request order ([`Requests`]);
//! hyper writes the answers in that order. A head it cannot read (none hyper writes) or a body
//! without a length (a close-delimited answer to an HTTP/1.0 client) leaves the rest of the
//! connection as it is.

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// The longest head followed: hyper's heads are far shorter (the door's fields, the security
/// headers); a longer one leaves the connection as it is.
const MAX_HEAD: usize = 64 * 1024;

/// The requests of one connection in order, each `true` for a `HEAD` request.
#[derive(Clone, Debug, Default)]
pub struct Requests(Arc<Mutex<VecDeque<bool>>>);

impl Requests {
    /// A request the service runs, in order.
    pub fn push(&self, head: bool) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(head);
    }

    /// A copy of what is queued, for working out a change without taking from the queue.
    fn snapshot(&self) -> Requests {
        let queued = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Requests(Arc::new(Mutex::new(queued)))
    }

    fn pop(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or(false)
    }
}

/// Where the writer is in what hyper writes.
#[derive(Clone, Debug)]
enum State {
    /// In a head: the bytes so far.
    Head(Vec<u8>),
    /// In a chunk-size line: its value so far, and whether an extension began (`;`).
    Size(u64, bool),
    /// The line feed after a chunk size's carriage return.
    SizeEnd(u64),
    /// In a chunk's data: the bytes left.
    Data(u64),
    /// The CRLF after a chunk's data: the bytes left of it.
    DataEnd(u8),
    /// After the last chunk (`0\r\n`): the empty trailer line, the bytes left of it.
    Last(u8),
    /// In a body of known length: the bytes left.
    Body(u64),
    /// The rest of the connection passes as it is.
    Through,
}

/// The status and framing of a complete head.
fn framing(head: &[u8], requests: &Requests) -> State {
    let text = String::from_utf8_lossy(head).into_owned();
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let Some(status) = status_line.get(9..12).and_then(|s| s.parse::<u16>().ok()) else {
        return State::Through;
    };
    if status == 101 {
        return State::Through;
    }
    if (100..200).contains(&status) {
        return State::Head(Vec::new());
    }
    let head_request = requests.pop();
    if head_request || status == 204 || status == 304 {
        return State::Head(Vec::new());
    }
    let mut length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let (name, value) = (name.to_ascii_lowercase(), value.trim());
        if name == "transfer-encoding" && value.to_ascii_lowercase().ends_with("chunked") {
            return State::Size(0, false);
        }
        if name == "content-length" {
            length = value.parse::<u64>().ok();
        }
    }
    match length {
        Some(0) => State::Head(Vec::new()),
        Some(length) => State::Body(length),
        None => State::Through,
    }
}

/// Follows one byte; the byte as it is to go out.
fn step(state: &mut State, byte: u8, requests: &Requests) -> u8 {
    let mut out = byte;
    *state = match std::mem::replace(state, State::Through) {
        State::Head(mut seen) => {
            seen.push(byte);
            if seen.ends_with(b"\r\n\r\n") {
                framing(&seen, requests)
            } else if seen.len() > MAX_HEAD {
                State::Through
            } else {
                State::Head(seen)
            }
        }
        State::Size(value, extension) => match byte {
            b'\r' => State::SizeEnd(value),
            b';' => State::Size(value, true),
            _ if extension => State::Size(value, true),
            b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F' => {
                out = byte.to_ascii_lowercase();
                let digit = u64::from(char::from(out).to_digit(16).unwrap_or(0));
                State::Size(value.saturating_mul(16).saturating_add(digit), false)
            }
            _ => State::Through,
        },
        State::SizeEnd(value) => match (byte, value) {
            (b'\n', 0) => State::Last(2),
            (b'\n', size) => State::Data(size),
            _ => State::Through,
        },
        State::Data(left) => match left {
            1 => State::DataEnd(2),
            left => State::Data(left - 1),
        },
        State::DataEnd(left) => match left {
            1 => State::Size(0, false),
            left => State::DataEnd(left - 1),
        },
        State::Last(left) => match left {
            1 => State::Head(Vec::new()),
            left => State::Last(left - 1),
        },
        State::Body(left) => match left {
            1 => State::Head(Vec::new()),
            left => State::Body(left - 1),
        },
        State::Through => State::Through,
    };
    out
}

/// A connection whose chunk sizes go out in lower case (see the module documentation).
#[derive(Debug)]
pub struct Lower<S> {
    inner: S,
    state: State,
    requests: Requests,
}

impl<S> Lower<S> {
    pub fn new(inner: S, requests: Requests) -> Lower<S> {
        Lower {
            inner,
            state: State::Head(Vec::new()),
            requests,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Lower<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Lower<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        if matches!(this.state, State::Through) {
            return Pin::new(&mut this.inner).poll_write(cx, buf);
        }
        // The change is worked out on a copy of the state: the inner writer may take only part
        // of the bytes, and only that part moves the state on.
        let (mut trial, queued) = (this.state.clone(), this.requests.snapshot());
        let changed: Vec<u8> = buf
            .iter()
            .map(|&byte| step(&mut trial, byte, &queued))
            .collect();
        let result = Pin::new(&mut this.inner).poll_write(cx, &changed);
        if let Poll::Ready(Ok(written)) = &result {
            for &byte in &buf[..*written] {
                step(&mut this.state, byte, &this.requests);
            }
        }
        result
    }

    fn is_write_vectored(&self) -> bool {
        false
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

    async fn written(heads: &[bool], writes: &[&[u8]]) -> Vec<u8> {
        let requests = Requests::default();
        for &head in heads {
            requests.push(head);
        }
        let mut out = Lower::new(Vec::new(), requests);
        for bytes in writes {
            out.write_all(bytes).await.expect("a write");
        }
        out.inner
    }

    const CHUNKED: &[u8] =
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";

    #[tokio::test]
    async fn chunk_sizes_go_out_in_lower_case() {
        let mut body = CHUNKED.to_vec();
        body.extend_from_slice(b"1B\r\n");
        body.extend_from_slice(&[b'A'; 27]);
        body.extend_from_slice(b"\r\nD\r\n: keepalive\n\n\r\n0\r\n\r\n");
        let mut expected = CHUNKED.to_vec();
        expected.extend_from_slice(b"1b\r\n");
        expected.extend_from_slice(&[b'A'; 27]);
        expected.extend_from_slice(b"\r\nd\r\n: keepalive\n\n\r\n0\r\n\r\n");
        assert_eq!(written(&[false], &[&body]).await, expected);
        // Byte by byte, as a slow writer takes it.
        let bytes: Vec<&[u8]> = body.chunks(1).collect();
        assert_eq!(written(&[false], &bytes).await, expected);
    }

    #[tokio::test]
    async fn bodies_of_known_length_and_later_answers_are_followed() {
        // A body that holds upper-case hex and a head that looks chunked is not touched; the
        // stream after it is.
        let first =
            b"HTTP/1.1 200 OK\r\ncontent-length: 32\r\n\r\nAB\r\ntransfer-encoding: chunked\r\n";
        let mut all = first.to_vec();
        all.extend_from_slice(CHUNKED);
        all.extend_from_slice(b"F\r\n123456789012345\r\n0\r\n\r\n");
        let mut expected = first.to_vec();
        expected.extend_from_slice(CHUNKED);
        expected.extend_from_slice(b"f\r\n123456789012345\r\n0\r\n\r\n");
        assert_eq!(written(&[false, false], &[&all]).await, expected);
        // After a HEAD answer (a length and no body) and an interim 100 Continue.
        let head = b"HTTP/1.1 405 Method Not Allowed\r\ncontent-length: 31\r\n\r\n";
        let mut all = head.to_vec();
        all.extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
        all.extend_from_slice(CHUNKED);
        all.extend_from_slice(b"A\r\n0123456789\r\n0\r\n\r\n");
        let mut expected = head.to_vec();
        expected.extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
        expected.extend_from_slice(CHUNKED);
        expected.extend_from_slice(b"a\r\n0123456789\r\n0\r\n\r\n");
        assert_eq!(written(&[true, false], &[&all]).await, expected);
    }

    #[tokio::test]
    async fn a_body_without_a_length_is_left_alone() {
        let all = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\nA\r\n";
        assert_eq!(written(&[false], &[all]).await, all.to_vec());
    }
}
