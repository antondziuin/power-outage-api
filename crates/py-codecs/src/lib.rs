//! CPython 3.13 `bytes.decode(encoding, "surrogatepass")` for the UTF codecs, with the text of
//! the `UnicodeDecodeError` CPython raises, and `json.detect_encoding` (what `json.loads(bytes)`
//! decodes with).
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 1).
//! A lone surrogate, which `surrogatepass` keeps in a Python `str`, cannot be held by a Rust
//! `String`: it becomes U+FFFD. Callers that compare or print such text differ from CPython.

#![forbid(unsafe_code)]

pub mod json;

/// `json.detect_encoding(b)`: the codec `json.loads` decodes bytes with.
pub fn detect_encoding(b: &[u8]) -> &'static str {
    if b.starts_with(&[0, 0, 0xFE, 0xFF]) || b.starts_with(&[0xFF, 0xFE, 0, 0]) {
        return "utf-32";
    }
    if b.starts_with(&[0xFF, 0xFE]) || b.starts_with(&[0xFE, 0xFF]) {
        return "utf-16";
    }
    if b.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return "utf-8-sig";
    }
    match b.len() {
        n if n >= 4 && b[0] == 0 => {
            if b[1] != 0 {
                "utf-16-be"
            } else {
                "utf-32-be"
            }
        }
        n if n >= 4 && b[1] == 0 => {
            if b[2] != 0 || b[3] != 0 {
                "utf-16-le"
            } else {
                "utf-32-le"
            }
        }
        2 if b[0] == 0 => "utf-16-be",
        2 if b[1] == 0 => "utf-16-le",
        _ => "utf-8",
    }
}

/// `str(UnicodeDecodeError(...))`.
fn error(codec: &str, b: &[u8], start: usize, end: usize, reason: &str) -> String {
    if end - start == 1 {
        format!(
            "'{codec}' codec can't decode byte 0x{:02x} in position {start}: {reason}",
            b[start]
        )
    } else {
        format!(
            "'{codec}' codec can't decode bytes in position {start}-{}: {reason}",
            end - 1
        )
    }
}

/// `b.decode(encoding, "surrogatepass")` for `utf-8`, `utf-8-sig`, `utf-16`, `utf-16-le`,
/// `utf-16-be`, `utf-32`, `utf-32-le`, `utf-32-be`, each lone surrogate written as U+FFFD.
/// `Err` is the `UnicodeDecodeError` text.
pub fn decode(b: &[u8], encoding: &str) -> Result<String, String> {
    decode_with(b, encoding, '\u{FFFD}')
}

/// [`decode`] with each lone surrogate written as `lone` (one character for one surrogate, as
/// CPython's `str` holds it), so that a caller can tell where the surrogates were.
pub fn decode_with(b: &[u8], encoding: &str, lone: char) -> Result<String, String> {
    match encoding {
        "utf-8" => utf8(b, "utf-8", lone),
        // The positions of an error count from after the BOM, as `codecs.utf_8_sig` slices it.
        "utf-8-sig" => utf8(
            b.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(b),
            "utf-8",
            lone,
        ),
        "utf-16" | "utf-32" => {
            let width = if encoding == "utf-16" { 2 } else { 4 };
            let (le, be): (&[u8], &[u8]) = if width == 2 {
                (&[0xFF, 0xFE], &[0xFE, 0xFF])
            } else {
                (&[0xFF, 0xFE, 0, 0], &[0, 0, 0xFE, 0xFF])
            };
            let (big, skip) = if b.starts_with(le) {
                (false, width)
            } else if b.starts_with(be) {
                (true, width)
            } else {
                (false, 0)
            };
            // CPython names the codec by the byte order it decodes with.
            units(
                b,
                skip,
                width,
                big,
                &format!("{encoding}-{}", if big { "be" } else { "le" }),
                lone,
            )
        }
        "utf-16-le" => units(b, 0, 2, false, encoding, lone),
        "utf-16-be" => units(b, 0, 2, true, encoding, lone),
        "utf-32-le" => units(b, 0, 4, false, encoding, lone),
        "utf-32-be" => units(b, 0, 4, true, encoding, lone),
        other => Err(format!("unknown encoding: {other}")),
    }
}

fn utf8(b: &[u8], codec: &str, lone: char) -> Result<String, String> {
    let mut out = String::new();
    let mut i = 0;
    while i < b.len() {
        match std::str::from_utf8(&b[i..]) {
            Ok(rest) => {
                out.push_str(rest);
                break;
            }
            Err(e) => {
                let at = i + e.valid_up_to();
                out.push_str(std::str::from_utf8(&b[i..at]).unwrap_or_default());
                // surrogatepass: an encoded surrogate (ED A0..BF 80..BF) is kept.
                if b.len() >= at + 3
                    && b[at] == 0xED
                    && (0xA0..=0xBF).contains(&b[at + 1])
                    && (0x80..=0xBF).contains(&b[at + 2])
                {
                    out.push(lone);
                    i = at + 3;
                    continue;
                }
                return Err(match e.error_len() {
                    None => error(codec, b, at, b.len(), "unexpected end of data"),
                    Some(n) if (0x80..0xC2).contains(&b[at]) || b[at] > 0xF4 => {
                        error(codec, b, at, at + n, "invalid start byte")
                    }
                    Some(n) => error(codec, b, at, at + n, "invalid continuation byte"),
                });
            }
        }
    }
    Ok(out)
}

/// UTF-16 or UTF-32 code units from `skip` on.
fn units(
    b: &[u8],
    skip: usize,
    width: usize,
    big: bool,
    codec: &str,
    lone: char,
) -> Result<String, String> {
    let unit = |i: usize| -> u32 {
        let bytes = &b[i..i + width];
        let mut value = 0u32;
        for k in 0..width {
            let byte = u32::from(if big { bytes[k] } else { bytes[width - 1 - k] });
            value = value << 8 | byte;
        }
        value
    };
    let mut out = String::new();
    let mut i = skip;
    while i < b.len() {
        if b.len() - i < width {
            return Err(error(codec, b, i, b.len(), "truncated data"));
        }
        let u = unit(i);
        if width == 4 {
            if u > 0x10FFFF {
                return Err(error(
                    codec,
                    b,
                    i,
                    i + 4,
                    "code point not in range(0x110000)",
                ));
            }
            // Only a surrogate is not a `char` here.
            out.push(char::from_u32(u).unwrap_or(lone));
            i += 4;
            continue;
        }
        if (0xD800..0xDC00).contains(&u)
            && b.len() - i >= 4
            && (0xDC00..0xE000).contains(&unit(i + 2))
        {
            let c = 0x10000 + ((u - 0xD800) << 10) + (unit(i + 2) - 0xDC00);
            out.push(char::from_u32(c).unwrap_or('\u{FFFD}'));
            i += 4;
            continue;
        }
        // A lone surrogate passes (surrogatepass).
        out.push(char::from_u32(u).unwrap_or(lone));
        i += 2;
    }
    Ok(out)
}
