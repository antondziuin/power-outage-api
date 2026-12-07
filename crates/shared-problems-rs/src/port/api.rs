//! The shared problems log (GLOSSARY: `SharedProblems`), `app/shared_problems.py`: WARNING and
//! higher events of the API, one UTF-8 line each (continuation lines indented by four spaces),
//! appended to a file shared with the bot under one byte-range lock on `<file>.lock`, rotated at
//! 10 MiB with five backups, with secrets masked.
//!
//! `redact` reproduces CPython's `re` on the original's patterns, written out by hand: `\b` and
//! `\w` follow `str.isalnum()`, `\d` follows `str.isdecimal()`, `\s` follows `str.isspace()`
//! (CPython 3.13's tables, from rust/py-text), and IGNORECASE folds the Kelvin sign to
//! `k`, long s to `s`, and dotted and dotless I to `i`. Each pattern is matched where CPython's
//! backtracking would match it: at every start, leftmost first, without overlaps.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
pub const BACKUP_COUNT: u64 = 5;
pub const MAX_EVENT_BYTES: usize = 64 * 1024;
pub const LOCK_TIMEOUT: Duration = Duration::from_millis(100);
/// Default bounded queue capacity for [`SharedProblemsWriter`].
pub const DEFAULT_QUEUE_CAPACITY: usize = 256;
pub const NOTICE_LOGGER: &str = "power.shared_problems";
pub const NOTICE_TEXT: &str = "Shared problem log unavailable; local logging continues.";
pub const REDACTED: &str = "[REDACTED]";
const TRUNCATED: &str = "\n    [event truncated]\n";
/// `logging.WARNING`, `logging.ERROR`, `logging.CRITICAL`.
pub const WARNING: i64 = 30;
pub const ERROR: i64 = 40;
pub const CRITICAL: i64 = 50;
/// `_SECRET_NAME`: environment variable names whose values are secrets.
const SECRET_NAMES: [&str; 10] = [
    "token",
    "password",
    "passwd",
    "secret",
    "api_key",
    "apikey",
    "credential",
    "authorization",
    "connection_string",
    "connectionstring",
];
/// `_ASSIGNMENT`'s key words: the secret names and these.
const KEY_NAMES: [&str; 4] = ["username", "user_id", "signature", "launch"];

struct WriteGate {
    busy: Mutex<bool>,
    ready: Condvar,
}

struct GateGuard<'a>(&'a WriteGate);

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        let mut busy = self.0.busy.lock().unwrap_or_else(PoisonError::into_inner);
        *busy = false;
        self.0.ready.notify_one();
    }
}

impl WriteGate {
    const fn new() -> Self {
        Self {
            busy: Mutex::new(false),
            ready: Condvar::new(),
        }
    }

    fn acquire(&self, deadline: Instant) -> io::Result<GateGuard<'_>> {
        let mut busy = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
        while *busy {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(self::busy());
            }
            let (guard, timeout) = self
                .ready
                .wait_timeout(busy, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            busy = guard;
            if *busy && timeout.timed_out() {
                return Err(self::busy());
            }
        }
        *busy = true;
        Ok(GateGuard(self))
    }
}

static WRITE_GATE: WriteGate = WriteGate::new();
static NOTICE_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// `\w` of a CPython `str` pattern: `str.isalnum()` or `_`.
pub fn is_py_word(c: char) -> bool {
    py_text::is_word(c)
}

/// `\d` of a CPython `str` pattern: `str.isdecimal()`.
pub fn is_py_decimal(c: char) -> bool {
    py_text::is_decimal(c)
}

/// `\s` of a CPython `str` pattern (`str.isspace()`): Rust's whitespace and U+001C..U+001F.
pub fn is_py_space(c: char) -> bool {
    py_text::is_space(c)
}

/// The characters CPython's IGNORECASE adds to the ASCII letters of these patterns.
fn folded(c: char) -> bool {
    matches!(c, '\u{130}' | '\u{131}' | '\u{17f}' | '\u{212a}')
}

/// `c` matches the pattern character `p` (lower case) under IGNORECASE.
fn same(c: char, p: char) -> bool {
    c.to_ascii_lowercase() == p
        || matches!(
            (p, c),
            ('i', '\u{130}' | '\u{131}') | ('s', '\u{17f}') | ('k', '\u{212a}')
        )
}

/// `[A-Za-z0-9<extra>]` under IGNORECASE.
fn class(c: char, extra: &str) -> bool {
    c.is_ascii_alphanumeric() || extra.contains(c) || folded(c)
}

/// The end of the literal `word` (lower case) at `at`, under IGNORECASE.
fn literal(t: &[char], at: usize, word: &str) -> Option<usize> {
    let mut end = at;
    for p in word.chars() {
        t.get(end).filter(|c| same(**c, p))?;
        end += 1;
    }
    Some(end)
}

/// The end of the run of `pred` characters at `at`.
fn run(t: &[char], at: usize, pred: impl Fn(char) -> bool) -> usize {
    at + t[at.min(t.len())..]
        .iter()
        .take_while(|c| pred(**c))
        .count()
}

/// `[A-Za-z0-9_-]+` at `at`.
fn token_part(t: &[char], at: usize) -> Option<usize> {
    let end = run(t, at, |c| class(c, "_-"));
    (end > at).then_some(end)
}

/// `\b` before a word character at `at`.
fn word_start(t: &[char], at: usize) -> bool {
    at == 0 || !is_py_word(t[at - 1])
}

/// The first of `words` that starts at `at`, by its end.
fn any_literal(t: &[char], at: usize, words: &[&str]) -> Option<usize> {
    words.iter().find_map(|word| literal(t, at, word))
}

/// `re.sub(pattern, replacement, text)`: `at(t, i)` is the end of the match at `i` and its
/// replacement.
fn sub(text: &str, mut at: impl FnMut(&[char], usize) -> Option<(usize, String)>) -> String {
    let t: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let (mut i, mut kept) = (0, 0);
    while i < t.len() {
        match at(&t, i) {
            Some((end, replacement)) => {
                out.extend(&t[kept..i]);
                out.push_str(&replacement);
                (i, kept) = (end, end);
            }
            None => i += 1,
        }
    }
    out.extend(&t[kept..]);
    out
}

/// `_AUTH`: `\b(Bearer|Basic)\s+[A-Za-z0-9_+/=.~-]+` -> the scheme, a space and `[REDACTED]`.
fn auth(t: &[char], i: usize) -> Option<(usize, String)> {
    let scheme = any_literal(t, i, &["bearer", "basic"]).filter(|_| word_start(t, i))?;
    let spaces = run(t, scheme, is_py_space);
    let end = run(t, spaces, |c| class(c, "_+/=.~-"));
    let kept: String = t[i..scheme].iter().collect();
    (spaces > scheme && end > spaces).then(|| (end, format!("{kept} {REDACTED}")))
}

/// `_USERINFO`: `\b([a-z][a-z0-9+.-]*://)[^\s/@]+@` -> the scheme, `[REDACTED]` and `@`.
fn userinfo(t: &[char], i: usize) -> Option<(usize, String)> {
    t.get(i)
        .filter(|c| class(**c, "") && !c.is_ascii_digit() && word_start(t, i))?;
    let sep = literal(t, run(t, i + 1, |c| class(c, "+.-")), "://")?;
    let user = run(t, sep, |c| !is_py_space(c) && c != '/' && c != '@');
    let kept: String = t[i..sep].iter().collect();
    (user > sep && t.get(user) == Some(&'@')).then(|| (user + 1, format!("{kept}{REDACTED}@")))
}

/// `_TOKEN`: Telegram bot tokens, the service, MCP and `sk-` prefixes, JWTs and `v1.` tokens.
fn token(t: &[char], i: usize) -> Option<(usize, String)> {
    if !word_start(t, i) {
        return None;
    }
    // (?:bot)?\d{5,16}:[A-Za-z0-9_-]{20,}
    let bot = [literal(t, i, "bot"), Some(i)]
        .into_iter()
        .flatten()
        .find_map(|at| {
            let digits = run(t, at, is_py_decimal);
            let ok = (5..=16).contains(&(digits - at)) && t.get(digits) == Some(&':');
            let end = run(t, digits + 1, |c| class(c, "_-"));
            (ok && end - digits > 20).then_some(end)
        });
    // (?:dtek_service_|power_mcp_|sk-)[A-Za-z0-9_-]{12,}
    let prefixed = || {
        let at = any_literal(t, i, &["dtek_service_", "power_mcp_", "sk-"])?;
        token_part(t, at).filter(|end| end - at >= 12)
    };
    // eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+ and
    // v1(?:\.|%2e|\\u002e)[A-Za-z0-9_-]+(?:\.|%2e|\\u002e)[A-Za-z0-9_-]+
    let dotted = |prefix: &str, seps: &[&str]| {
        let mut at = literal(t, i, prefix)?;
        if prefix == "eyj" {
            at = token_part(t, at)?;
        }
        for _ in 0..2 {
            at = token_part(t, any_literal(t, at, seps)?)?;
        }
        Some(at)
    };
    let end = bot
        .or_else(prefixed)
        .or_else(|| dotted("eyj", &["."]))
        .or_else(|| dotted("v1", &[".", "%2e", "\\u002e"]))?;
    Some((end, REDACTED.to_string()))
}

/// Whether `t[from..to]` contains one of `words` (lower case) under IGNORECASE.
fn contains_word(t: &[char], from: usize, to: usize, words: &[&str]) -> bool {
    (from..to).any(|at| any_literal(t, at, words).is_some_and(|end| end <= to))
}

/// The end of a quoted value at `at`: `"(?:\\.|[^"\\])*"` for `quote` `"`, likewise for `'`.
fn quoted(t: &[char], at: usize, quote: char) -> Option<usize> {
    t.get(at).filter(|c| **c == quote)?;
    let mut end = at + 1;
    loop {
        match t.get(end) {
            Some('\\') if t.get(end + 1).is_some_and(|c| *c != '\n') => end += 2,
            Some(c) if *c == quote => return Some(end + 1),
            Some(c) if *c != '\\' => end += 1,
            _ => return None,
        }
    }
}

/// The key-name run that `_ASSIGNMENT` scans last: its start, end, and whether a key word
/// starts in it at or after a position (`Some(last start)`).
type NameRun = (usize, usize, Option<usize>);

/// `_ASSIGNMENT`: `["']?\b[A-Za-z0-9_.-]*<key word>[A-Za-z0-9_.-]*["']?\s*[:=]\s*` then a quoted
/// or bare value -> the key and `[REDACTED]`. The name run is the same for every start inside
/// it, so `memo` keeps it (CPython's backtracking finds the same match).
fn assignment(t: &[char], i: usize, memo: &mut Option<NameRun>) -> Option<(usize, String)> {
    let j = if matches!(t[i], '"' | '\'') { i + 1 } else { i };
    let next = t.get(j).copied()?;
    if (j > 0 && is_py_word(t[j - 1])) == is_py_word(next) || !class(next, "_.-") {
        return None;
    }
    let (_, end, last) = match *memo {
        Some(known) if known.0 <= j && j < known.1 => known,
        _ => {
            let end = run(t, j, |c| class(c, "_.-"));
            let starts = |at: &usize| {
                let word =
                    any_literal(t, *at, &SECRET_NAMES).or_else(|| any_literal(t, *at, &KEY_NAMES));
                word.is_some_and(|stop| stop <= end)
            };
            *memo.insert((j, end, (j..end).rev().find(starts)))
        }
    };
    last.filter(|at| *at >= j)?;
    let quote = usize::from(matches!(t.get(end), Some('"' | '\'')));
    let sign = run(t, end + quote, is_py_space);
    t.get(sign).filter(|c| matches!(c, ':' | '='))?;
    let value = run(t, sign + 1, is_py_space);
    let bare = |c: char| !is_py_space(c) && !"&,;\"'<>".contains(c);
    let stop = quoted(t, value, '"')
        .or_else(|| quoted(t, value, '\''))
        .or_else(|| Some(run(t, value, bare)).filter(|stop| *stop > value))?;
    let kept: String = t[i..value].iter().collect();
    Some((stop, kept + REDACTED))
}

/// `redact`: every secret value of at least four code points (longest first; equal lengths in
/// first-seen order), then `_AUTH`, `_USERINFO`, `_TOKEN` and `_ASSIGNMENT`.
pub fn redact(text: &str, secret_values: &[impl AsRef<str>]) -> String {
    let mut secrets: Vec<&str> = Vec::new();
    for secret in secret_values.iter().map(AsRef::as_ref) {
        if secret.chars().count() >= 4 && !secrets.contains(&secret) {
            secrets.push(secret);
        }
    }
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.chars().count()));
    let mut text = text.to_string();
    for secret in secrets {
        text = text.replace(secret, REDACTED);
    }
    let text = sub(&sub(&sub(&text, auth), userinfo), token);
    let mut memo = None;
    sub(&text, |t, i| assignment(t, i, &mut memo))
}

/// One event as `format_problem` reads it from a `logging.LogRecord`.
#[derive(Clone, Copy, Debug)]
pub struct ProblemRecord<'a> {
    /// `levelno`.
    pub level: i64,
    /// `created`: Unix seconds.
    pub created: f64,
    /// `name`: the logger.
    pub name: &'a str,
    /// `getMessage()`, then `"\n"` and the formatted exception and the stack, when present.
    pub message: &'a str,
}

/// `created` cannot be a `datetime` on this platform (CPython raises ValueError, OverflowError
/// or OSError).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidTimestamp;

/// `datetime.fromtimestamp(created, timezone.utc).isoformat(timespec="milliseconds")` with `Z`.
fn utc_millis(created: f64) -> Option<String> {
    // _PyTime_DoubleToDenominator: microseconds rounded half to even.
    let mut seconds = created.trunc();
    let mut micros = ((created - seconds) * 1e6).round_ties_even();
    if micros >= 1e6 {
        (micros, seconds) = (micros - 1e6, seconds + 1.0);
    } else if micros < 0.0 {
        (micros, seconds) = (micros + 1e6, seconds - 1.0);
    }
    // The CRT's gmtime on Windows; years 1..=9999 of `datetime` elsewhere.
    let (low, high) = if cfg!(windows) {
        (-43_200.0, 32_536_850_399.0)
    } else {
        (-62_135_596_800.0, 253_402_300_799.0)
    };
    if !created.is_finite() || seconds < low || seconds > high {
        return None;
    }
    let (days, rest) = (
        (seconds as i64).div_euclid(86_400),
        (seconds as i64).rem_euclid(86_400),
    );
    // Civil date from days since 1970-01-01 (proleptic Gregorian).
    let (era, doe) = (
        (days + 719_468).div_euclid(146_097),
        (days + 719_468).rem_euclid(146_097),
    );
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (
        doy - (153 * mp + 2) / 5 + 1,
        if mp < 10 { mp + 3 } else { mp - 9 },
    );
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (h, m, s, ms) = (
        rest / 3600,
        rest % 3600 / 60,
        rest % 60,
        micros as i64 / 1000,
    );
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{ms:03}Z"
    ))
}

/// `format_problem`: the event's bytes, at most `MAX_EVENT_BYTES`.
pub fn format_problem(
    record: &ProblemRecord<'_>,
    secret_values: &[impl AsRef<str>],
) -> Result<Vec<u8>, InvalidTimestamp> {
    let level = match record.level {
        level if level >= CRITICAL => "CRITICAL",
        level if level >= ERROR => "ERROR",
        _ => "WARNING",
    };
    let stamp = utc_millis(record.created).ok_or(InvalidTimestamp)?;
    let control = |c: char| (c as u32) < 0x20 || c == '\x7f';
    let module: String = record
        .name
        .chars()
        .map(|c| if control(c) { '?' } else { c })
        .take(256)
        .collect();
    let message = redact(record.message, secret_values);
    let message = message
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\0', "?");
    let mut lines = message.split('\n');
    let first = lines.next().unwrap_or_default();
    let module = redact(&module, secret_values);
    let mut text = format!("{stamp} [API] [{level}] {module}: {first}");
    for line in lines {
        text.push_str("\n    ");
        text.push_str(line);
    }
    text.push('\n');
    if text.len() > MAX_EVENT_BYTES {
        let mut cut = MAX_EVENT_BYTES - TRUNCATED.len();
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str(TRUNCATED);
    }
    Ok(text.into_bytes())
}

/// `max_bytes` was not positive or `backups` was below 1 (the original's `ValueError`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidLimits;

impl std::fmt::Display for InvalidLimits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Shared problem log limits must be positive")
    }
}

/// `SharedProblemsHandler`: opens, rotates and appends under the lock the bot uses, and never
/// keeps the log open. Failures never reach the caller: they become one notice a minute.
#[derive(Clone)]
pub struct SharedProblems {
    pub path: PathBuf,
    pub max_bytes: u64,
    pub backups: u64,
    /// The given secrets and the values of the secret-named environment variables.
    pub secret_values: Vec<String>,
    /// The handler level (`logging.WARNING`; WARNING is the floor for writing).
    pub level: i64,
    /// Where the failure notice goes; the original logs it to `power.shared_problems`, or
    /// writes it to stderr when that logger has no handler.
    pub notice: fn(&str),
}

impl fmt::Debug for SharedProblems {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedProblems")
            .field("path", &self.path)
            .field("max_bytes", &self.max_bytes)
            .field("backups", &self.backups)
            .field("secret_values", &REDACTED)
            .field("level", &self.level)
            .field("notice", &self.notice)
            .finish()
    }
}

fn stderr_notice(text: &str) {
    let _ = writeln!(io::stderr(), "{text}");
}

/// `<path><suffix>` next to `path`.
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// `os.environ` names are upper case on Windows.
fn secret_name(name: &str) -> bool {
    let name = if cfg!(windows) {
        name.to_uppercase()
    } else {
        name.to_string()
    };
    let t: Vec<char> = name.chars().collect();
    contains_word(&t, 0, t.len(), &SECRET_NAMES)
}

fn busy() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "Shared problem log lock is busy")
}

/// `_try_file_lock`: byte `[0, 1)` of the lock file, without waiting; `None` while another
/// process (or, on Windows, another handle) holds it.
fn try_lock_byte(file: &File) -> io::Result<Option<file_guard::FileGuard<&File>>> {
    #[cfg(windows)]
    const HELD: [i32; 2] = [32, 33];
    #[cfg(unix)]
    const HELD: [i32; 3] = [libc::EACCES, libc::EAGAIN, libc::EDEADLK];
    match file_guard::try_lock(file, file_guard::Lock::Exclusive, 0, 1) {
        Ok(guard) => Ok(Some(guard)),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(e) if e.raw_os_error().is_some_and(|code| HELD.contains(&code)) => Ok(None),
        Err(e) => Err(e),
    }
}

impl SharedProblems {
    /// `SharedProblemsHandler(path, max_bytes=..., backups=..., secret_values=...)`.
    pub fn new(
        path: impl Into<PathBuf>,
        max_bytes: i64,
        backups: i64,
        mut secret_values: Vec<String>,
    ) -> Result<Self, InvalidLimits> {
        if max_bytes <= 0 || backups < 1 {
            return Err(InvalidLimits);
        }
        let environment = std::env::vars_os().filter_map(|(name, value)| {
            secret_name(name.to_str()?)
                .then(|| value.into_string().ok())
                .flatten()
        });
        secret_values.extend(environment);
        Ok(Self {
            path: path.into(),
            max_bytes: max_bytes.unsigned_abs(),
            backups: backups.unsigned_abs(),
            secret_values,
            level: WARNING,
            notice: stderr_notice,
        })
    }

    fn skipped(record: &ProblemRecord<'_>, level: i64) -> bool {
        record.level < level
            || record.name == NOTICE_LOGGER
            || record.name == "uvicorn.access"
            || record.name.starts_with("uvicorn.access.")
    }

    /// `handle`: whether the record passed the level and name filters.
    pub fn handle(&self, record: &ProblemRecord<'_>) -> bool {
        if Self::skipped(record, self.level) {
            return false;
        }
        self.emit(record);
        true
    }

    /// `emit`: write the event, or note the failure.
    pub fn emit(&self, record: &ProblemRecord<'_>) {
        if !Self::skipped(record, self.level.max(WARNING)) && self.write(record).is_err() {
            self.sink_failure();
        }
    }

    /// Non-blocking `handle`: never sleeps on lock contention (`timeout = Duration::ZERO`).
    pub fn try_handle(&self, record: &ProblemRecord<'_>) -> bool {
        if Self::skipped(record, self.level) {
            return false;
        }
        self.try_emit(record);
        true
    }

    /// Non-blocking `emit`: attempts lock acquisition once without sleeping; notes failure if busy.
    pub fn try_emit(&self, record: &ProblemRecord<'_>) {
        if !Self::skipped(record, self.level.max(WARNING))
            && self.write_with_timeout(record, Duration::ZERO).is_err()
        {
            self.sink_failure();
        }
    }

    /// Spawns a dedicated background OS thread with a bounded channel so async callers never block
    /// or sleep on file I/O or cross-process lock contention.
    pub fn spawn_writer(self, capacity: usize) -> io::Result<SharedProblemsWriter> {
        SharedProblemsWriter::new(self, capacity)
    }

    /// Writes a pre-formatted payload under the bounded cross-process lock (`LOCK_TIMEOUT`).
    pub fn write_payload(&self, payload: &[u8]) -> io::Result<()> {
        self.write_payload_with_timeout(payload, LOCK_TIMEOUT)
    }

    /// Formats and writes `record` with lock waiting strictly bounded to `timeout.min(LOCK_TIMEOUT)`.
    pub fn write_with_timeout(
        &self,
        record: &ProblemRecord<'_>,
        timeout: Duration,
    ) -> io::Result<()> {
        let payload = format_problem(record, &self.secret_values)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid timestamp"))?;
        self.write_payload_with_timeout(&payload, timeout)
    }

    fn write(&self, record: &ProblemRecord<'_>) -> io::Result<()> {
        self.write_with_timeout(record, LOCK_TIMEOUT)
    }

    fn write_payload_with_timeout(&self, payload: &[u8], timeout: Duration) -> io::Result<()> {
        let bounded = timeout.min(LOCK_TIMEOUT);
        let deadline = Instant::now() + bounded;
        let _gate = WRITE_GATE.acquire(deadline)?;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Permanent; both runtimes lock byte [0, 1), also beyond the end of the empty file.
        let mut options = OpenOptions::new();
        let lock = options
            .read(true)
            .append(true)
            .create(true)
            .open(sibling(&self.path, ".lock"))?;
        let _guard = loop {
            if let Some(guard) = try_lock_byte(&lock)? {
                break guard;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(busy());
            }
            std::thread::sleep(remaining.min(Duration::from_millis(5)));
        };
        self.append(payload)
    }

    /// `_append`: rotate when the event would pass `max_bytes`, then append it.
    fn append(&self, payload: &[u8]) -> io::Result<()> {
        let length = match fs::metadata(&self.path) {
            Ok(meta) => meta.len(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e),
        };
        if length + payload.len() as u64 > self.max_bytes {
            let backup = |number: u64| sibling(&self.path, &format!(".{number}"));
            match fs::remove_file(backup(self.backups)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            for number in (1..self.backups).rev() {
                if backup(number).exists() {
                    fs::rename(backup(number), backup(number + 1))?;
                }
            }
            if self.path.exists() {
                fs::rename(&self.path, backup(1))?;
            }
        }
        let mut stream = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&self.path)?;
        stream.write_all(payload)?;
        stream.flush()
    }

    /// `_sink_failure`: the notice at most once a minute, never blocking.
    fn sink_failure(&self) {
        let Ok(mut at) = NOTICE_AT.try_lock() else {
            return;
        };
        let now = Instant::now();
        if at.is_some_and(|at| now.duration_since(at) < Duration::from_secs(60)) {
            return;
        }
        *at = Some(now);
        (self.notice)(NOTICE_TEXT);
    }
}

enum WriterCommand {
    Payload(Vec<u8>),
    Flush(Arc<(Mutex<bool>, Condvar)>),
}

/// Non-blocking bounded background writer for [`SharedProblems`].
///
/// Formats and redacts records on the caller thread, then hands bytes to a dedicated OS thread
/// via `try_send` so async runtime workers never block or sleep on disk I/O or lock contention.
/// When the bounded queue saturates, records are dropped, `dropped()` increments, and the
/// rate-limited failure notice fires without blocking. Dropping flushes and joins cleanly.
pub struct SharedProblemsWriter {
    handler: SharedProblems,
    capacity: usize,
    tx: Option<SyncSender<WriterCommand>>,
    dropped: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
}

impl fmt::Debug for SharedProblemsWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedProblemsWriter")
            .field("handler", &self.handler)
            .field("capacity", &self.capacity)
            .field("dropped", &self.dropped())
            .finish()
    }
}

impl SharedProblemsWriter {
    pub fn new(handler: SharedProblems, capacity: usize) -> io::Result<Self> {
        let capacity = capacity.max(1);
        let (tx, rx) = mpsc::sync_channel::<WriterCommand>(capacity);
        let worker_handler = handler.clone();
        let worker = std::thread::Builder::new()
            .name("shared-problems".to_string())
            .spawn(move || {
                while let Ok(command) = rx.recv() {
                    match command {
                        WriterCommand::Payload(payload) => {
                            if worker_handler.write_payload(&payload).is_err() {
                                worker_handler.sink_failure();
                            }
                        }
                        WriterCommand::Flush(barrier) => {
                            let (lock, ready) = &*barrier;
                            let mut done = lock.lock().unwrap_or_else(PoisonError::into_inner);
                            *done = true;
                            ready.notify_all();
                        }
                    }
                }
            })?;
        Ok(Self {
            handler,
            capacity,
            tx: Some(tx),
            dropped: Arc::new(AtomicU64::new(0)),
            worker: Some(worker),
        })
    }

    /// Non-blocking `handle`: never sleeps or touches the filesystem on the calling thread.
    pub fn handle(&self, record: &ProblemRecord<'_>) -> bool {
        if SharedProblems::skipped(record, self.handler.level) {
            return false;
        }
        self.emit(record);
        true
    }

    /// Non-blocking `emit`: enqueues a formatted record via `try_send`, dropping on saturation.
    pub fn emit(&self, record: &ProblemRecord<'_>) {
        if SharedProblems::skipped(record, self.handler.level.max(WARNING)) {
            return;
        }
        let Ok(payload) = format_problem(record, &self.handler.secret_values) else {
            self.handler.sink_failure();
            return;
        };
        let Some(tx) = self.tx.as_ref() else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            self.handler.sink_failure();
            return;
        };
        match tx.try_send(WriterCommand::Payload(payload)) {
            Ok(()) => {}
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                self.handler.sink_failure();
            }
        }
    }

    /// Number of events dropped because the bounded queue was full or shut down.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Blocks the caller until all previously enqueued events have been processed by the worker.
    pub fn flush(&self) {
        let Some(tx) = self.tx.as_ref() else {
            return;
        };
        let barrier = Arc::new((Mutex::new(false), Condvar::new()));
        if tx.send(WriterCommand::Flush(Arc::clone(&barrier))).is_err() {
            return;
        }
        let (lock, ready) = &*barrier;
        let mut done = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !*done {
            done = ready.wait(done).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Drop for SharedProblemsWriter {
    fn drop(&mut self) {
        let _ = self.tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
