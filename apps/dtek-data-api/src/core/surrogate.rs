//! A JSON body that holds a lone surrogate (an escape like `\ud800`, or the bytes of one), which
//! CPython keeps in a `str` and py-value cannot carry (fastapi-compat's
//! `ParseError::LoneSurrogate`), read again as far as a route needs it (slices R2, R3 and R4).
//!
//! `json.loads` runs on the body's text with every lone surrogate written as a private-use
//! character the text does not otherwise hold, one character per surrogate code ([`Marks`]; an
//! escape as that character's `\uXXXX` escape, a raw surrogate as the character itself through
//! py-codecs' `decode_with`): each replacement keeps the decoded text's length in characters and
//! its nesting, so `json.loads` fails where the original fails (the 422 of `json_invalid`, the
//! 400 of a `RecursionError`). When it parses and a mark is left in the value, the original's
//! value holds the surrogate in a `str`: a route whose models refuse a `str` in every position,
//! and whose validation answer does not depend on the errors, answers its 422. When no mark is
//! left (each surrogate was in the value of a key repeated later in its object, which
//! `json.loads` drops), the value is the original's.

use fastapi_compat::body::{ParseError, loads};
use py_value::PyValue;
use request_models::ErrorDetail;

/// What `json.loads` makes of a body that holds a lone surrogate.
#[derive(Debug)]
pub enum Reread {
    /// The 400 of a body `json.loads` cannot read (or a `RecursionError`).
    Undecodable,
    /// `json_invalid` at its position.
    Invalid(Vec<ErrorDetail>),
    /// It parses and no surrogate is left in the value: `json.loads`'s value, as the original
    /// has it, for the route's ordinary validation.
    Value(PyValue),
    /// It parses: the value holds the surrogate in a `str`.
    Parses,
    /// The text cannot be read again as the original reads it (not ported).
    NotPorted,
}

/// The private-use characters a mark is taken from.
const MARKERS: std::ops::RangeInclusive<u32> = 0xE000..=0xF8FF;

/// The characters that stand for the lone surrogates of one body: each distinct surrogate code
/// has its own, and none of them is in the body otherwise (raw or escaped), so one in the parsed
/// value can only come from that surrogate.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    codes: Vec<(char, u16)>,
}

impl Marks {
    /// The surrogate code `c` stands for, if it is a mark.
    pub fn code(&self, c: char) -> Option<u16> {
        self.codes
            .iter()
            .find(|(m, _)| *m == c)
            .map(|(_, code)| *code)
    }

    /// Whether `text` holds a mark (the original's `str` holds a lone surrogate).
    pub fn in_text(&self, text: &str) -> bool {
        text.chars().any(|c| self.code(c).is_some())
    }

    /// `str(UnicodeEncodeError)` of encoding `text` as UTF-8 (`strict`), as sqlite3 raises it
    /// when it binds the parameter: the first run of lone surrogates, its code when it is one;
    /// `None` when `text` holds no mark. Positions count characters, as Python's `str` does.
    pub fn encode_error(&self, text: &str) -> Option<String> {
        let chars: Vec<char> = text.chars().collect();
        let start = chars.iter().position(|&c| self.code(c).is_some())?;
        let run = chars[start..]
            .iter()
            .take_while(|&&c| self.code(c).is_some())
            .count();
        let reason = "surrogates not allowed";
        Some(match run {
            1 => format!(
                "'utf-8' codec can't encode character '\\u{:04x}' in position {start}: {reason}",
                self.code(chars[start]).unwrap_or(0)
            ),
            _ => format!(
                "'utf-8' codec can't encode characters in position {start}-{}: {reason}",
                start + run - 1
            ),
        })
    }
}

/// `json.loads(data)` for a body that holds a lone surrogate.
pub fn reread(data: &[u8]) -> Reread {
    match marked(data) {
        Err(reread) => reread,
        Ok((Ok(value), marks)) if holds(&value, &marks) => Reread::Parses,
        Ok((Ok(value), _)) => Reread::Value(value),
        Ok((Err(ParseError::Undecodable), _)) => Reread::Undecodable,
        Ok((Err(error @ ParseError::JsonInvalid { .. }), _)) => {
            Reread::Invalid(error.detail().into_iter().collect())
        }
        Ok((Err(ParseError::LoneSurrogate), _)) => Reread::NotPorted,
    }
}

/// The value of a body [`reread`] finds [`Reread::Parses`]: `json.loads`'s value with each lone
/// surrogate left in it written as its mark (slice R4: a route whose 422 shows the errors
/// validates it, and an endpoint that only binds the `str` gets its `UnicodeEncodeError`).
pub fn kept(data: &[u8]) -> Option<(PyValue, Marks)> {
    match marked(data) {
        Ok((Ok(value), marks)) if holds(&value, &marks) => Some((value, marks)),
        _ => None,
    }
}

/// The private-use characters a body does not hold, handed out in order.
struct Free {
    used: Vec<bool>,
    next: usize,
    marks: Marks,
}

impl Free {
    /// The characters `text` holds neither as itself nor as a `\uXXXX` escape (any case).
    fn of(text: &str) -> Free {
        let mut used = vec![false; MARKERS.clone().count()];
        let mut mark = |code: u32| {
            if MARKERS.contains(&code) {
                used[(code - MARKERS.start()) as usize] = true;
            }
        };
        for (at, c) in text.char_indices() {
            mark(u32::from(c));
            if c == '\\'
                && let Some(code) = escape_code(&text[at..])
            {
                mark(u32::from(code));
            }
        }
        Free {
            used,
            next: 0,
            marks: Marks::default(),
        }
    }

    /// The next free character.
    fn take(&mut self) -> Option<char> {
        let free = self.next + self.used[self.next..].iter().position(|used| !used)?;
        self.next = free + 1;
        char::from_u32(MARKERS.start() + u32::try_from(free).ok()?)
    }

    /// The mark of surrogate `code`: the one it already has, or the next free character.
    fn mark(&mut self, code: u16) -> Option<char> {
        if let Some(&(c, _)) = self.marks.codes.iter().find(|(_, k)| *k == code) {
            return Some(c);
        }
        let c = self.take()?;
        self.marks.codes.push((c, code));
        Some(c)
    }
}

/// `json.loads` of the body's text with every lone surrogate written as its mark, and the
/// marks; or what [`reread`] answers when the text cannot be read so.
fn marked(data: &[u8]) -> Result<(Result<PyValue, ParseError>, Marks), Reread> {
    let encoding = py_codecs::detect_encoding(data);
    let Ok(text) = py_codecs::decode(data, encoding) else {
        return Err(Reread::Undecodable);
    };
    let mut free = Free::of(&text);
    // Each raw surrogate is decoded as one placeholder first, then given its code's mark.
    let Some(placeholder) = free.take() else {
        return Err(Reread::NotPorted);
    };
    let Ok(text) = py_codecs::decode_with(data, encoding, placeholder) else {
        return Err(Reread::Undecodable);
    };
    let mut codes = raw_codes(data, encoding).into_iter();
    let mut raw = String::with_capacity(text.len());
    for c in text.chars() {
        let c = match c == placeholder {
            true => codes
                .next()
                .and_then(|code| free.mark(code))
                .ok_or(Reread::NotPorted)?,
            false => c,
        };
        raw.push(c);
    }
    if codes.next().is_some() {
        return Err(Reread::NotPorted);
    }
    let text = with_escapes_marked(&raw, &mut free).ok_or(Reread::NotPorted)?;
    // The text read again as UTF-8 bytes; a NUL in its first two bytes would be read as UTF-16
    // or UTF-32 (no JSON value that holds a string starts so).
    if py_codecs::detect_encoding(text.as_bytes()) != "utf-8" {
        return Err(Reread::NotPorted);
    }
    Ok((loads(text.as_bytes()), free.marks))
}

/// The codes of the raw lone surrogates of `b` in `encoding` (json.loads' `detect_encoding`),
/// in order: those py-codecs' `decode_with` writes as its `lone` character (`surrogatepass`).
fn raw_codes(b: &[u8], encoding: &str) -> Vec<u16> {
    let (skip, width, big) = match encoding {
        "utf-8" | "utf-8-sig" => {
            // An encoded surrogate is ED A0..BF 80..BF; ED is never a continuation byte.
            return b
                .windows(3)
                .filter(|w| {
                    w[0] == 0xED && (0xA0..=0xBF).contains(&w[1]) && (0x80..=0xBF).contains(&w[2])
                })
                .map(|w| 0xD000 | u16::from(w[1] & 0x3F) << 6 | u16::from(w[2] & 0x3F))
                .collect();
        }
        "utf-16" | "utf-32" => {
            let width = if encoding == "utf-16" { 2 } else { 4 };
            let big = b.starts_with(&[0xFE, 0xFF]) || b.starts_with(&[0, 0, 0xFE, 0xFF]);
            (width, width, big)
        }
        "utf-16-le" => (0, 2, false),
        "utf-16-be" => (0, 2, true),
        "utf-32-le" => (0, 4, false),
        "utf-32-be" => (0, 4, true),
        _ => return Vec::new(),
    };
    let unit = |i: usize| -> Option<u32> {
        let bytes = b.get(i..i + width)?;
        let fold = |value: u32, byte: &u8| value << 8 | u32::from(*byte);
        Some(match big {
            true => bytes.iter().fold(0, fold),
            false => bytes.iter().rev().fold(0, fold),
        })
    };
    let mut codes = Vec::new();
    let mut i = skip;
    while let Some(u) = unit(i) {
        let low_next = || unit(i + 2).is_some_and(|n| (0xDC00..0xE000).contains(&n));
        if width == 2 && (0xD800..0xDC00).contains(&u) && low_next() {
            i += 4;
            continue;
        }
        if let Ok(code @ 0xD800..=0xDFFF) = u16::try_from(u) {
            codes.push(code);
        }
        i += width;
    }
    codes
}

/// The code of the `\uXXXX` escape at the start of `text` (a backslash, `u`, four hex digits).
fn escape_code(text: &str) -> Option<u16> {
    match (text.as_bytes().get(..2), text.get(2..6)) {
        (Some(b"\\u"), Some(hex)) if hex.bytes().all(|b| b.is_ascii_hexdigit()) => {
            u16::from_str_radix(hex, 16).ok()
        }
        _ => None,
    }
}

/// `text` with every `\uXXXX` escape of a lone surrogate (`D800`..`DFFF`, any case) written as
/// the escape of its mark, reading escapes as CPython's scanner does: a backslash and the
/// character after it, `u` taking four hex digits, a high surrogate's escape followed by a low
/// one's making a pair (kept). `None` when the free characters run out.
fn with_escapes_marked(text: &str, free: &mut Free) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        let escape = &rest[at..];
        let low_next = || matches!(escape.get(6..).and_then(escape_code), Some(0xDC00..=0xDFFF));
        let taken = match escape_code(escape) {
            Some(0xD800..=0xDBFF) if low_next() => {
                out.push_str(&escape[..12]);
                12
            }
            Some(code @ 0xD800..=0xDFFF) => {
                out.push_str(&format!("\\u{:04x}", u32::from(free.mark(code)?)));
                6
            }
            _ => {
                let taken = 1 + escape[1..].chars().next().map_or(0, char::len_utf8);
                out.push_str(&escape[..taken]);
                taken
            }
        };
        rest = &escape[taken..];
    }
    out.push_str(rest);
    Some(out)
}

/// Whether a mark is left in a string or a key of `value`.
fn holds(value: &PyValue, marks: &Marks) -> bool {
    let mut stack = vec![value];
    while let Some(value) = stack.pop() {
        match value {
            PyValue::Str(text) if marks.in_text(text) => return true,
            PyValue::List(items) => stack.extend(items),
            PyValue::Dict(map) => {
                if map.keys().any(|key| marks.in_text(key)) {
                    return true;
                }
                stack.extend(map.values());
            }
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(reread: &Reread) -> String {
        match reread {
            Reread::Value(value) => format!("value {}", py_codecs::json::dumps(value)),
            other => format!("{other:?}"),
        }
    }

    /// `json.loads` keeps the last value of a repeated key: a surrogate in an earlier one is
    /// gone from the value the original validates (ADR-033 R3 review).
    #[test]
    fn a_surrogate_json_loads_drops_leaves_the_original_value() {
        let cases: [(&[u8], &str); 9] = [
            (br#"{"a": "\ud800", "a": 5}"#, r#"value {"a":5}"#),
            (br#"{"a": "\udfff", "a": null}"#, r#"value {"a":null}"#),
            (b"{\"a\": \"\xed\xa0\x80\", \"a\": 9}", r#"value {"a":9}"#),
            (
                br#"{"a": ["\ud800"], "b": 1, "a": true}"#,
                r#"value {"a":true,"b":1}"#,
            ),
            (
                br#"{"a": "\ud800", "a": "\ud83d\ude00"}"#,
                r#"value {"a":"\ud83d\ude00"}"#,
            ),
            (br#"{"a": "\ud800", "a": 1, "b": "\udc00"}"#, "Parses"),
            (br#"{"a": 1, "a": "\ud800"}"#, "Parses"),
            (br#"{"\ud800": 1, "\ud800": 2}"#, "Parses"),
            (b"{\"a\": 1, \"\xed\xa0\x80\": 2}", "Parses"),
        ];
        for (body, expected) in cases {
            assert_eq!(
                shown(&reread(body)),
                expected,
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    /// A mark is never a character the body already holds, raw or escaped.
    #[test]
    fn the_marks_are_not_in_the_text() {
        let mut free = Free::of("abc");
        assert_eq!(free.take(), Some('\u{E000}'));
        let mut free = Free::of("\u{E000}\\uE001\\ue002 \u{E004}");
        assert_eq!(free.take(), Some('\u{E003}'));
        assert_eq!(free.mark(0xD800), Some('\u{E005}'));
        assert_eq!(free.mark(0xDC00), Some('\u{E006}'));
        assert_eq!(free.mark(0xD800), Some('\u{E005}'));
        let body = r#"{"a": "\ud800", "a": "\ue000"}"#;
        assert_eq!(shown(&reread(body.as_bytes())), r#"value {"a":"\ue000"}"#);
        let body = "{\"a\": \"\\ud800\", \"a\": \"\u{E000}\\uE001\"}";
        assert_eq!(
            shown(&reread(body.as_bytes())),
            r#"value {"a":"\ue000\ue001"}"#
        );
    }

    /// Each surrogate code keeps its own mark, raw (UTF-8, UTF-16, UTF-32) or escaped, so the
    /// original's `UnicodeEncodeError` can be named: the first run, by position in characters.
    #[test]
    fn each_surrogate_keeps_its_code() {
        let label = |body: &[u8]| -> String {
            let (value, marks) = kept(body).expect("a kept surrogate");
            let PyValue::Dict(map) = &value else {
                panic!("not a dict")
            };
            let Some(PyValue::Str(text)) = map.get("l") else {
                panic!("no label")
            };
            marks.encode_error(text).unwrap_or_default()
        };
        let one = |code: &str, at: usize| {
            format!(
                "'utf-8' codec can't encode character '\\u{code}' in position {at}: surrogates not allowed"
            )
        };
        let run = |from: usize, to: usize| {
            format!(
                "'utf-8' codec can't encode characters in position {from}-{to}: surrogates not allowed"
            )
        };
        assert_eq!(label(br#"{"l": "\ud800"}"#), one("d800", 0));
        assert_eq!(label(br#"{"l": "\ud83d\ude00x\uDFFF"}"#), one("dfff", 2));
        assert_eq!(label(br#"{"l": "a\udc00\ud800b\ud801"}"#), run(1, 2));
        assert_eq!(
            label(b"{\"l\": \"\xf0\x9f\x99\x82\xed\xbf\xbf\"}"),
            one("dfff", 1)
        );
        assert_eq!(label(b"{\"l\": \"\xed\xa0\xbd\xed\xb8\x80\"}"), run(0, 1));
        assert_eq!(
            label(br#"{"x": "\udc01", "l": "x\udbff", "y": "\udc01"}"#),
            one("dbff", 1)
        );
        let utf16 = |be: bool, units: &[u16]| -> Vec<u8> {
            let mut text: Vec<u16> = r#"{"l": "a"#.encode_utf16().collect();
            text.extend_from_slice(units);
            text.extend(r#""}"#.encode_utf16());
            text.into_iter()
                .flat_map(|u| match be {
                    true => u.to_be_bytes(),
                    false => u.to_le_bytes(),
                })
                .collect()
        };
        assert_eq!(label(&utf16(false, &[0xDABC])), one("dabc", 1));
        assert_eq!(
            label(&utf16(true, &[0xD83D, 0xDE00, 0xDC05])),
            one("dc05", 2)
        );
        let utf32: Vec<u8> = r#"{"l": ""#
            .chars()
            .map(u32::from)
            .chain([0xDD00, 0x41, 0x22, 0x7D])
            .flat_map(u32::to_le_bytes)
            .collect();
        assert_eq!(label(&utf32), one("dd00", 0));
        assert_eq!(Marks::default().encode_error("plain"), None);
    }

    /// Faults are where the original finds them: escapes and raw surrogates keep the text's
    /// length, and a pair of escapes stays one character.
    #[test]
    fn faults_keep_their_positions() {
        let invalid = |body: &[u8]| match reread(body) {
            Reread::Invalid(errors) => format!("{:?}", errors[0].loc),
            other => format!("{other:?}"),
        };
        assert_eq!(
            invalid(br#"{"a": "\ud800"} x"#),
            r#"[Key("body"), Index(16)]"#
        );
        assert_eq!(
            invalid(b"[\"\xed\xa0\x80\", x]"),
            r#"[Key("body"), Index(6)]"#
        );
        assert_eq!(
            invalid(br#"["\ud83d\ude00\ud800",]"#),
            r#"[Key("body"), Index(21)]"#
        );
        assert_eq!(
            invalid(br#"["\ud800", "\udc00", "\ud800",]"#),
            r#"[Key("body"), Index(29)]"#
        );
        let deep = format!("[\"\\ud800\", {}{}] x", "[".repeat(2994), "]".repeat(2994));
        assert!(matches!(reread(deep.as_bytes()), Reread::Undecodable));
    }
}
