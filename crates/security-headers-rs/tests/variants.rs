//! The four policy variants written out (as `content_security_policy` of the original returns
//! them under CPython 3.13), which paths select each one, and the field order the middleware
//! leaves on the heads of P3 slice 1 (rust/notes/p3-plan.md 3.3).

use security_headers_rs::port::api;

const DEFAULT: &str = "default-src 'none'; base-uri 'none'; object-src 'none'; \
    frame-ancestors 'none'; form-action 'self'; script-src 'self'; script-src-attr 'none'; \
    style-src 'self' 'unsafe-inline'; style-src-elem 'self'; style-src-attr 'unsafe-inline'; \
    img-src 'self' data:; font-src 'self' data:; connect-src 'self'; frame-src 'none'; \
    worker-src 'none'; manifest-src 'self'";

const CAPTCHA: &str = "default-src 'none'; base-uri 'none'; object-src 'none'; \
    frame-ancestors 'none'; form-action 'self'; \
    script-src 'self' https://www.google.com/recaptcha/ https://www.gstatic.com/recaptcha/; \
    script-src-attr 'none'; style-src 'self' 'unsafe-inline'; \
    style-src-elem 'self' 'unsafe-inline'; style-src-attr 'unsafe-inline'; \
    img-src 'self' data:; font-src 'self' data:; \
    connect-src 'self' https://www.google.com/recaptcha/; \
    frame-src https://www.google.com/recaptcha/ https://recaptcha.google.com/recaptcha/; \
    worker-src 'none'; manifest-src 'self'";

const TELEGRAM: &str = "default-src 'none'; base-uri 'none'; object-src 'none'; \
    frame-ancestors 'self' https://web.telegram.org; form-action 'self'; \
    script-src 'self' https://telegram.org/js/telegram-web-app.js; script-src-attr 'none'; \
    style-src 'self' 'unsafe-inline'; style-src-elem 'self' 'unsafe-inline'; \
    style-src-attr 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; \
    connect-src 'self'; frame-src 'none'; worker-src 'none'; manifest-src 'self'";

const REDOC: &str = "default-src 'none'; base-uri 'none'; object-src 'none'; \
    frame-ancestors 'none'; form-action 'self'; script-src 'self'; script-src-attr 'none'; \
    style-src 'self' 'unsafe-inline'; style-src-elem 'self' 'unsafe-inline'; \
    style-src-attr 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; \
    connect-src 'self'; frame-src 'none'; worker-src blob:; manifest-src 'self'";

#[test]
fn default_policy() {
    for path in [
        "/",
        "/index.html",
        "/login",
        "/icons/a.svg",
        "/docs",
        "/kd/",
        "/KD",
        "/kd.htm",
        "/kd.js",
        "/telegram/",
        "/Telegram",
        "/telegram.htm",
        "/telegram.js",
        "/redoc/",
        "/REDOC",
        "/redoc.html",
        "/power/kd",
        "",
        "http://127.0.0.1/telegram",
    ] {
        assert_eq!(api::content_security_policy(path), DEFAULT, "{path:?}");
    }
}

#[test]
fn captcha_policy() {
    for path in ["/kd", "/kd.html"] {
        assert_eq!(api::content_security_policy(path), CAPTCHA, "{path:?}");
    }
}

#[test]
fn telegram_policy() {
    for path in ["/telegram", "/telegram.html"] {
        assert_eq!(api::content_security_policy(path), TELEGRAM, "{path:?}");
    }
}

#[test]
fn redoc_policy() {
    assert_eq!(api::content_security_policy("/redoc"), REDOC);
}

fn names(raw: &api::RawHeaders) -> Vec<&str> {
    raw.iter()
        .map(|(name, _)| std::str::from_utf8(name).unwrap_or("<bytes>"))
        .collect()
}

fn head(fields: &[(&str, &str)]) -> api::RawHeaders {
    fields
        .iter()
        .map(|(name, value)| (name.as_bytes().to_vec(), value.as_bytes().to_vec()))
        .collect()
}

const FILE_HEAD: [(&str, &str); 6] = [
    ("cache-control", "no-cache"),
    ("content-type", "text/css; charset=utf-8"),
    ("accept-ranges", "bytes"),
    ("content-length", "12"),
    ("last-modified", "Fri, 20 Nov 2026 08:00:00 GMT"),
    ("etag", "\"0\""),
];

#[test]
fn header_set_order() {
    let names = |path| -> Vec<&str> {
        api::security_headers(path)
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    };
    let all = [
        "Content-Security-Policy",
        "X-Content-Type-Options",
        "Referrer-Policy",
        "X-Frame-Options",
    ];
    for path in ["/", "/kd", "/redoc", "/telegram.js"] {
        assert_eq!(names(path), all, "{path:?}");
    }
    for path in ["/telegram", "/telegram.html"] {
        assert_eq!(names(path), all[..3], "{path:?}");
    }
}

#[test]
fn new_names_are_appended_in_order() {
    let raw = api::finished(&head(&FILE_HEAD), "/styles.css");
    assert_eq!(
        names(&raw),
        [
            "cache-control",
            "content-type",
            "accept-ranges",
            "content-length",
            "last-modified",
            "etag",
            "content-security-policy",
            "x-content-type-options",
            "referrer-policy",
            "x-frame-options",
        ]
    );
    assert_eq!(raw[6].1, DEFAULT.as_bytes());
    assert_eq!(raw[9].1, b"DENY");
}

#[test]
fn existing_names_keep_their_position() {
    // /login: the route's FRAME_DENY field is overwritten where it stands.
    let mut fields = FILE_HEAD.to_vec();
    fields.insert(1, ("x-frame-options", "SAMEORIGIN"));
    let raw = api::finished(&head(&fields), "/login");
    assert_eq!(
        names(&raw),
        [
            "cache-control",
            "x-frame-options",
            "content-type",
            "accept-ranges",
            "content-length",
            "last-modified",
            "etag",
            "content-security-policy",
            "x-content-type-options",
            "referrer-policy",
        ]
    );
    assert_eq!(raw[1].1, b"DENY");
}

#[test]
fn duplicates_collapse_into_the_first_field() {
    let fields = [
        ("referrer-policy", "origin"),
        ("set-cookie", "a=1"),
        ("referrer-policy", "unsafe-url"),
        ("set-cookie", "b=2"),
    ];
    let raw = api::finished(&head(&fields), "/");
    assert_eq!(
        names(&raw),
        [
            "referrer-policy",
            "set-cookie",
            "set-cookie",
            "content-security-policy",
            "x-content-type-options",
            "x-frame-options",
        ]
    );
    assert_eq!(raw[0].1, b"no-referrer");
}

#[test]
fn telegram_drops_every_frame_options_field() {
    let mut fields = FILE_HEAD.to_vec();
    fields.insert(1, ("x-frame-options", "DENY"));
    fields.push(("x-frame-options", "SAMEORIGIN"));
    for path in ["/telegram", "/telegram.html"] {
        let raw = api::finished(&head(&fields), path);
        assert!(!names(&raw).contains(&"x-frame-options"), "{path:?}");
        assert_eq!(raw.len(), FILE_HEAD.len() + 3, "{path:?}");
        assert_eq!(raw[FILE_HEAD.len()].1, TELEGRAM.as_bytes(), "{path:?}");
    }
    // Only the exact route paths: the Mini App's assets keep the field.
    let raw = api::finished(&head(&fields), "/telegram.js");
    assert_eq!(names(&raw)[1], "x-frame-options");
    assert_eq!(
        names(&raw)
            .iter()
            .filter(|n| **n == "x-frame-options")
            .count(),
        1
    );
}
