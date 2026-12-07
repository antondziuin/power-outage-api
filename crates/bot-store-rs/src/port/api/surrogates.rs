//! Lone surrogates in a cached supplier response, for `telegram_compat` (review of slice L3).
//!
//! CPython keeps a lone surrogate in a `str`: a `\uD800` escape its scanner does not pair, or a
//! code unit `bytes.decode(..., "surrogatepass")` keeps. A Rust `String` cannot hold one, and
//! py-json refuses such a document. So each lone surrogate becomes the character
//! `base + (unit - 0xD800)` of a window of 0x800 code points that neither the decoded text nor
//! the selected building uses: distinct surrogates stay distinct, equal ones equal, and no
//! masked key can equal the building. A value holds a lone surrogate exactly when it holds a
//! character of that window (as google-fcm's `note` does for push notes).

/// Code points per mask window: one for each of the 0x800 surrogate code units.
const WINDOW: u32 = 0x800;
/// Window 0 holds ASCII (quotes, backslashes, control characters); window 27 is the surrogates.
const SURROGATES: u32 = 0xD800 / WINDOW;

/// The text to decode and the window its lone surrogates were masked with (`None`: none).
pub struct Masked {
    pub text: String,
    pub base: Option<u32>,
}

impl Masked {
    /// Whether `text` holds a masked lone surrogate.
    pub fn holds(&self, text: &str) -> bool {
        self.base.is_some_and(|base| {
            text.chars()
                .any(|c| (base..base + WINDOW).contains(&u32::from(c)))
        })
    }
}

fn is_surrogate(c: u32) -> bool {
    (0xD800..=0xDFFF).contains(&c)
}

/// The `\uXXXX` escape at `i` of `points`, if there is one.
fn escape_at(points: &[u32], i: usize) -> Option<u32> {
    let six = points.get(i..i + 6)?;
    if six[0] != u32::from(b'\\') || six[1] != u32::from(b'u') {
        return None;
    }
    six[2..].iter().try_fold(0, |value, &c| {
        let digit = char::from_u32(c)?.to_digit(16)?;
        Some(value * 16 + digit)
    })
}

/// Lone surrogate escapes as CPython's scanner pairs them, at their positions; other escaped
/// characters (a pair combined) are marked as used.
fn escapes(points: &[u32], mut used: impl FnMut(u32)) -> Vec<(usize, u32)> {
    let (mut lone, mut i) = (Vec::new(), 0);
    while i < points.len() {
        if points[i] != u32::from(b'\\') {
            i += 1;
            continue;
        }
        match (escape_at(points, i), escape_at(points, i + 6)) {
            (Some(hi @ 0xD800..=0xDBFF), Some(lo @ 0xDC00..=0xDFFF)) => {
                used(0x1_0000 + ((hi - 0xD800) << 10) + (lo - 0xDC00));
                i += 12;
            }
            (Some(unit), _) if is_surrogate(unit) => {
                lone.push((i, unit));
                i += 6;
            }
            (Some(c), _) => {
                used(c);
                i += 6;
            }
            // An escaped backslash (or a broken escape, an error either way).
            (None, _) => i += 2,
        }
    }
    lone
}

/// The code points `bytes.decode(encoding, "surrogatepass")` gives for bytes that py-codecs
/// decodes without error: a surrogate it keeps is its code unit.
pub fn code_points(b: &[u8], encoding: &str) -> Vec<u32> {
    let mut out = Vec::new();
    if encoding.starts_with("utf-8") {
        let mut rest = match encoding {
            "utf-8-sig" => b.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(b),
            _ => b,
        };
        loop {
            let (good, bad) = match std::str::from_utf8(rest) {
                Ok(text) => (text, &[][..]),
                Err(e) => {
                    let (good, bad) = rest.split_at(e.valid_up_to());
                    (std::str::from_utf8(good).unwrap_or_default(), bad)
                }
            };
            out.extend(good.chars().map(u32::from));
            // surrogatepass keeps ED A0..BF 80..BF, the only error py-codecs let through.
            let [b0, b1, b2, ..] = bad else {
                return out;
            };
            out.push(
                (u32::from(b0 & 0x0F) << 12) | (u32::from(b1 & 0x3F) << 6) | u32::from(b2 & 0x3F),
            );
            rest = &bad[3..];
        }
    }
    let width = if encoding.starts_with("utf-16") { 2 } else { 4 };
    let (le, be): (&[u8], &[u8]) = match width {
        2 => (&[0xFF, 0xFE], &[0xFE, 0xFF]),
        _ => (&[0xFF, 0xFE, 0, 0], &[0, 0, 0xFE, 0xFF]),
    };
    let (big, skip) = match encoding {
        "utf-16" | "utf-32" if b.starts_with(le) => (false, width),
        "utf-16" | "utf-32" if b.starts_with(be) => (true, width),
        other => (other.ends_with("-be"), 0),
    };
    let units = b[skip..].chunks_exact(width).map(|c| {
        let unit = |i: usize| u32::from(c[if big { i } else { width - 1 - i }]);
        (0..width).fold(0, |value, i| (value << 8) | unit(i))
    });
    if width == 4 {
        out.extend(units);
    } else {
        let units = units.map(|u| u16::try_from(u).unwrap_or_default());
        let chars = char::decode_utf16(units);
        out.extend(chars.map(|c| c.map_or_else(|e| u32::from(e.unpaired_surrogate()), u32::from)));
    }
    out
}

/// `points` as text, each lone surrogate (raw or as an escape) masked with a window that
/// neither the decoded characters nor `avoid` use; `None` when every window is taken.
pub fn mask(points: &[u32], avoid: &str) -> Option<Masked> {
    let mut used = [false; (0x11_0000 / WINDOW) as usize];
    used[0] = true;
    used[SURROGATES as usize] = true;
    let mut mark = |c: u32| {
        if let Some(slot) = used.get_mut((c / WINDOW) as usize) {
            *slot = true;
        }
    };
    avoid.chars().for_each(|c| mark(u32::from(c)));
    points
        .iter()
        .filter(|c| !is_surrogate(**c))
        .for_each(|&c| mark(c));
    let lone = escapes(points, &mut mark);
    let raw = points.iter().any(|&c| is_surrogate(c));
    if lone.is_empty() && !raw {
        let text = points.iter().filter_map(|&c| char::from_u32(c)).collect();
        return Some(Masked { text, base: None });
    }
    let base = WINDOW * u32::try_from(used.iter().position(|u| !u)?).ok()?;
    let masked = |unit: u32| char::from_u32(base + unit - 0xD800);
    let (mut text, mut i, mut lone) = (String::new(), 0, lone.into_iter().peekable());
    while i < points.len() {
        if let Some((_, unit)) = lone.next_if(|(at, _)| *at == i) {
            text.extend(masked(unit));
            i += 6;
            continue;
        }
        let c = points[i];
        text.extend(if is_surrogate(c) {
            masked(c)
        } else {
            char::from_u32(c)
        });
        i += 1;
    }
    Some(Masked {
        text,
        base: Some(base),
    })
}
