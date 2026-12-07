//! What uvicorn's httptools protocol refuses in what a client sends, read from the connection's
//! own bytes before hyper parses them (routes plan slice E1).
//!
//! hyper reads a head more leniently than llhttp (httptools 0.9.0, the deployed parser) and
//! hands the service only what it made of it: it merges two equal `Content-Length` fields,
//! drops `Content-Length` beside `Transfer-Encoding`, takes a bare LF as a line end and writes
//! its own empty `400` for what it refuses itself (obs-fold, a space before a colon). The
//! original answers all of those with uvicorn's `400 Invalid HTTP request received.` before the
//! application runs. So core mode reads every connection until its first request head is
//! complete (`server::serve_core`), and [`screen`] judges those bytes as uvicorn's protocol does
//! when they arrive in one read: where llhttp refuses anything in them (the first head, a whole
//! head pipelined behind it, a chunk of a body read with it), uvicorn writes its `400` and
//! nothing else, since the answers of the requests before it would be written to a closed
//! transport. Any other connection is served by hyper, which gets the bytes with llhttp's
//! reading made its own: the empty lines before each request line dropped, and single spaces
//! between the parts of a request line.
//!
//! The rules, as `make_fixtures.py` measured them on uvicorn's protocol
//! (`fixtures/request_head.json` and `fixtures/request_buffer.json`, which the tests below run
//! through [`refused`] and [`screen`]):
//!
//! * line ends are CRLF only; CR and LF bytes before a request line are skipped, in any order;
//! * the request line: a method `target::scope` takes, one or more spaces, the target (whatever
//!   `target::scope` refuses is refused), one or more spaces and `HTTP/0.9`, `HTTP/1.0`,
//!   `HTTP/1.1` or `HTTP/2.0`, nothing after it; a line without a version is HTTP/0.9, which
//!   llhttp takes and hyper does not (hyper's 400 then stays);
//! * a field: a name of RFC 9110 token characters, the colon right after it, a value of
//!   visible characters, spaces, tabs and bytes from 0x80 (no other control character, no DEL);
//!   a line that starts with a space or a tab (obs-fold) is refused;
//! * `Content-Length`: digits only (around optional spaces and tabs), within 64 bits, once;
//! * `Transfer-Encoding`: never beside `Content-Length`, not empty, nothing after `chunked`
//!   (in the same field or a later one); a request whose codings do not end in `chunked` is
//!   refused once the head has been read (llhttp's `Request has invalid Transfer-Encoding`),
//!   after uvicorn has started the application, whose answer is never written: core mode does
//!   not run it (rust/app/README.md, known limits of core mode);
//! * a chunked body: a size of hex digits within 64 bits, extensions `;name`, `;name=token` or
//!   `;name="quoted"` without spaces, CRLF; the data and CRLF; after the last chunk, trailer
//!   fields read as the head's fields go on (a `Content-Length` or a second `chunked` there is
//!   refused), and an empty line;
//! * llhttp reads on after a request only while the connection stays open: not after
//!   `Connection: close`, an HTTP/1.0 request without `Connection: keep-alive`, a request that
//!   asks to upgrade (`Upgrade` with `Connection: upgrade`), or one without a version 1.x.

use crate::edge;

const CR: u8 = b'\r';
const LF: u8 = b'\n';
const SP: u8 = b' ';
const HTAB: u8 = b'\t';

/// The end of the first request head in `buffer` (the index after its empty line): leading
/// empty lines are skipped, then the first line end followed by an empty line, with CRLF or a
/// bare LF (which [`refused`] refuses). `None` while the head is incomplete.
pub fn head_end(buffer: &[u8]) -> Option<usize> {
    let start = buffer.iter().position(|byte| *byte != CR && *byte != LF)?;
    let rest = &buffer[start..];
    let mut at = 0;
    while let Some(found) = rest[at..].iter().position(|byte| *byte == LF) {
        let line_end = at + found + 1;
        match rest.get(line_end..) {
            Some([LF, ..]) => return Some(start + line_end + 1),
            Some([CR, LF, ..]) => return Some(start + line_end + 2),
            _ => at = line_end,
        }
    }
    None
}

/// RFC 9110's `tchar`: what llhttp takes in a field name.
fn token(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

/// What llhttp takes in a field value: a tab, a space, a visible character, a byte from 0x80.
fn value_byte(byte: u8) -> bool {
    byte == HTAB || (0x20..0x7F).contains(&byte) || byte >= 0x80
}

fn trim_ows(mut value: &[u8]) -> &[u8] {
    while let [SP | HTAB, rest @ ..] = value {
        value = rest;
    }
    while let [rest @ .., SP | HTAB] = value {
        value = rest;
    }
    value
}

/// The lines of a head, each without its CRLF; `None` for a bare LF or a CR without its LF.
fn lines(head: &[u8]) -> Option<Vec<&[u8]>> {
    let mut lines = Vec::new();
    let mut rest = head;
    while !rest.is_empty() {
        let end = rest.iter().position(|byte| *byte == LF)?;
        let line = rest[..end].strip_suffix(&[CR])?;
        if line.contains(&CR) {
            return None;
        }
        lines.push(line);
        rest = &rest[end + 1..];
    }
    Some(lines)
}

/// The parts of a request line llhttp and uvicorn take; `version` is empty for HTTP/0.9.
struct RequestLine<'a> {
    method: &'a [u8],
    target: &'a [u8],
    version: &'a [u8],
}

/// The request line, where llhttp and uvicorn take it.
fn request_line(line: &[u8]) -> Option<RequestLine<'_>> {
    let space = line.iter().position(|byte| *byte == SP)?;
    let (method, rest) = line.split_at(space);
    let rest = &rest[rest.iter().take_while(|byte| **byte == SP).count()..];
    let end = rest
        .iter()
        .position(|byte| *byte == SP)
        .unwrap_or(rest.len());
    let (target, rest) = rest.split_at(end);
    let text = std::str::from_utf8(method).ok()?;
    if target.is_empty() || edge::target_scope(text, target).is_none() {
        return None;
    }
    let version = &rest[rest.iter().take_while(|byte| **byte == SP).count()..];
    // No version: HTTP/0.9.
    let known = matches!(
        version,
        b"HTTP/0.9" | b"HTTP/1.0" | b"HTTP/1.1" | b"HTTP/2.0"
    );
    (rest.is_empty() || known).then_some(RequestLine {
        method,
        target,
        version,
    })
}

/// The codings of one `Transfer-Encoding` field after the ones before it: `None` where llhttp
/// refuses at once, else whether the last coding so far is `chunked`.
fn transfer_encoding(value: &[u8], chunked_before: bool) -> Option<bool> {
    let value = trim_ows(value);
    if value.is_empty() || chunked_before {
        return None;
    }
    let mut chunked = false;
    for coding in value.split(|byte| *byte == b',') {
        let coding = trim_ows(coding);
        if chunked {
            return None;
        }
        chunked = coding.eq_ignore_ascii_case(b"chunked");
    }
    Some(chunked)
}

/// What llhttp keeps of a message's fields (its head's, then its trailers').
#[derive(Clone, Copy, Debug, Default)]
struct Fields {
    length: Option<u64>,
    encoding: bool,
    chunked: bool,
    close: bool,
    keep_alive: bool,
    connection_upgrade: bool,
    upgrade: bool,
}

impl Fields {
    /// Reads one field line; `false` where llhttp refuses it.
    fn take(&mut self, field: &[u8]) -> bool {
        if matches!(field.first(), Some(&SP | &HTAB)) {
            return false;
        }
        let Some(colon) = field.iter().position(|byte| *byte == b':') else {
            return false;
        };
        let (name, value) = (&field[..colon], &field[colon + 1..]);
        if name.is_empty()
            || !name.iter().copied().all(token)
            || !value.iter().copied().all(value_byte)
        {
            return false;
        }
        if name.eq_ignore_ascii_case(b"content-length") {
            let digits = trim_ows(value);
            let length = std::str::from_utf8(digits)
                .ok()
                .filter(|text| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
                .and_then(|text| text.parse::<u64>().ok());
            if self.length.is_some() || length.is_none() {
                return false;
            }
            self.length = length;
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            match transfer_encoding(value, self.chunked) {
                Some(last) => self.chunked = last,
                None => return false,
            }
            self.encoding = true;
        } else if name.eq_ignore_ascii_case(b"connection") {
            for option in value.split(|byte| *byte == b',').map(trim_ows) {
                self.close |= option.eq_ignore_ascii_case(b"close");
                self.keep_alive |= option.eq_ignore_ascii_case(b"keep-alive");
                self.connection_upgrade |= option.eq_ignore_ascii_case(b"upgrade");
            }
        } else if name.eq_ignore_ascii_case(b"upgrade") {
            self.upgrade = true;
        }
        true
    }

    /// Whether llhttp refuses the message once its fields are read: `Content-Length` beside
    /// `Transfer-Encoding`, or codings that do not end in `chunked`.
    fn refused(&self) -> bool {
        (self.length.is_some() && self.encoding) || (self.encoding && !self.chunked)
    }
}

/// A whole request head llhttp takes: its request line and its fields.
fn read_head(head: &[u8]) -> Option<(RequestLine<'_>, Fields)> {
    // CR and LF bytes before the request line are skipped, in any order.
    let start = head
        .iter()
        .position(|byte| *byte != CR && *byte != LF)
        .unwrap_or(head.len());
    let lines = lines(&head[start..])?;
    let (first, fields) = lines.split_first()?;
    let line = request_line(first)?;
    let mut read = Fields::default();
    for field in fields.iter().take_while(|line| !line.is_empty()) {
        if !read.take(field) {
            return None;
        }
    }
    (!read.refused()).then_some((line, read))
}

/// Whether uvicorn under httptools answers this request head (through its empty line) with its
/// own `400 Invalid HTTP request received.` (the rule [`screen`] applies to every whole head).
#[cfg(test)]
fn refused(head: &[u8]) -> bool {
    read_head(head).is_none()
}

/// Why reading a chunked body stopped early.
enum Stop {
    /// llhttp refuses what was read.
    Refused,
    /// The body goes on past the bytes read.
    Partial,
}

/// The bytes of a chunked body, read one at a time.
struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> Result<u8, Stop> {
        self.bytes.get(self.at).copied().ok_or(Stop::Partial)
    }

    fn next(&mut self) -> Result<u8, Stop> {
        let byte = self.peek()?;
        self.at += 1;
        Ok(byte)
    }

    fn expect(&mut self, byte: u8) -> Result<(), Stop> {
        if self.next()? == byte {
            Ok(())
        } else {
            Err(Stop::Refused)
        }
    }

    /// Skips token characters; how many.
    fn tokens(&mut self) -> Result<usize, Stop> {
        let start = self.at;
        while token(self.peek()?) {
            self.at += 1;
        }
        Ok(self.at - start)
    }

    /// A chunk's size line: the size, its extensions and the CRLF.
    fn size_line(&mut self) -> Result<u64, Stop> {
        let mut size = 0u64;
        let mut digits = 0;
        while let Some(digit) = char::from(self.peek()?).to_digit(16) {
            size = size
                .checked_mul(16)
                .and_then(|size| size.checked_add(u64::from(digit)))
                .ok_or(Stop::Refused)?;
            digits += 1;
            self.at += 1;
        }
        if digits == 0 {
            return Err(Stop::Refused);
        }
        loop {
            match self.next()? {
                CR => {
                    self.expect(LF)?;
                    return Ok(size);
                }
                b';' => self.extension()?,
                _ => return Err(Stop::Refused),
            }
        }
    }

    /// A chunk extension after its `;`: a name (empty only before `;` or `=`), and a token or a
    /// quoted value after `=`.
    fn extension(&mut self) -> Result<(), Stop> {
        if self.tokens()? == 0 && !matches!(self.peek()?, b';' | b'=') {
            return Err(Stop::Refused);
        }
        if self.peek()? != b'=' {
            return Ok(());
        }
        self.at += 1;
        if self.peek()? != b'"' {
            self.tokens()?;
            return Ok(());
        }
        self.at += 1;
        loop {
            match self.next()? {
                b'"' => return Ok(()),
                b'\\' => {
                    let byte = self.next()?;
                    if !(byte == HTAB || (0x20..0x7F).contains(&byte) || byte >= 0x80) {
                        return Err(Stop::Refused);
                    }
                }
                byte if byte == HTAB || (0x20..0x7F).contains(&byte) || byte >= 0x80 => {}
                _ => return Err(Stop::Refused),
            }
        }
    }

    /// A chunked body, after the head's `fields`: where it ends, and the fields with its
    /// trailers read.
    fn chunked(&mut self, mut fields: Fields) -> Result<(usize, Fields), Stop> {
        loop {
            let size = self.size_line()?;
            if size == 0 {
                break;
            }
            let size = usize::try_from(size).map_err(|_| Stop::Partial)?;
            if self.bytes.len() - self.at < size {
                return Err(Stop::Partial);
            }
            self.at += size;
            self.expect(CR)?;
            self.expect(LF)?;
        }
        // The trailer fields, read on from the head's.
        loop {
            let rest = &self.bytes[self.at..];
            let end = rest
                .iter()
                .position(|byte| *byte == LF)
                .ok_or(Stop::Partial)?;
            let line = rest[..end].strip_suffix(&[CR]).ok_or(Stop::Refused)?;
            self.at += end + 1;
            if line.is_empty() {
                return if fields.refused() {
                    Err(Stop::Refused)
                } else {
                    Ok((self.at, fields))
                };
            }
            if line.contains(&CR) || !fields.take(line) {
                return Err(Stop::Refused);
            }
        }
    }
}

/// The head as hyper is to read it: without the empty lines before its request line, and with
/// single spaces between the request line's parts.
fn hyper_head(head: &[u8], line: &RequestLine<'_>) -> Vec<u8> {
    let start = head
        .iter()
        .position(|byte| *byte != CR && *byte != LF)
        .unwrap_or(head.len());
    let head = &head[start..];
    let fields = head
        .iter()
        .position(|byte| *byte == CR)
        .map_or(&[][..], |end| &head[end..]);
    let mut out = Vec::with_capacity(head.len());
    out.extend_from_slice(line.method);
    out.push(SP);
    out.extend_from_slice(line.target);
    if !line.version.is_empty() {
        out.push(SP);
        out.extend_from_slice(line.version);
    }
    out.extend_from_slice(fields);
    out
}

/// Core mode's screen of what a connection sent until its first request head was complete:
/// `None` where uvicorn's protocol, fed these bytes at once, writes its own `400` (llhttp refuses
/// a whole head in them, or a chunk of a body read with them); else the bytes for hyper, each
/// whole head as [`hyper_head`] writes it. What llhttp would read past the bytes given (a head
/// not yet complete, the rest of a body) is left to hyper.
pub fn screen(buffer: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(buffer.len());
    let mut at = 0;
    while let Some(end) = head_end(&buffer[at..]) {
        let head = &buffer[at..at + end];
        let (line, mut fields) = read_head(head)?;
        out.extend(hyper_head(head, &line));
        at += end;
        if (fields.connection_upgrade && fields.upgrade) || line.method == b"CONNECT" {
            break;
        }
        if fields.encoding {
            let mut body = Cursor {
                bytes: &buffer[at..],
                at: 0,
            };
            match body.chunked(fields) {
                Ok((length, read)) => {
                    // Trailer fields count as the head's (`Connection: close` among them).
                    fields = read;
                    out.extend_from_slice(&buffer[at..at + length]);
                    at += length;
                }
                Err(Stop::Refused) => return None,
                Err(Stop::Partial) => break,
            }
        } else if let Some(length) = fields.length {
            let length = usize::try_from(length).unwrap_or(usize::MAX);
            if buffer.len() - at < length {
                break;
            }
            out.extend_from_slice(&buffer[at..at + length]);
            at += length;
        }
        let open = match line.version {
            b"HTTP/1.1" => !fields.close,
            b"HTTP/1.0" => fields.keep_alive,
            _ => false,
        };
        if !open {
            break;
        }
    }
    out.extend_from_slice(&buffer[at..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn latin_1(text: &serde_json::Value) -> Vec<u8> {
        text.as_str()
            .expect("a string")
            .chars()
            .map(|c| u8::try_from(u32::from(c)).expect("latin-1"))
            .collect()
    }

    /// `make_fixtures.py` fed each buffer to uvicorn's `HttpToolsProtocol` in one read: the
    /// screen refuses exactly where uvicorn wrote its 400 at once.
    #[test]
    fn every_read_is_refused_where_uvicorn_refuses_it() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/request_buffer.json")).expect("JSON");
        let cases = fixture.as_array().expect("a list");
        assert!(cases.len() > 3000);
        let mut wrong = Vec::new();
        for case in cases {
            let buffer = latin_1(&case["buffer"]);
            let expected = case["refused"].as_bool().expect("refused");
            if screen(&buffer).is_none() != expected {
                wrong.push(format!(
                    "{expected}: {:?}",
                    String::from_utf8_lossy(&buffer)
                ));
            }
        }
        assert!(
            wrong.is_empty(),
            "{} wrong:\n{}",
            wrong.len(),
            wrong.join("\n")
        );
    }

    /// What hyper reads in place of what the client sent: each whole head without the empty
    /// lines before it and with single spaces in its request line; bodies and the rest as sent.
    #[test]
    fn hyper_reads_each_whole_head_as_llhttp_read_it() {
        let cases: [(&[u8], &[u8]); 6] = [
            (b"GET  /a   HTTP/1.1\r\nHost: h\r\n\r\n", b"GET /a HTTP/1.1\r\nHost: h\r\n\r\n"),
            (
                b"\r\r\n\nGET /a HTTP/1.1\r\n\r\nGET  /b  HTTP/1.1\r\n\r\nGET  /c",
                b"GET /a HTTP/1.1\r\n\r\nGET /b HTTP/1.1\r\n\r\nGET  /c",
            ),
            (
                b"POST  /a HTTP/1.1\r\nContent-Length: 3\r\n\r\nabc\r\nGET  /b HTTP/1.1\r\n\r\n",
                b"POST /a HTTP/1.1\r\nContent-Length: 3\r\n\r\nabcGET /b HTTP/1.1\r\n\r\n",
            ),
            (
                b"POST /a HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\nGET  /b HTTP/1.1\r\n\r\n",
                b"POST /a HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\nGET /b HTTP/1.1\r\n\r\n",
            ),
            // The rest of a body, and what follows a request that closes, are left as they are.
            (
                b"POST /a HTTP/1.1\r\nContent-Length: 30\r\n\r\nGET  /b HTTP/1.1\r\n\r\n",
                b"POST /a HTTP/1.1\r\nContent-Length: 30\r\n\r\nGET  /b HTTP/1.1\r\n\r\n",
            ),
            (
                b"GET /a HTTP/1.1\r\nConnection: close\r\n\r\n\r\nGET  /b HTTP/1.1\r\n\r\n",
                b"GET /a HTTP/1.1\r\nConnection: close\r\n\r\n\r\nGET  /b HTTP/1.1\r\n\r\n",
            ),
        ];
        for (sent, read) in cases {
            assert_eq!(
                screen(sent).as_deref().map(String::from_utf8_lossy),
                Some(String::from_utf8_lossy(read)),
                "{:?}",
                String::from_utf8_lossy(sent)
            );
        }
    }

    /// `make_fixtures.py` fed each head to uvicorn's `HttpToolsProtocol`.
    #[test]
    fn every_head_is_refused_where_uvicorn_refuses_it() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/request_head.json")).expect("JSON");
        let cases = fixture.as_array().expect("a list");
        assert!(cases.len() > 1000);
        let mut refusals = 0;
        for case in cases {
            let head: Vec<u8> = case["head"]
                .as_str()
                .expect("a head")
                .chars()
                .map(|c| u8::try_from(u32::from(c)).expect("latin-1"))
                .collect();
            let expected = case["refused"].as_bool().expect("refused");
            refusals += usize::from(expected);
            assert_eq!(
                refused(&head),
                expected,
                "{:?}",
                String::from_utf8_lossy(&head)
            );
            // The whole head is what the screen reads before it judges.
            assert_eq!(head_end(&head), Some(head.len()), "{head:?}");
        }
        assert!(refusals > 100);
    }

    /// The request lines `make_fixtures.py` ran through uvicorn's protocol for the admin gate:
    /// a head is refused exactly where uvicorn gave no scope.
    #[test]
    fn every_request_line_is_refused_where_uvicorn_gave_no_scope() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../edge/fixtures/request_target.json"))
                .expect("JSON");
        for case in fixture.as_array().expect("a list") {
            let method = case["method"].as_str().expect("a method");
            let target: Vec<u8> = case["target"]
                .as_str()
                .expect("a target")
                .chars()
                .map(|c| u8::try_from(u32::from(c)).expect("latin-1"))
                .collect();
            let head = [
                method.as_bytes(),
                b" ",
                &target,
                b" HTTP/1.1\r\nHost: h\r\n\r\n",
            ]
            .concat();
            assert_eq!(refused(&head), case.get("path").is_none(), "{case}");
        }
    }

    #[test]
    fn the_head_ends_at_its_first_empty_line() {
        assert_eq!(head_end(b"GET / HTTP/1.1\r\nHost: h\r\n"), None);
        assert_eq!(head_end(b"GET / HTTP/1.1\r\nHost: h\r\n\r\nbody"), Some(27));
        assert_eq!(head_end(b"\r\n\r\nGET / HTTP/1.1\r\n\r\n"), Some(22));
        assert_eq!(head_end(b"GET / HTTP/1.1\n\nx"), Some(16));
        assert_eq!(head_end(b"\r\n"), None);
    }
}
