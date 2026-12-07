//! `_push_note(text)`, which `kd_google.py` and `yasno_google.py` share line for line since
//! commit e30f6d6: `json.loads(text)` of a push's `notification`, or `None` when it raises
//! `ValueError` or `RecursionError`, or when the decoded value holds a lone surrogate
//! (`json.dumps(note, ensure_ascii=False).encode("utf-8")` fails). CPython 3.13's `json.dumps`
//! encodes every value its `json.loads` returns (2998 levels deep), so only the surrogate check
//! remains of that step.
//!
//! py-value refuses a lone surrogate escape, which a `String` cannot hold, even where the
//! decoded value drops it (a repeated key keeps its last value). So each lone surrogate escape
//! is masked with a character of a window of 0x800 code points the text does not use, and the
//! note is `None` when the decoded value still holds one of those characters.
//!
//! How deep `json.loads` decodes depends on the C stack of its caller: CPython 3.13 counts C
//! recursion levels, one per open container and one more for the `parse_constant` call of a
//! `NaN` or `Infinity` literal. Measured with CPython 3.13.9 on the recording host, a call from
//! Python code (the recorded cases) has [`DIRECT_LEVELS`], and a push classified inside the MCS
//! listen task (`Task.__step` and the coroutine `send` take four more C levels) has
//! [`LISTEN_LEVELS`]. Production's CPython (3.12 on ARM) may have other limits.

use py_value::PyValue;

/// C recursion levels left to `json.loads` called from Python code (`py_json::MAX_DEPTH`).
pub const DIRECT_LEVELS: usize = 2998;
/// C recursion levels left to `json.loads` in `listen`'s task (`classify_push` of a push).
pub const LISTEN_LEVELS: usize = 2994;

/// Code points per mask window: one character for each of the 0x800 surrogate code units.
const WINDOW: u32 = 0x800;
/// The windows of the code space (0x11_0000 / 0x800).
const WINDOWS: usize = 544;
/// Window 0 holds ASCII (`"`, `\`, control characters); window 27 is the surrogates.
const SURROGATES: usize = 0xD800 / WINDOW as usize;

/// The `\uXXXX` escape at byte `i` of `b`, if there is one.
fn escape_at(b: &[u8], i: usize) -> Option<u32> {
    let hex = b
        .get(i + 2..i + 6)
        .filter(|h| h.iter().all(u8::is_ascii_hexdigit))?;
    let hex = std::str::from_utf8(hex).ok()?;
    (b[i..].starts_with(b"\\u")).then(|| u32::from_str_radix(hex, 16).ok())?
}

/// The first window no character of `text` falls in, raw or written as an escape (a `\uXXXX`
/// escape or an escaped surrogate pair, counted wherever it stands), other than windows 0 and 27.
fn free_window(text: &str) -> Option<u32> {
    let mut used = [false; WINDOWS];
    used[0] = true;
    used[SURROGATES] = true;
    let mut mark = |c: u32| used[(c / WINDOW) as usize] = true;
    text.chars().for_each(|c| mark(u32::from(c)));
    let b = text.as_bytes();
    for i in (0..b.len()).filter(|&i| b[i] == b'\\') {
        match (escape_at(b, i), escape_at(b, i + 6)) {
            (Some(hi @ 0xD800..=0xDBFF), Some(lo @ 0xDC00..=0xDFFF)) => {
                mark(0x1_0000 + ((hi - 0xD800) << 10) + (lo - 0xDC00));
            }
            (Some(c), _) if !(0xD800..=0xDFFF).contains(&c) => mark(c),
            _ => {}
        }
    }
    let free = used.iter().position(|u| !u)?;
    u32::try_from(free).ok().map(|k| k * WINDOW)
}

/// `text` with each lone surrogate escape `\uD800`..`\uDFFF` (as CPython's scanner pairs them)
/// replaced by the character `base + (unit - 0xD800)`; `None` when there is none. Only text
/// inside a JSON string can hold an escape; elsewhere a backslash fails either way.
pub fn mask_lone_surrogates(text: &str, base: u32) -> Option<String> {
    let b = text.as_bytes();
    let (mut out, mut last, mut i) = (String::new(), 0, 0);
    while i < b.len() {
        if b[i] != b'\\' {
            i += 1;
            continue;
        }
        match escape_at(b, i) {
            Some(0xD800..=0xDBFF) if matches!(escape_at(b, i + 6), Some(0xDC00..=0xDFFF)) => {
                i += 12
            }
            Some(unit @ 0xD800..=0xDFFF) => {
                out.push_str(&text[last..i]);
                out.extend(char::from_u32(base + unit - 0xD800));
                i += 6;
                last = i;
            }
            _ => i += 2,
        }
    }
    (last > 0).then(|| out + &text[last..])
}

/// Whether a str or a dict key in `value` holds a character of the window at `base`.
fn holds_window(value: &PyValue, base: u32) -> bool {
    let masked = |s: &str| {
        s.chars()
            .any(|c| (base..base + WINDOW).contains(&u32::from(c)))
    };
    let mut stack = vec![value];
    while let Some(value) = stack.pop() {
        match value {
            PyValue::Str(s) if masked(s) => return true,
            PyValue::List(items) => stack.extend(items),
            PyValue::Dict(map) => {
                if map.keys().any(|k| masked(k)) {
                    return true;
                }
                stack.extend(map.values());
            }
            _ => {}
        }
    }
    false
}

/// The C recursion levels CPython's scanner enters to decode `text`, a valid JSON document: one
/// per open container, one more for a `NaN`, `Infinity` or `-Infinity` literal.
pub fn scan_levels(text: &str) -> usize {
    let (mut depth, mut most, mut in_str, mut escaped) = (0usize, 0usize, false, false);
    for &b in text.as_bytes() {
        if in_str {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_str = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'[' | b'{' => {
                depth += 1;
                most = most.max(depth);
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            // Outside strings of a valid document only `NaN` and `Infinity` hold these letters.
            b'N' | b'I' => most = most.max(depth + 1),
            _ => {}
        }
    }
    most
}

/// `_push_note(text)` called from Python code ([`DIRECT_LEVELS`]).
///
/// Not reproduced: a text that holds a lone surrogate escape and characters of all 542 mask
/// windows is `None` even where the decoded value drops every lone surrogate.
pub fn push_note(text: &str) -> Option<PyValue> {
    push_note_within(text, DIRECT_LEVELS)
}

/// `_push_note(text)` where `json.loads` has `levels` C recursion levels left (at most
/// [`DIRECT_LEVELS`]): the decoded `notification` JSON, or `None` where the original returns it.
pub fn push_note_within(text: &str, levels: usize) -> Option<PyValue> {
    let base = free_window(text);
    let value = match mask_lone_surrogates(text, base.unwrap_or(WINDOW)) {
        None => py_value::loads(text).ok()?,
        Some(masked) => {
            let base = base?;
            let value = py_value::loads(&masked).ok()?;
            (!holds_window(&value, base)).then_some(value)?
        }
    };
    (scan_levels(text) <= levels).then_some(value)
}

/// `json.loads(text)` called from Python code ([`DIRECT_LEVELS`]) for a value whose strs only
/// `int()` reads (yasno_google.py's `accountIds`).
pub fn loads_masked(text: &str) -> Option<PyValue> {
    loads_masked_within(text, DIRECT_LEVELS)
}

/// `json.loads(text)` with `levels` C recursion levels left, for a value whose strs only `int()`
/// reads: each lone surrogate escape becomes a private-use character, which `int()` refuses as it
/// refuses the surrogate. `None` for any error (`ValueError`, `RecursionError`).
pub fn loads_masked_within(text: &str, levels: usize) -> Option<PyValue> {
    let masked = mask_lone_surrogates(text, 0xF_0000);
    let value = py_value::loads(masked.as_deref().unwrap_or(text)).ok()?;
    (scan_levels(text) <= levels).then_some(value)
}
