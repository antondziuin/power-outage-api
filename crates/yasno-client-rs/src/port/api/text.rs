//! `Response.text` (httpx 0.28.1): py-httpx's `text` plus the UTF-16 and UTF-32 codecs it does
//! not decode. httpx decodes with `codecs.getincrementaldecoder(encoding)(errors="replace")`;
//! plain `utf-16` / `utf-32` take the byte order from a BOM and raise CPython's
//! `UnicodeDecodeError` ("Stream does not start with BOM") without one, even with
//! `errors="replace"`. tests/api.rs proves it against `httpx.Response(...).text`.

use py_httpx::{Headers, content_charset};
use py_value::PyError;

/// A codec of the UTF-16 / UTF-32 family: its name in CPython's errors, its unit width, and the
/// byte order (`None`: from a BOM).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Wide {
    name: &'static str,
    width: usize,
    big: Option<bool>,
}

/// `encodings.normalize_encoding` of an ASCII codec name: runs of punctuation become one `_`
/// between alphanumeric runs ('.' is kept).
fn normalize(name: &str) -> String {
    let mut norm = String::new();
    let mut punct = false;
    for c in name.to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() || c == '.' {
            if punct && !norm.is_empty() {
                norm.push('_');
            }
            norm.push(c);
            punct = false;
        } else {
            punct = true;
        }
    }
    norm
}

/// The codec `codecs.lookup(charset)` finds when it is one of the family: an alias of
/// `encodings.aliases` (also with '.' as '_'), else the module of that name.
fn wide(charset: &str) -> Option<Wide> {
    #[rustfmt::skip]
    const ALIASES: [(&str, &str); 10] = [
        ("u16", "utf_16"), ("utf16", "utf_16"), ("unicodebigunmarked", "utf_16_be"),
        ("utf_16be", "utf_16_be"), ("unicodelittleunmarked", "utf_16_le"), ("utf_16le", "utf_16_le"),
        ("u32", "utf_32"), ("utf32", "utf_32"), ("utf_32be", "utf_32_be"), ("utf_32le", "utf_32_le"),
    ];
    let norm = normalize(charset);
    let alias = |n: &str| ALIASES.iter().find(|(a, _)| *a == n).map(|(_, m)| *m);
    let module = alias(&norm)
        .or_else(|| alias(&norm.replace('.', "_")))
        .unwrap_or(&norm);
    let (name, width, big) = match module {
        "utf_16" => ("utf-16", 2, None),
        "utf_16_le" => ("utf-16-le", 2, Some(false)),
        "utf_16_be" => ("utf-16-be", 2, Some(true)),
        "utf_32" => ("utf-32", 4, None),
        "utf_32_le" => ("utf-32-le", 4, Some(false)),
        "utf_32_be" => ("utf-32-be", 4, Some(true)),
        _ => return None,
    };
    Some(Wide { name, width, big })
}

/// `bytes.decode(codec, "replace")` for UTF-16 or UTF-32 in a fixed byte order: one U+FFFD per
/// unpaired surrogate unit, per UTF-32 unit out of range, and for an incomplete end.
fn decode(content: &[u8], width: usize, big: bool) -> String {
    let unit = |i: usize| {
        let b = &content[i..i + width];
        let fold = |acc: u32, &x: &u8| (acc << 8) | u32::from(x);
        if big {
            b.iter().fold(0, fold)
        } else {
            b.iter().rev().fold(0, fold)
        }
    };
    let mut out = String::with_capacity(content.len() / width);
    let mut i = 0;
    while content.len() - i >= width {
        let u = unit(i);
        i += width;
        let c = match u {
            0xD800..=0xDBFF if width == 2 => {
                if content.len() - i < 2 {
                    // "unexpected end of data": the high surrogate and what follows.
                    i = content.len();
                    None
                } else if let low @ 0xDC00..=0xDFFF = unit(i) {
                    i += 2;
                    char::from_u32(0x1_0000 + ((u - 0xD800) << 10) + (low - 0xDC00))
                } else {
                    None
                }
            }
            _ => char::from_u32(u),
        };
        out.push(c.unwrap_or('\u{FFFD}'));
    }
    if i < content.len() {
        // "truncated data".
        out.push('\u{FFFD}');
    }
    out
}

/// `Response.text`: py-httpx's [`py_httpx::text`] for every charset but the UTF-16 / UTF-32
/// family, which is decoded here, with the `UnicodeDecodeError` of a missing BOM.
pub fn response_text(headers: &Headers, content: &[u8]) -> Result<String, PyError> {
    let codec = headers
        .get("Content-Type")
        .and_then(|ct| content_charset(&ct))
        .and_then(|cs| wide(&cs));
    let Some(Wide { name, width, big }) = codec else {
        return Ok(py_httpx::text(headers, content));
    };
    if content.is_empty() {
        return Ok(String::new());
    }
    if let Some(big) = big {
        return Ok(decode(content, width, big));
    }
    if content.len() < width {
        return Ok('\u{FFFD}'.to_string());
    }
    // The BOM U+FEFF little-endian: FF FE (00 00); big-endian: (00 00) FE FF.
    let big = if content.starts_with(&[0xFF, 0xFE, 0, 0][..width]) {
        false
    } else if content.starts_with(&[0, 0, 0xFE, 0xFF][4 - width..]) {
        true
    } else {
        let end = width - 1;
        let message = format!(
            "'{name}' codec can't decode bytes in position 0-{end}: Stream does not start with BOM"
        );
        return Err(PyError::new("UnicodeDecodeError", message));
    };
    Ok(decode(&content[width..], width, big))
}
