//! CPython 3.13's JSON decoder (`Modules/_json.c`, `Lib/json/decoder.py`) into [`PyValue`]:
//! the values, the `JSONDecodeError` messages with their line, column and character position,
//! and the exceptions it lets through (`ValueError` for an integer of more than 4300 digits,
//! `RecursionError` past CPython's nesting limit). A high surrogate escape without its low pair
//! is kept by CPython as a lone surrogate, which a Rust `String` cannot hold: it is refused here
//! with a `ValueError` (no stored payload or page can hold one either: it cannot be encoded to
//! UTF-8).

use crate::{PyError, PyValue, int_from_str};
use indexmap::IndexMap;

/// Containers CPython 3.13 (C recursion limit 3000) decodes nested; the next one raises
/// `RecursionError` (measured on the recording host: 2998 nested arrays or objects decode).
const MAX_DEPTH: usize = 2998;

/// Why `raw_decode` failed: a `JSONDecodeError` (message with line, column and character
/// position, as `str(exc)` prints it), or another exception CPython lets through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    Json(String),
    Other(PyError),
}

enum Frame {
    List(Vec<PyValue>),
    Dict(IndexMap<String, PyValue>, String),
}

struct Decoder<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
    /// Containers open around the current position (the C scanner's recursion depth).
    depth: usize,
    lone_surrogate: bool,
    /// The containers CPython decodes where `json.loads` is called (2998 from Python code).
    max_depth: usize,
}

/// CPython's `RecursionError` when raising an exception inside `depth` containers needs more C
/// recursion levels than are left (`py_json::over_limit_within`, measured in rust/py-json).
fn over_limit(depth: usize, levels: &[&str], max_depth: usize) -> Option<DecodeError> {
    py_json::over_limit_within(depth, levels, max_depth)
        .map(|e| DecodeError::Other(PyError::new("RecursionError", e.message)))
}

/// `json.JSONDecoder().raw_decode(text, idx)` with `idx` as a byte offset: the value and the byte
/// offset after it. Like CPython, no whitespace is skipped before the value.
pub fn raw_decode(text: &str, start: usize) -> Result<(PyValue, usize), DecodeError> {
    let (value, end, lone_surrogate) = scan(text, start, MAX_DEPTH)?;
    if lone_surrogate {
        return Err(lone());
    }
    Ok((value, end))
}

/// The value at byte offset `start`, the offset after it, and whether a lone surrogate escape was
/// read on the way (CPython keeps it in a `str`; the value holds U+FFFD in its place).
fn scan(text: &str, start: usize, max_depth: usize) -> Result<(PyValue, usize, bool), DecodeError> {
    if start > text.len() {
        let decoder = Decoder {
            text,
            bytes: text.as_bytes(),
            pos: text.len(),
            depth: 0,
            lone_surrogate: false,
            max_depth,
        };
        return Err(decoder.decode_error("Expecting value", text.len()));
    }
    if !text.is_char_boundary(start) {
        return Err(DecodeError::Other(PyError::new(
            "ValueError",
            "byte offset is not a UTF-8 char boundary",
        )));
    }
    let mut decoder = Decoder {
        text,
        bytes: text.as_bytes(),
        pos: start,
        depth: 0,
        lone_surrogate: false,
        max_depth,
    };
    let value = decoder.decode()?;
    Ok((value, decoder.pos, decoder.lone_surrogate))
}

/// The port's refusal of a value that holds a lone surrogate: a Rust `String` cannot hold one.
fn lone() -> DecodeError {
    DecodeError::Other(PyError::new(
        "ValueError",
        "a lone surrogate escape is not supported by the port",
    ))
}

/// `json.loads(text)` for a `str`.
pub fn loads(text: &str) -> Result<PyValue, DecodeError> {
    loads_within(text, MAX_DEPTH)
}

/// [`loads`] called where CPython decodes at most `max_depth` containers: a `def` endpoint runs
/// in a worker thread with fewer C recursion levels left than Python code (rust/py-json's
/// tests/fixtures/depth.json, `thread_depth`).
pub fn loads_within(text: &str, max_depth: usize) -> Result<PyValue, DecodeError> {
    let decoder = Decoder {
        text,
        bytes: text.as_bytes(),
        pos: 0,
        depth: 0,
        lone_surrogate: false,
        max_depth,
    };
    // U+FEFF, the byte order mark, in UTF-8.
    if text.as_bytes().starts_with(&[0xef, 0xbb, 0xbf]) {
        return Err(decoder.fail("Unexpected UTF-8 BOM (decode using utf-8-sig)", 0));
    }
    let skip = |at: usize| {
        let rest = &text.as_bytes()[at..];
        at + rest
            .iter()
            .take_while(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
            .count()
    };
    let (value, end, lone_surrogate) = scan(text, skip(0), max_depth)?;
    let end = skip(end);
    // CPython checks for trailing text before anyone sees the value: "Extra data" comes first.
    if end != text.len() {
        return Err(decoder.fail("Extra data", end));
    }
    if lone_surrogate {
        return Err(lone());
    }
    Ok(value)
}

impl Decoder<'_> {
    /// A `JSONDecodeError` the C scanner raises at byte offset `at`:
    /// `msg: line L column C (char P)`.
    fn fail(&self, message: &str, at: usize) -> DecodeError {
        over_limit(self.depth, py_json::DECODE_ERROR_LEVELS, self.max_depth)
            .unwrap_or_else(|| self.decode_error(message, at))
    }

    fn decode_error(&self, message: &str, at: usize) -> DecodeError {
        let before = &self.text[..at];
        let line = before.matches('\n').count() + 1;
        let column = before
            .rfind('\n')
            .map_or(before.chars().count(), |i| before[i + 1..].chars().count())
            + 1;
        let char_pos = before.chars().count();
        DecodeError::Json(format!(
            "{message}: line {line} column {column} (char {char_pos})"
        ))
    }

    fn skip_ws(&mut self) {
        while matches!(self.bytes.get(self.pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn decode(&mut self) -> Result<PyValue, DecodeError> {
        let mut stack: Vec<Frame> = Vec::new();
        loop {
            let mut value = match self.peek() {
                Some(open @ (b'{' | b'[')) => {
                    if stack.len() >= self.max_depth {
                        let kind = if open == b'{' { "object" } else { "array" };
                        return Err(DecodeError::Other(PyError::new(
                            "RecursionError",
                            format!(
                                "maximum recursion depth exceeded while decoding a JSON {kind} from a unicode string"
                            ),
                        )));
                    }
                    self.pos += 1;
                    self.depth = stack.len() + 1;
                    self.skip_ws();
                    let close = if open == b'{' { b'}' } else { b']' };
                    if self.peek() == Some(close) {
                        self.pos += 1;
                        self.depth = stack.len();
                        if open == b'{' {
                            PyValue::Dict(IndexMap::new())
                        } else {
                            PyValue::List(Vec::new())
                        }
                    } else {
                        stack.push(if open == b'{' {
                            Frame::Dict(IndexMap::new(), self.key()?)
                        } else {
                            Frame::List(Vec::new())
                        });
                        continue;
                    }
                }
                _ => self.scalar()?,
            };
            // Hand the finished value to the open containers, closing those that end here.
            loop {
                let Some(frame) = stack.last_mut() else {
                    return Ok(value);
                };
                let close = match frame {
                    Frame::List(items) => {
                        items.push(value);
                        b']'
                    }
                    Frame::Dict(map, key) => {
                        map.insert(std::mem::take(key), value);
                        b'}'
                    }
                };
                self.skip_ws();
                match self.peek() {
                    Some(b) if b == close => {
                        self.pos += 1;
                        value = match stack.pop() {
                            Some(Frame::List(items)) => PyValue::List(items),
                            Some(Frame::Dict(map, _)) => PyValue::Dict(map),
                            None => PyValue::Null,
                        };
                        self.depth = stack.len();
                    }
                    Some(b',') => {
                        let comma = self.pos;
                        self.pos += 1;
                        self.skip_ws();
                        if self.peek() == Some(close) {
                            let kind = if close == b'}' { "object" } else { "array" };
                            let message = format!("Illegal trailing comma before end of {kind}");
                            return Err(self.fail(&message, comma));
                        }
                        if let Some(Frame::Dict(_, key)) = stack.last_mut() {
                            *key = self.key()?;
                        }
                        break;
                    }
                    _ => return Err(self.fail("Expecting ',' delimiter", self.pos)),
                }
            }
        }
    }

    /// A dict key and its `:`, up to the start of the value.
    fn key(&mut self) -> Result<String, DecodeError> {
        if self.peek() != Some(b'"') {
            return Err(self.fail(
                "Expecting property name enclosed in double quotes",
                self.pos,
            ));
        }
        let key = self.string()?;
        self.skip_ws();
        if self.peek() != Some(b':') {
            return Err(self.fail("Expecting ':' delimiter", self.pos));
        }
        self.pos += 1;
        self.skip_ws();
        Ok(key)
    }

    fn eat(&mut self, word: &str) -> bool {
        let found = self.text[self.pos..].starts_with(word);
        if found {
            self.pos += word.len();
        }
        found
    }

    /// Everything but a container; `Expecting value` where CPython's scanner stops.
    fn scalar(&mut self) -> Result<PyValue, DecodeError> {
        Ok(match self.peek() {
            Some(b'"') => PyValue::Str(self.string()?),
            _ if self.eat("null") => PyValue::Null,
            _ if self.eat("true") => PyValue::Bool(true),
            _ if self.eat("false") => PyValue::Bool(false),
            _ if self.eat("NaN") => self.constant(f64::NAN)?,
            _ if self.eat("Infinity") => self.constant(f64::INFINITY)?,
            _ if self.eat("-Infinity") => self.constant(f64::NEG_INFINITY)?,
            _ => return self.number(),
        })
    }

    /// A `NaN`/`Infinity` literal: calling the default `parse_constant` takes a C level
    /// (`py_json::CONSTANT_LEVELS`), so one inside the deepest container is `RecursionError`.
    fn constant(&self, value: f64) -> Result<PyValue, DecodeError> {
        match over_limit(self.depth, py_json::CONSTANT_LEVELS, self.max_depth) {
            Some(error) => Err(error),
            None => Ok(PyValue::Float(value)),
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        self.pos - start
    }

    /// `_match_number_unicode`: `-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][-+]?[0-9]+)?`.
    fn number(&mut self) -> Result<PyValue, DecodeError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.digits();
            }
            _ => {
                // The scanner's `StopIteration`, made a `JSONDecodeError` by `json.decoder`.
                self.pos = start;
                return Err(over_limit(self.depth, py_json::STOP_LEVELS, self.max_depth)
                    .unwrap_or_else(|| self.decode_error("Expecting value", start)));
            }
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') && self.bytes.get(self.pos + 1).is_some_and(u8::is_ascii_digit)
        {
            self.pos += 1;
            self.digits();
            is_float = true;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            let mark = self.pos;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if self.digits() == 0 {
                self.pos = mark;
            } else {
                is_float = true;
            }
        }
        let text = &self.text[start..self.pos];
        if is_float {
            // Rust and CPython both round decimal text correctly; overflow gives infinity.
            return Ok(PyValue::Float(text.parse().unwrap_or(f64::NAN)));
        }
        // A too long integer: `ValueError`, raised from C like the `StopIteration` above.
        int_from_str(text).map(PyValue::Int).map_err(|e| {
            over_limit(self.depth, py_json::STOP_LEVELS, self.max_depth)
                .unwrap_or(DecodeError::Other(e))
        })
    }

    fn hex4(&self, at: usize) -> Option<u32> {
        let quad = self.text.get(at..at + 4)?;
        if !quad.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(quad, 16).ok()
    }

    /// `scanstring` with `strict=True`; the position is at the opening quote.
    fn string(&mut self) -> Result<String, DecodeError> {
        let begin = self.pos;
        self.pos += 1;
        let mut out = String::new();
        loop {
            let run = self.pos;
            while self
                .peek()
                .is_some_and(|b| b != b'"' && b != b'\\' && b >= 0x20)
            {
                self.pos += 1;
            }
            out.push_str(&self.text[run..self.pos]);
            match self.peek() {
                None => return Err(self.fail("Unterminated string starting at", begin)),
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some(b'\\') => self.escape(begin, &mut out)?,
                Some(_) => return Err(self.fail("Invalid control character at", self.pos)),
            }
        }
    }

    fn escape(&mut self, begin: usize, out: &mut String) -> Result<(), DecodeError> {
        let simple = match self.bytes.get(self.pos + 1) {
            Some(b'"') => '"',
            Some(b'\\') => '\\',
            Some(b'/') => '/',
            Some(b'b') => '\u{8}',
            Some(b'f') => '\u{c}',
            Some(b'n') => '\n',
            Some(b'r') => '\r',
            Some(b't') => '\t',
            Some(b'u') => return self.unicode_escape(out),
            None => return Err(self.fail("Unterminated string starting at", begin)),
            Some(_) => return Err(self.fail("Invalid \\escape", self.pos)),
        };
        out.push(simple);
        self.pos += 2;
        Ok(())
    }

    /// `\uXXXX`, joined with a following `\uXXXX` low surrogate. CPython needs one more
    /// character after the four digits, and reports every fault at the `u`.
    fn unicode_escape(&mut self, out: &mut String) -> Result<(), DecodeError> {
        let u = self.pos + 1;
        let unit = match self.hex4(u + 1) {
            Some(unit) if u + 5 < self.bytes.len() => unit,
            _ => return Err(self.fail("Invalid \\uXXXX escape", u)),
        };
        self.pos = u + 5;
        let mut code = unit;
        if (0xd800..=0xdbff).contains(&unit)
            && self.text[self.pos..].starts_with("\\u")
            && self.pos + 6 < self.bytes.len()
            && let Some(low) = self
                .hex4(self.pos + 2)
                .filter(|l| (0xdc00..=0xdfff).contains(l))
        {
            self.pos += 6;
            code = 0x10000 + ((unit - 0xd800) << 10) + (low - 0xdc00);
        }
        match char::from_u32(code) {
            Some(c) => out.push(c),
            None => {
                self.lone_surrogate = true;
                out.push('\u{fffd}');
            }
        }
        Ok(())
    }
}
