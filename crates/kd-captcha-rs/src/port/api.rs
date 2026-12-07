//! The Rust API of `kd_captcha.py` (GLOSSARY: module `kd`): the public reCAPTCHA sitekey for the
//! `/kd` widget, given only when the 423 challenge link is a real Kyiv Digital page. The server
//! never opens that link (it is single-use); only the user's browser does.
//!
//! `official_url` runs the checks of `_official_url` (kd_captcha.py:21) on CPython 3.13's
//! `urllib.parse.urlsplit` and its `hostname`, `port`, `username`, `password` properties
//! (support crate `py-net`), and on `parse_qs(keep_blank_values=True)`, ported below.

use py_net::text::{isspace, strip};
use py_net::urlsplit::urlsplit;

/// `DEFAULT_SITE_KEY` (kd_captcha.py:16).
pub const DEFAULT_SITE_KEY: &str = "6Ld578kcAAAAAK6HfcPS8WTz9mWuzEQgG3MG0HlY";

/// `_SITE_KEY_ENV` (kd_captcha.py:18).
pub const SITE_KEY_ENV: &str = "KD_RECAPTCHA_SITE_KEY";

/// `_SITE_KEY_SHAPE.match(value)`: `[A-Za-z0-9_-]{6,128}\Z` from the start of the text.
pub fn site_key_shape(value: &str) -> bool {
    let shaped = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    (6..=128).contains(&value.len()) && value.bytes().all(shaped)
}

/// `site_key(link)` (kd_captcha.py:38) with the value of `KD_RECAPTCHA_SITE_KEY` given
/// (`""` when unset): `""` for a link that is not an official challenge page, the override when
/// it has the sitekey shape, `DEFAULT_SITE_KEY` otherwise.
pub fn site_key<'a>(link: Option<&str>, override_key: &'a str) -> &'a str {
    if !link.is_some_and(official_url) {
        ""
    } else if site_key_shape(override_key) {
        override_key
    } else {
        DEFAULT_SITE_KEY
    }
}

/// [`site_key`] with the override read from the environment, as the original does on every call.
/// A value that is not Unicode cannot match the shape, so it counts as unset.
pub fn site_key_from_env(link: Option<&str>) -> String {
    let override_key = std::env::var(SITE_KEY_ENV).unwrap_or_default();
    site_key(link, &override_key).to_string()
}

/// `_official_url(link)` (kd_captcha.py:21) for a `str` link: an https link to
/// kyiv.digital (port 443 or none, no user info) at `/recaptcha`, with no fragment and exactly
/// one non-blank `c` challenge. A `ValueError` of urlsplit or `.port` makes it `false`.
pub fn official_url(link: &str) -> bool {
    let control = |c: char| isspace(c) || c < ' ' || c == '\x7f';
    if link.is_empty() || link.chars().any(control) {
        return false;
    }
    let Ok(parsed) = urlsplit(link) else {
        return false;
    };
    let challenges = query_values(&parsed.query, "c");
    parsed.scheme == "https"
        && parsed.hostname().as_deref() == Some("kyiv.digital")
        && matches!(parsed.port(), Ok(None | Some(443)))
        && parsed.path == "/recaptcha"
        && parsed.username().is_none()
        && parsed.password().is_none()
        && parsed.fragment.is_empty()
        && challenges.len() == 1
        && !strip(&challenges[0]).is_empty()
}

/// `parse_qs(query, keep_blank_values=True).get(name, [])`: the decoded values of every field
/// whose decoded name is `name`, in order. Fields split on '&' only; empty fields are skipped.
pub fn query_values(query: &str, name: &str) -> Vec<String> {
    let field = |field: &str| {
        let (key, value) = field.split_once('=').unwrap_or((field, ""));
        (unquote_plus(key) == name).then(|| unquote_plus(value))
    };
    query
        .split('&')
        .filter(|f| !f.is_empty())
        .filter_map(field)
        .collect()
}

/// `unquote_plus(text)`: '+' to space, then `unquote` with UTF-8 and errors='replace'.
pub fn unquote_plus(text: &str) -> String {
    unquote(&text.replace('+', " "))
}

/// `unquote(text)`: `%XX` escapes are decoded in each run of ASCII characters, and each run is
/// decoded as UTF-8 with U+FFFD for invalid bytes; non-ASCII characters are kept.
pub fn unquote(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let (ascii, tail) = rest.split_at(rest.find(|c: char| !c.is_ascii()).unwrap_or(rest.len()));
        out.push_str(&String::from_utf8_lossy(&percent_decode(ascii.as_bytes())));
        let (other, tail) = tail.split_at(tail.find(|c: char| c.is_ascii()).unwrap_or(tail.len()));
        out.push_str(other);
        rest = tail;
    }
    out
}

/// `_unquote_impl`: each '%' followed by two hex digits becomes that byte; others stay.
fn percent_decode(bytes: &[u8]) -> Vec<u8> {
    let hex = |i: usize| bytes.get(i).and_then(|&b| char::from(b).to_digit(16));
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match (bytes[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(high), Some(low)) => {
                out.extend(u8::try_from(high * 16 + low)); // two hex digits: always a byte
                i += 3;
            }
            (byte, _, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    out
}
