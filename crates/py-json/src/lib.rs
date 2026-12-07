//! CPython's `json.loads` and the canonical `json.dumps(value, ensure_ascii=False,
//! sort_keys=True, separators=(",", ":"))` (GLOSSARY: canonical JSON) that the original uses for
//! stored payloads and hashes (rust/notes/storage.md, section 8.1). A support crate shared by the
//! unit crates, not a unit of the original: it is proved through the units that use it
//! (journal-codec-rs `blank_house_identity` and `build_dictionary`, telegram-auth-rs) and by its
//! own tests.
//!
//! What it reproduces: `NaN`/`Infinity` literals, integers of any size (kept as their decimal
//! text, with CPython's 4300-digit limit), floats printed as `float.__repr__`, the last of
//! duplicate keys winning, CPython's escapes and error messages with their positions, its nesting
//! limit (2998 containers) and the `RecursionError` it raises instead of an error near that limit,
//! `object_pairs_hook` ([`loads_with_pairs_hook`]), and `parse_int=str, parse_float=str` with a
//! raising `parse_constant` ([`loads_numbers_as_text`]). Decoding, writing and dropping use
//! explicit stacks, so the deepest value CPython decodes needs no deep native stack
//! (tests/depth.rs runs them on a 512 KiB thread); `PyJson` implements `Drop`, so take a
//! container's contents with [`PyJson::into_dict`] and the like. The limits were measured with
//! CPython 3.13 calling `json.loads` from Python code, as the recordings do; called through more
//! C frames, CPython stops a few levels earlier (rust/py-json/make_fixtures.py).
//!
//! Not reproduced: a lone surrogate escape (a high surrogate escape without its low pair). CPython
//! keeps it in a `str`, which no stored payload can hold (it cannot be encoded to UTF-8); the
//! document is read to the end, so CPython's own errors come first, and then refused with a
//! `ValueError`.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

/// A value as `json.loads` returns it.
#[derive(Debug)]
pub enum PyJson {
    Null,
    Bool(bool),
    /// A Python `int`, as canonical decimal text (`-0` is `0`).
    Int(String),
    Float(f64),
    Str(String),
    List(Vec<PyJson>),
    /// A Python `dict`; `sort_keys=True` makes the insertion order irrelevant.
    Dict(BTreeMap<String, PyJson>),
}

impl Clone for PyJson {
    fn clone(&self) -> Self {
        enum Task<'a> {
            Visit(&'a PyJson),
            List(usize),
            Dict(&'a BTreeMap<String, PyJson>),
        }
        let mut tasks = vec![Task::Visit(self)];
        let mut done: Vec<PyJson> = Vec::new();
        while let Some(task) = tasks.pop() {
            match task {
                Task::Visit(PyJson::List(items)) => {
                    tasks.push(Task::List(items.len()));
                    tasks.extend(items.iter().rev().map(Task::Visit));
                }
                Task::Visit(PyJson::Dict(map)) => {
                    tasks.push(Task::Dict(map));
                    tasks.extend(map.values().rev().map(Task::Visit));
                }
                Task::Visit(PyJson::Null) => done.push(PyJson::Null),
                Task::Visit(PyJson::Bool(b)) => done.push(PyJson::Bool(*b)),
                Task::Visit(PyJson::Int(s)) => done.push(PyJson::Int(s.clone())),
                Task::Visit(PyJson::Float(x)) => done.push(PyJson::Float(*x)),
                Task::Visit(PyJson::Str(s)) => done.push(PyJson::Str(s.clone())),
                Task::List(n) => {
                    let items = done.split_off(done.len() - n);
                    done.push(PyJson::List(items));
                }
                Task::Dict(map) => {
                    let values = done.split_off(done.len() - map.len());
                    done.push(PyJson::Dict(map.keys().cloned().zip(values).collect()));
                }
            }
        }
        done.pop().unwrap_or(PyJson::Null)
    }
}

impl PartialEq for PyJson {
    fn eq(&self, other: &Self) -> bool {
        let mut pairs = vec![(self, other)];
        while let Some((a, b)) = pairs.pop() {
            match (a, b) {
                (PyJson::Null, PyJson::Null) => {}
                (PyJson::Bool(x), PyJson::Bool(y)) if x == y => {}
                (PyJson::Int(x), PyJson::Int(y)) if x == y => {}
                (PyJson::Float(x), PyJson::Float(y)) if x == y => {}
                (PyJson::Str(x), PyJson::Str(y)) if x == y => {}
                (PyJson::List(x), PyJson::List(y)) if x.len() == y.len() => {
                    pairs.extend(x.iter().zip(y));
                }
                (PyJson::Dict(x), PyJson::Dict(y)) if x.len() == y.len() => {
                    for ((ka, va), (kb, vb)) in x.iter().zip(y) {
                        if ka != kb {
                            return false;
                        }
                        pairs.push((va, vb));
                    }
                }
                _ => return false,
            }
        }
        true
    }
}

/// Dropping keeps its own stack: a value nested as deep as CPython decodes (2998 containers)
/// would otherwise need more than 2 MiB of native stack in a debug build.
impl Drop for PyJson {
    fn drop(&mut self) {
        let mut pending = Vec::new();
        take_children(self, &mut pending);
        while let Some(mut value) = pending.pop() {
            // Emptied first, so dropping `value` does not recurse.
            take_children(&mut value, &mut pending);
        }
    }
}

fn take_children(value: &mut PyJson, pending: &mut Vec<PyJson>) {
    match value {
        PyJson::List(items) if items.iter().any(PyJson::is_container) => {
            pending.append(items);
        }
        PyJson::Dict(map) if map.values().any(PyJson::is_container) => {
            pending.extend(std::mem::take(map).into_values());
        }
        _ => {}
    }
}

impl PyJson {
    fn is_container(&self) -> bool {
        matches!(self, PyJson::List(_) | PyJson::Dict(_))
    }

    /// The dict, or the value itself when it is something else. `PyJson` implements `Drop`, so
    /// a pattern cannot move its contents out; these take them.
    pub fn into_dict(mut self) -> Result<BTreeMap<String, PyJson>, PyJson> {
        if let PyJson::Dict(map) = &mut self {
            return Ok(std::mem::take(map));
        }
        Err(self)
    }

    /// The list, or the value itself when it is something else.
    pub fn into_list(mut self) -> Result<Vec<PyJson>, PyJson> {
        if let PyJson::List(items) = &mut self {
            return Ok(std::mem::take(items));
        }
        Err(self)
    }

    /// The string, or the value itself when it is something else.
    pub fn into_str(mut self) -> Result<String, PyJson> {
        if let PyJson::Str(text) = &mut self {
            return Ok(std::mem::take(text));
        }
        Err(self)
    }
}

/// Why `json.loads` failed: the Python exception class and its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonError {
    pub class: &'static str,
    pub message: String,
}

impl std::fmt::Display for JsonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for JsonError {}

/// CPython's `sys.get_int_max_str_digits()` default.
const INT_MAX_STR_DIGITS: usize = 4300;

/// Containers CPython 3.13 decodes nested when `json.loads` is called from Python code (C
/// recursion limit 3000; measured on the recording host: 2998 nested arrays or objects decode,
/// the next one raises `RecursionError`). Called from deeper C frames CPython stops a few levels
/// earlier; the recordings call it from Python code.
pub const MAX_DEPTH: usize = 2998;

/// The C recursion levels CPython 3.13 enters past the open containers to raise an exception
/// there, each with the text its `RecursionError` gets when that level is over [`MAX_DEPTH`]
/// (measured on the recording host; tests/fixtures/depth.json): the scanner's `StopIteration`
/// (`Expecting value`, which `json.decoder` turns into a `JSONDecodeError` at the top) and the
/// `ValueError` of a too long integer take one call; a `JSONDecodeError` the C scanner raises
/// itself is a Python class (`__init__` and `ValueError.__init__`); calling a Python
/// `object_pairs_hook` takes two levels, and an exception it raises a third.
pub const CALL: &str = " while calling a Python object";
pub const STOP_LEVELS: &[&str] = &[CALL];
pub const DECODE_ERROR_LEVELS: &[&str] = &[CALL, "", "", CALL];
pub const HOOK_CALL_LEVELS: &[&str] = &["", ""];
pub const HOOK_ERROR_LEVELS: &[&str] = &["", "", CALL];
/// A Python `parse_constant` that raises (`NaN`, `Infinity` or `-Infinity` in
/// [`loads_numbers_as_text`]): calling it and its exception take three levels, measured like the
/// others (tests/fixtures/numbers.json).
pub const CONSTANT_ERROR_LEVELS: &[&str] = &["", "", CALL];
/// The default `parse_constant` (`_CONSTANTS.__getitem__`, a builtin method called through C)
/// for `NaN`, `Infinity` and `-Infinity`: one level, so such a literal inside [`MAX_DEPTH`]
/// containers is CPython's `RecursionError` (tests/fixtures/depth.json, the `nan` shapes).
pub const CONSTANT_LEVELS: &[&str] = &[CALL];

/// CPython's `RecursionError` when entering `levels` more C levels inside `depth` containers
/// goes past the limit.
pub fn over_limit(depth: usize, levels: &[&str]) -> Option<JsonError> {
    over_limit_within(depth, levels, MAX_DEPTH)
}

/// [`over_limit`] where `json.loads` decodes at most `max_depth` containers (fewer C levels
/// are left in a worker thread: tests/fixtures/depth.json's `thread` results).
pub fn over_limit_within(depth: usize, levels: &[&str], max_depth: usize) -> Option<JsonError> {
    let level = levels
        .iter()
        .enumerate()
        .find(|(i, _)| depth + i + 1 > max_depth)?;
    Some(JsonError {
        class: "RecursionError",
        message: format!("maximum recursion depth exceeded{}", level.1),
    })
}

/// The key-value pairs of one object, in document order, as `object_pairs_hook` receives them.
pub type Pairs = Vec<(String, PyJson)>;

/// A Python `object_pairs_hook`: the value of an object from its pairs, or the exception it raises.
pub type PairsHook<'h> = &'h mut dyn FnMut(Pairs) -> Result<PyJson, JsonError>;

enum Frame {
    List(Vec<PyJson>),
    Dict(Pairs, String),
}

struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    pos: usize,
    /// Containers open around the current position (the C scanner's recursion depth).
    depth: usize,
    /// An escape gave a lone surrogate (kept as U+FFFD until the end).
    lone_surrogate: bool,
    /// [`loads_numbers_as_text`]: the message of the `ValueError` its `parse_constant` raises.
    numbers_as_text: Option<&'a str>,
    /// The containers CPython decodes where `json.loads` is called ([`MAX_DEPTH`] from Python
    /// code).
    max_depth: usize,
}

/// `json.loads(text)` for a `str`. The decoder keeps its own stack, so any nesting CPython
/// decodes is decoded here without deep recursion.
pub fn loads(text: &str) -> Result<PyJson, JsonError> {
    loads_with(text, None)
}

/// [`loads`] called where CPython decodes at most `max_depth` containers (a `def` endpoint's
/// worker thread has fewer C recursion levels left than Python code: tests/fixtures/depth.json,
/// `thread_depth`). Every recursion level of the decoder, its errors and `parse_constant` is
/// counted against that budget as against [`MAX_DEPTH`].
pub fn loads_within(text: &str, max_depth: usize) -> Result<PyJson, JsonError> {
    parse(text, None, None, max_depth)
}

/// [`loads_with_pairs_hook`] with the budget of [`loads_within`].
pub fn loads_with_pairs_hook_within(
    text: &str,
    hook: PairsHook<'_>,
    max_depth: usize,
) -> Result<PyJson, JsonError> {
    parse(text, Some(hook), None, max_depth)
}

/// `json.loads(text, object_pairs_hook=hook)` where `hook` is a Python function: it gets every
/// object's pairs in document order (empty objects too) when the object ends, and its result is
/// the object's value; an error of the hook stops the decoding there. CPython needs two C
/// recursion levels to call the hook, so an object nested deeper than 2996 raises
/// `RecursionError` there.
pub fn loads_with_pairs_hook(text: &str, hook: PairsHook<'_>) -> Result<PyJson, JsonError> {
    loads_with(text, Some(hook))
}

/// `json.loads(text, parse_int=str, parse_float=str, parse_constant=f)` where `f` is a Python
/// function raising `ValueError(constant_error)`: every number token is kept as its own text
/// (`PyJson::Str`, e.g. `"1.00"`, `"-0"`, `"1e5"`; no 4300-digit limit), while `NaN`,
/// `Infinity` and `-Infinity` raise that `ValueError` (or `RecursionError` near the nesting
/// limit, [`CONSTANT_ERROR_LEVELS`]). Booleans, null, strings and containers are as [`loads`]
/// gives them. bot_api's `telegram_compat` reads cached supplier JSON this way.
pub fn loads_numbers_as_text(text: &str, constant_error: &str) -> Result<PyJson, JsonError> {
    parse(text, None, Some(constant_error), MAX_DEPTH)
}

fn loads_with(text: &str, hook: Option<PairsHook<'_>>) -> Result<PyJson, JsonError> {
    parse(text, hook, None, MAX_DEPTH)
}

fn parse(
    text: &str,
    mut hook: Option<PairsHook<'_>>,
    numbers_as_text: Option<&str>,
    max_depth: usize,
) -> Result<PyJson, JsonError> {
    let mut parser = Parser {
        text,
        bytes: text.as_bytes(),
        pos: 0,
        depth: 0,
        lone_surrogate: false,
        numbers_as_text,
        max_depth,
    };
    if text.starts_with('\u{feff}') {
        return Err(parser.fail("Unexpected UTF-8 BOM (decode using utf-8-sig)"));
    }
    parser.skip_ws();
    let value = parser.decode(&mut hook)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(parser.fail("Extra data"));
    }
    if parser.lone_surrogate {
        // CPython keeps a lone surrogate in a `str`; a Rust `String` cannot hold one. The
        // document is read to the end first, so CPython's own errors come first.
        return Err(JsonError {
            class: "ValueError",
            message: "a lone surrogate escape is not supported by the port".into(),
        });
    }
    Ok(value)
}

/// The value of a finished object at `depth` (1 for the outermost container).
fn close_object(
    pairs: Pairs,
    depth: usize,
    hook: &mut Option<PairsHook<'_>>,
    max_depth: usize,
) -> Result<PyJson, JsonError> {
    match hook {
        Some(hook) => {
            if let Some(error) = over_limit_within(depth, HOOK_CALL_LEVELS, max_depth) {
                return Err(error);
            }
            hook(pairs)
                .map_err(|e| over_limit_within(depth, HOOK_ERROR_LEVELS, max_depth).unwrap_or(e))
        }
        // Duplicate keys: the last one wins, as in a dict.
        None => Ok(PyJson::Dict(pairs.into_iter().collect())),
    }
}

impl Parser<'_> {
    /// A `JSONDecodeError` the C scanner raises at the current position.
    fn fail(&self, message: &str) -> JsonError {
        self.fail_at(message, self.pos)
    }

    fn fail_at(&self, message: &str, at: usize) -> JsonError {
        self.over(DECODE_ERROR_LEVELS)
            .unwrap_or_else(|| self.decode_error(message, at))
    }

    /// [`over_limit_within`] at the current depth, against this call's budget.
    fn over(&self, levels: &[&str]) -> Option<JsonError> {
        over_limit_within(self.depth, levels, self.max_depth)
    }

    /// `Expecting value` at the current position: the scanner's `StopIteration`, which
    /// `json.decoder` turns into a `JSONDecodeError`.
    fn stop(&self) -> JsonError {
        self.over(STOP_LEVELS)
            .unwrap_or_else(|| self.decode_error("Expecting value", self.pos))
    }

    /// A `JSONDecodeError` with CPython's line and column.
    fn decode_error(&self, message: &str, at: usize) -> JsonError {
        let before = &self.text[..at];
        let line = before.matches('\n').count() + 1;
        let column = before
            .rfind('\n')
            .map_or(before.chars().count(), |i| before[i + 1..].chars().count())
            + 1;
        let char_pos = before.chars().count();
        JsonError {
            class: "JSONDecodeError",
            message: format!("{message}: line {line} column {column} (char {char_pos})"),
        }
    }

    fn skip_ws(&mut self) {
        while matches!(self.bytes.get(self.pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn eat(&mut self, word: &str) -> bool {
        let found = self.text[self.pos..].starts_with(word);
        if found {
            self.pos += word.len();
        }
        found
    }

    /// `scan_once` without recursion: the open containers live on `stack`.
    fn decode(&mut self, hook: &mut Option<PairsHook<'_>>) -> Result<PyJson, JsonError> {
        let mut stack: Vec<Frame> = Vec::new();
        loop {
            let mut value = match self.bytes.get(self.pos) {
                Some(&open @ (b'{' | b'[')) => {
                    if stack.len() >= self.max_depth {
                        let kind = if open == b'{' { "object" } else { "array" };
                        return Err(JsonError {
                            class: "RecursionError",
                            message: format!(
                                "maximum recursion depth exceeded while decoding a JSON {kind} from a unicode string"
                            ),
                        });
                    }
                    self.pos += 1;
                    self.depth = stack.len() + 1;
                    self.skip_ws();
                    match (open, self.bytes.get(self.pos)) {
                        (b'{', Some(b'}')) => {
                            self.pos += 1;
                            let value =
                                close_object(Vec::new(), stack.len() + 1, hook, self.max_depth)?;
                            self.depth = stack.len();
                            value
                        }
                        (b'[', Some(b']')) => {
                            self.pos += 1;
                            self.depth = stack.len();
                            PyJson::List(Vec::new())
                        }
                        (b'{', _) => {
                            let key = self.key()?;
                            stack.push(Frame::Dict(Vec::new(), key));
                            continue;
                        }
                        _ => {
                            stack.push(Frame::List(Vec::new()));
                            continue;
                        }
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
                    Frame::Dict(pairs, key) => {
                        pairs.push((std::mem::take(key), value));
                        b'}'
                    }
                };
                self.skip_ws();
                match self.bytes.get(self.pos) {
                    Some(&b) if b == close => {
                        self.pos += 1;
                        value = match stack.pop() {
                            Some(Frame::Dict(pairs, _)) => {
                                close_object(pairs, stack.len() + 1, hook, self.max_depth)?
                            }
                            Some(Frame::List(items)) => PyJson::List(items),
                            None => PyJson::Null,
                        };
                        self.depth = stack.len();
                    }
                    Some(b',') => {
                        let comma = self.pos;
                        self.pos += 1;
                        self.skip_ws();
                        if self.bytes.get(self.pos) == Some(&close) {
                            let kind = if close == b'}' { "object" } else { "array" };
                            let message = format!("Illegal trailing comma before end of {kind}");
                            return Err(self.fail_at(&message, comma));
                        }
                        if let Some(Frame::Dict(_, key)) = stack.last_mut() {
                            *key = self.key()?;
                        }
                        break;
                    }
                    _ => return Err(self.fail("Expecting ',' delimiter")),
                }
            }
        }
    }

    /// A dict key and its `:`, up to the start of the value.
    fn key(&mut self) -> Result<String, JsonError> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err(self.fail("Expecting property name enclosed in double quotes"));
        }
        let key = self.string()?;
        self.skip_ws();
        if self.bytes.get(self.pos) != Some(&b':') {
            return Err(self.fail("Expecting ':' delimiter"));
        }
        self.pos += 1;
        self.skip_ws();
        Ok(key)
    }

    /// Everything but a container; `Expecting value` where CPython's scanner stops.
    fn scalar(&mut self) -> Result<PyJson, JsonError> {
        Ok(match self.bytes.get(self.pos) {
            Some(b'"') => PyJson::Str(self.string()?),
            _ if self.eat("null") => PyJson::Null,
            _ if self.eat("true") => PyJson::Bool(true),
            _ if self.eat("false") => PyJson::Bool(false),
            _ if self.eat("NaN") => self.constant(f64::NAN)?,
            _ if self.eat("Infinity") => self.constant(f64::INFINITY)?,
            _ if self.eat("-Infinity") => self.constant(f64::NEG_INFINITY)?,
            _ => return self.number(),
        })
    }

    /// A `NaN`/`Infinity` literal: the float (calling the default `parse_constant` takes a
    /// level, [`CONSTANT_LEVELS`]), or the error of a raising `parse_constant`.
    fn constant(&self, value: f64) -> Result<PyJson, JsonError> {
        match self.numbers_as_text {
            None => match self.over(CONSTANT_LEVELS) {
                Some(error) => Err(error),
                None => Ok(PyJson::Float(value)),
            },
            Some(message) => Err(self
                .over(CONSTANT_ERROR_LEVELS)
                .unwrap_or_else(|| JsonError {
                    class: "ValueError",
                    message: message.to_string(),
                })),
        }
    }

    fn digits(&mut self) -> usize {
        let start = self.pos;
        while self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
            self.pos += 1;
        }
        self.pos - start
    }

    /// `(-?(?:0|[1-9][0-9]*))(\.[0-9]+)?([eE][-+]?[0-9]+)?` (`json.scanner.NUMBER_RE`).
    fn number(&mut self) -> Result<PyJson, JsonError> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        match self.bytes.get(self.pos) {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.digits();
            }
            _ => {
                self.pos = start;
                return Err(self.stop());
            }
        }
        let int_end = self.pos;
        let mut is_float = false;
        if self.bytes.get(self.pos) == Some(&b'.')
            && self.bytes.get(self.pos + 1).is_some_and(u8::is_ascii_digit)
        {
            self.pos += 1;
            self.digits();
            is_float = true;
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            let mark = self.pos;
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if self.digits() == 0 {
                self.pos = mark;
            } else {
                is_float = true;
            }
        }
        let text = &self.text[start..self.pos];
        if self.numbers_as_text.is_some() {
            // `parse_int=str` and `parse_float=str` get the token's text.
            return Ok(PyJson::Str(text.to_string()));
        }
        if is_float {
            // Rust and CPython both round decimal text correctly; overflow gives infinity.
            return Ok(PyJson::Float(text.parse().unwrap_or(f64::NAN)));
        }
        let digits = self.text[start..int_end].trim_start_matches('-');
        if digits.len() > INT_MAX_STR_DIGITS {
            if let Some(error) = self.over(STOP_LEVELS) {
                return Err(error);
            }
            return Err(JsonError {
                class: "ValueError",
                message: format!(
                    "Exceeds the limit ({INT_MAX_STR_DIGITS} digits) for integer string conversion: value has {} digits; use sys.set_int_max_str_digits() to increase the limit",
                    digits.len()
                ),
            });
        }
        Ok(PyJson::Int(if digits == "0" {
            digits.to_string()
        } else {
            text.to_string()
        }))
    }

    fn hex4(&self, at: usize) -> Option<u32> {
        let quad = self.text.get(at..at + 4)?;
        if !quad.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(quad, 16).ok()
    }

    /// `json.decoder.scanstring` with `strict=True`; the position is at the opening quote.
    fn string(&mut self) -> Result<String, JsonError> {
        let begin = self.pos;
        self.pos += 1;
        let mut out = String::new();
        loop {
            let Some(c) = self.text[self.pos..].chars().next() else {
                self.pos = begin;
                return Err(self.fail("Unterminated string starting at"));
            };
            match c {
                '"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                '\\' => self.escape(&mut out, begin)?,
                c if (c as u32) < 0x20 => return Err(self.fail("Invalid control character at")),
                c => {
                    out.push(c);
                    self.pos += c.len_utf8();
                }
            }
        }
    }

    fn escape(&mut self, out: &mut String, begin: usize) -> Result<(), JsonError> {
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
            None => return Err(self.fail_at("Unterminated string starting at", begin)),
            Some(_) => return Err(self.fail("Invalid \\escape")),
        };
        out.push(simple);
        self.pos += 2;
        Ok(())
    }

    /// A `\uXXXX` escape and a surrogate pair as `scanstring_unicode` reads them: errors point
    /// at the `u`; the first escape needs five characters after its `u`, a pair seven after
    /// the first escape.
    fn unicode_escape(&mut self, out: &mut String) -> Result<(), JsonError> {
        let u = self.pos + 1;
        let unit = match self.text[u + 1..].chars().take(5).count() {
            5 => self.hex4(u + 1),
            _ => None,
        };
        let Some(unit) = unit else {
            return Err(self.fail_at("Invalid \\uXXXX escape", u));
        };
        self.pos = u + 5;
        let mut code = unit;
        if (0xd800..=0xdbff).contains(&unit)
            && self.text[self.pos..].chars().take(7).count() == 7
            && self.text[self.pos..].starts_with("\\u")
        {
            let Some(low) = self.hex4(self.pos + 2) else {
                return Err(self.fail_at("Invalid \\uXXXX escape", self.pos + 1));
            };
            if (0xdc00..=0xdfff).contains(&low) {
                self.pos += 6;
                code = 0x10000 + ((unit - 0xd800) << 10) + (low - 0xdc00);
            }
        }
        let c = char::from_u32(code).unwrap_or_else(|| {
            self.lone_surrogate = true;
            char::REPLACEMENT_CHARACTER
        });
        out.push(c);
        Ok(())
    }
}

/// `float.__repr__`: the shortest digits that read back, fixed notation for exponents from
/// -5 to 15, else `1e+16` style with at least two exponent digits.
pub fn float_repr(x: f64) -> String {
    let sci = format!("{x:e}");
    let (sign, sci) = sci
        .strip_prefix('-')
        .map_or(("", sci.as_str()), |rest| ("-", rest));
    let (mantissa, exponent) = sci.split_once('e').unwrap_or((sci, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let point = exponent.parse::<i64>().unwrap_or(0) + 1;
    let len = digits.len() as i64;
    let body = if point > -4 && point <= 16 {
        if point <= 0 {
            format!("0.{}{digits}", "0".repeat((-point) as usize))
        } else if point >= len {
            format!("{digits}{}.0", "0".repeat((point - len) as usize))
        } else {
            format!(
                "{}.{}",
                &digits[..point as usize],
                &digits[point as usize..]
            )
        }
    } else {
        let rest = if len > 1 {
            format!(".{}", &digits[1..])
        } else {
            String::new()
        };
        let e = point - 1;
        format!(
            "{}{rest}e{}{:02}",
            &digits[..1],
            if e < 0 { '-' } else { '+' },
            e.abs()
        )
    };
    format!("{sign}{body}")
}

fn write_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// One step of writing canonical text.
enum Piece<'a> {
    Value(&'a PyJson),
    /// A dict key with its `:`, after a `,` unless it is the first key.
    Key(&'a str, bool),
    Close(char),
}

/// Writes `value` with an explicit stack, so any nesting `loads` returns is written without deep
/// recursion (CPython's encoder writes 2998 levels too).
fn write(out: &mut String, value: &PyJson) {
    let mut todo = vec![Piece::Value(value)];
    while let Some(piece) = todo.pop() {
        let value = match piece {
            Piece::Value(value) => value,
            Piece::Key(key, first) => {
                if !first {
                    out.push(',');
                }
                write_str(out, key);
                out.push(':');
                continue;
            }
            Piece::Close(c) => {
                out.push(c);
                continue;
            }
        };
        match value {
            PyJson::Null => out.push_str("null"),
            PyJson::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            PyJson::Int(digits) => out.push_str(digits),
            PyJson::Float(x) if x.is_nan() => out.push_str("NaN"),
            PyJson::Float(x) if x.is_infinite() => {
                out.push_str(if *x > 0.0 { "Infinity" } else { "-Infinity" })
            }
            PyJson::Float(x) => out.push_str(&float_repr(*x)),
            PyJson::Str(s) => write_str(out, s),
            PyJson::List(items) => {
                out.push('[');
                todo.push(Piece::Close(']'));
                for (i, item) in items.iter().enumerate().rev() {
                    todo.push(Piece::Value(item));
                    if i > 0 {
                        todo.push(Piece::Close(','));
                    }
                }
            }
            PyJson::Dict(map) => {
                out.push('{');
                todo.push(Piece::Close('}'));
                for (i, (key, item)) in map.iter().enumerate().rev() {
                    todo.push(Piece::Value(item));
                    todo.push(Piece::Key(key, i == 0));
                }
            }
        }
    }
}

/// The canonical text: `json.dumps(value, ensure_ascii=False, sort_keys=True,
/// separators=(",", ":"))` (`integration_db._json`, `journal_codec._canonical`).
pub fn canonical(value: &PyJson) -> String {
    let mut out = String::new();
    write(&mut out, value);
    out
}
