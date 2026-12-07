//! Starlette 1.0's `Response.set_cookie` and `delete_cookie` (`starlette/responses.py:89-152`)
//! over CPython 3.13's `http.cookies.SimpleCookie`: the `set-cookie` field appended to the
//! response's raw headers.
//!
//! * The key must be a non-empty run of `_LegalChars` (ASCII letters, digits and
//!   ``!#$%&'*+-.^_`|~:``) and not an attribute name in any case (`CookieError`).
//! * The value is `_quote(value)`: as it is when it is a non-empty run of legal characters,
//!   else in double quotes with `"` and `\` escaped by a backslash and every other character
//!   below U+0100 outside `_LegalChars + " ()/<=>?@[]{}"` as a three-digit octal escape
//!   (`;` is `\073`); characters from U+0100 stay and then fail latin-1 (`UnicodeEncodeError`).
//! * The attributes follow in sorted name order: `Domain`, `expires`, `HttpOnly`, `Max-Age`,
//!   `Path`, `SameSite`, `Secure`; an empty value is left out. `expires` given as seconds is
//!   `_getdate(seconds)`: `time.gmtime(time.time() + seconds)` as `Wdy, DD Mon YYYY HH:MM:SS GMT`
//!   (the year `%4d`).
//! * `samesite` must be `strict`, `lax` or `none` in any case (`AssertionError`); it is written
//!   as given.
//! * The whole text is `str.strip()`ped, which can cut white space off the last attribute.

use starlette_compat::RawHeaders;
use starlette_compat::date::formatdate_secs;
use starlette_compat::headers::latin1;

const LEGAL: &str = "!#$%&'*+-.^_`|~:";
const UNESCAPED: &str = " ()/<=>?@[]{}";

/// `expires=`: seconds from now (an `int`) or a text written as it is (a `str`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expires<'a> {
    In(i64),
    Text(&'a str),
}

/// The arguments of `Response.set_cookie`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cookie<'a> {
    pub key: &'a str,
    pub value: &'a str,
    pub max_age: Option<i64>,
    pub expires: Option<Expires<'a>>,
    pub path: Option<&'a str>,
    pub domain: Option<&'a str>,
    pub secure: bool,
    pub httponly: bool,
    pub samesite: Option<&'a str>,
}

impl<'a> Cookie<'a> {
    /// `set_cookie(key, value)` with Starlette's defaults: `path="/"`, `samesite="lax"`.
    pub fn new(key: &'a str, value: &'a str) -> Self {
        Cookie {
            key,
            value,
            max_age: None,
            expires: None,
            path: Some("/"),
            domain: None,
            secure: false,
            httponly: false,
            samesite: Some("lax"),
        }
    }

    /// What `delete_cookie(key, path, domain, secure, httponly, samesite)` sets: an empty
    /// value, `max_age=0`, `expires=0`.
    pub fn deleted(self) -> Self {
        Cookie {
            value: "",
            max_age: Some(0),
            expires: Some(Expires::In(0)),
            ..self
        }
    }
}

/// What `set_cookie` raises.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CookieError {
    /// `http.cookies.CookieError`: an illegal or reserved key.
    Key,
    /// `AssertionError`: `samesite` is not strict, lax or none.
    SameSite,
    /// `time.gmtime` out of range (`OSError` on Windows, `OverflowError` elsewhere).
    Date,
    /// `UnicodeEncodeError`: the field is not latin-1.
    NotLatin1,
}

impl CookieError {
    pub fn class(self) -> &'static str {
        match self {
            CookieError::Key => "CookieError",
            CookieError::SameSite => "AssertionError",
            CookieError::Date if cfg!(windows) => "OSError",
            CookieError::Date => "OverflowError",
            CookieError::NotLatin1 => "UnicodeEncodeError",
        }
    }
}

fn is_legal(c: char) -> bool {
    c.is_ascii_alphanumeric() || LEGAL.contains(c)
}

const RESERVED: [&str; 9] = [
    "expires", "path", "comment", "domain", "max-age", "secure", "httponly", "version", "samesite",
];

/// `http.cookies._quote(text)`.
pub fn quote(text: &str) -> String {
    if !text.is_empty() && text.chars().all(is_legal) {
        return text.to_string();
    }
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if is_legal(c) || UNESCAPED.contains(c) || u32::from(c) > 0xff => out.push(c),
            c => out.push_str(&format!("\\{:03o}", u32::from(c))),
        }
    }
    out.push('"');
    out
}

/// `http.cookies._getdate(future)` at the wall-clock time `now` (`time.time()`). Not modelled:
/// a sum before 1970 (`now + future` negative), where CPython on Windows writes a wrong weekday
/// (`time.gmtime(-61.5).tm_wday` is 3) or raises `OSError` [Errno 22]. The app never gets there:
/// it sets `max_age` only (app/admin.py) and deletes with `expires=0` at the current time.
fn getdate(now: f64, future: i64) -> Result<String, CookieError> {
    let at = (now + future as f64).floor();
    if !at.is_finite() || at.abs() >= 9.2e18 {
        return Err(CookieError::Date);
    }
    let text = formatdate_secs(at as i64).map_err(|_| CookieError::Date)?;
    // formatdate writes the year as %04d, _getdate as %4d.
    let (head, rest) = text.split_at(12);
    let year = &rest[..4];
    let padded = format!("{:>4}", year.trim_start_matches('0'));
    Ok(format!("{head}{padded}{}", &rest[4..]))
}

/// The `set-cookie` value `set_cookie` writes: `cookie.output(header="").strip()` as latin-1.
pub fn set_cookie_value(cookie: &Cookie<'_>, now: f64) -> Result<Vec<u8>, CookieError> {
    let lowered = cookie.key.to_ascii_lowercase();
    if RESERVED.contains(&lowered.as_str())
        || cookie.key.is_empty()
        || !cookie.key.chars().all(is_legal)
    {
        return Err(CookieError::Key);
    }
    if let Some(samesite) = cookie.samesite
        && !matches!(py_case_lower(samesite).as_str(), "strict" | "lax" | "none")
    {
        return Err(CookieError::SameSite);
    }
    let mut parts = vec![format!("{}={}", cookie.key, quote(cookie.value))];
    if let Some(domain) = cookie.domain.filter(|d| !d.is_empty()) {
        parts.push(format!("Domain={domain}"));
    }
    match cookie.expires {
        Some(Expires::In(seconds)) => parts.push(format!("expires={}", getdate(now, seconds)?)),
        Some(Expires::Text(text)) if !text.is_empty() => parts.push(format!("expires={text}")),
        _ => {}
    }
    if cookie.httponly {
        parts.push("HttpOnly".to_string());
    }
    if let Some(max_age) = cookie.max_age {
        parts.push(format!("Max-Age={max_age}"));
    }
    if let Some(path) = cookie.path.filter(|p| !p.is_empty()) {
        parts.push(format!("Path={path}"));
    }
    if let Some(samesite) = cookie.samesite.filter(|s| !s.is_empty()) {
        parts.push(format!("SameSite={samesite}"));
    }
    if cookie.secure {
        parts.push("Secure".to_string());
    }
    let text = parts.join("; ");
    latin1(py_text::strip(&text)).map_err(|_| CookieError::NotLatin1)
}

/// `str.lower()` of an attribute text, enough to compare it with ASCII words.
fn py_case_lower(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}

/// `response.set_cookie(...)`: the field appended to `headers`.
pub fn set_cookie(
    headers: &mut RawHeaders,
    cookie: &Cookie<'_>,
    now: f64,
) -> Result<(), CookieError> {
    let value = set_cookie_value(cookie, now)?;
    headers.push_raw(b"set-cookie".to_vec(), value);
    Ok(())
}

/// `response.delete_cookie(key, path, domain, secure, httponly, samesite)`: `set_cookie` with
/// an empty value, `max_age=0` and `expires=0` (the current time).
pub fn delete_cookie(
    headers: &mut RawHeaders,
    cookie: &Cookie<'_>,
    now: f64,
) -> Result<(), CookieError> {
    set_cookie(headers, &cookie.deleted(), now)
}
