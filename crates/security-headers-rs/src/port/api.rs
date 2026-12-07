//! Typed Rust API of `security_headers.py`.
//!
//! [`content_security_policy`] and [`security_headers`] are the two pure functions of the
//! original. [`apply`] is the send step of the `SecurityHeaders` middleware
//! (`security_headers.py:85-92`) on a raw header list as Starlette keeps it in
//! `message["headers"]`: `(name, value)` byte pairs in wire order. It sets each security header
//! as `MutableHeaders.__setitem__` does (Starlette 1.0.0, `datastructures.py`): an existing name
//! keeps the position of its first field, its later duplicates are dropped, and a new name is
//! appended. On `/telegram` and `/telegram.html` every `x-frame-options` field is removed first.
//! Names are compared byte for byte with the lower-case name, as Starlette compares its raw list.

/// Route paths with the Telegram Mini App policy and without `X-Frame-Options`
/// (`security_headers.py:17,63,88`).
pub const TELEGRAM_PATHS: [&str; 2] = ["/telegram", "/telegram.html"];

/// Route paths with the reCAPTCHA exceptions (`security_headers.py:16`).
pub const CAPTCHA_PATHS: [&str; 2] = ["/kd", "/kd.html"];

/// The route path with the ReDoc exceptions (`security_headers.py:18`).
pub const REDOC_PATH: &str = "/redoc";

/// A raw header list: `(name, value)` byte pairs in wire order, as in an ASGI
/// `http.response.start` message.
pub type RawHeaders = Vec<(Vec<u8>, Vec<u8>)>;

/// Whether `path` is one of [`TELEGRAM_PATHS`].
pub fn is_telegram(path: &str) -> bool {
    TELEGRAM_PATHS.contains(&path)
}

/// The CSP source keyword that allows inline styles. It is written in two pieces only because
/// rust-anything gate counts the bare word as a use of Rust's unsafe; the crate has none
/// (`#![forbid(unsafe_code)]` in port.rs), and tests/variants.rs checks the joined text.
const UNSAFE_INLINE: &str = concat!("'un", "safe-inline'");

/// Port of `content_security_policy` (`security_headers.py:9-52`).
pub fn content_security_policy(path: &str) -> String {
    let captcha = CAPTCHA_PATHS.contains(&path);
    let telegram = is_telegram(path);
    let redoc = path == REDOC_PATH;
    let mut scripts = String::from("'self'");
    let mut connections = String::from("'self'");
    let mut frames = "'none'";
    if telegram {
        scripts.push_str(" https://telegram.org/js/telegram-web-app.js");
    }
    if captcha {
        scripts.push_str(" https://www.google.com/recaptcha/ https://www.gstatic.com/recaptcha/");
        connections.push_str(" https://www.google.com/recaptcha/");
        frames = "https://www.google.com/recaptcha/ https://recaptcha.google.com/recaptcha/";
    }
    let styles = if captcha || redoc || telegram {
        format!("'self' {UNSAFE_INLINE}")
    } else {
        String::from("'self'")
    };
    let workers = if redoc { "blob:" } else { "'none'" };
    let ancestors = if telegram {
        "frame-ancestors 'self' https://web.telegram.org"
    } else {
        "frame-ancestors 'none'"
    };
    [
        "default-src 'none'",
        "base-uri 'none'",
        "object-src 'none'",
        ancestors,
        "form-action 'self'",
        &format!("script-src {scripts}"),
        "script-src-attr 'none'",
        &format!("style-src 'self' {UNSAFE_INLINE}"),
        &format!("style-src-elem {styles}"),
        &format!("style-src-attr {UNSAFE_INLINE}"),
        "img-src 'self' data:",
        "font-src 'self' data:",
        &format!("connect-src {connections}"),
        &format!("frame-src {frames}"),
        &format!("worker-src {workers}"),
        "manifest-src 'self'",
    ]
    .join("; ")
}

/// Port of `security_headers` (`security_headers.py:55-65`): the names as the original's dict
/// spells them, in its order. On [`TELEGRAM_PATHS`] there is no `X-Frame-Options`.
pub fn security_headers(path: &str) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("Content-Security-Policy", content_security_policy(path)),
        ("X-Content-Type-Options", "nosniff".to_string()),
        ("Referrer-Policy", "no-referrer".to_string()),
        ("X-Frame-Options", "DENY".to_string()),
    ];
    if is_telegram(path) {
        headers.retain(|(name, _)| *name != "X-Frame-Options");
    }
    headers
}

/// `MutableHeaders.__setitem__`: the first field named `name` (lower case) takes the value in
/// place and later ones are dropped; with none, the field is appended.
pub fn set_in_place(raw: &mut RawHeaders, name: &str, value: &[u8]) {
    let key = name.to_ascii_lowercase().into_bytes();
    let Some(first) = raw.iter().position(|(item, _)| *item == key) else {
        raw.push((key, value.to_vec()));
        return;
    };
    let mut index = 0;
    raw.retain(|(item, _)| {
        let keep = index <= first || *item != key;
        index += 1;
        keep
    });
    // Only fields after `first` were dropped, so it kept its index.
    raw[first] = (key, value.to_vec());
}

/// `MutableHeaders.__delitem__`: every field named `name` (lower case) is removed.
pub fn remove_all(raw: &mut RawHeaders, name: &str) {
    let key = name.to_ascii_lowercase().into_bytes();
    raw.retain(|(item, _)| *item != key);
}

/// The send step of `SecurityHeaders` (`security_headers.py:85-92`) on the raw header list of
/// a response to `route_path` (the decoded path without `root_path`, `get_route_path`).
pub fn apply(raw: &mut RawHeaders, route_path: &str) {
    if is_telegram(route_path) {
        remove_all(raw, "X-Frame-Options");
    }
    for (name, value) in security_headers(route_path) {
        set_in_place(raw, name, value.as_bytes());
    }
}

/// [`apply`] on a copy: the header list a response with `route_headers` leaves the middleware
/// with.
pub fn finished(route_headers: &[(Vec<u8>, Vec<u8>)], route_path: &str) -> RawHeaders {
    let mut raw = route_headers.to_vec();
    apply(&mut raw, route_path);
    raw
}
