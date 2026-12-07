//! The route table, the icon snapshot and every response form of rust/notes/p3-plan.md
//! section 3.3 (with review notes 3 and 5), before the edge adds `date` and the security
//! headers. `rust/app/src/units/static_pages.rs` tests the finished heads on the wire.

use std::path::PathBuf;

use starlette_compat::{Response, Stat};
use static_pages_rs::port::api::{
    Fallback, IconFiles, LOGIN_PAGE_HEADERS, REVALIDATE, ROUTES, file_response, icon_page,
    is_icon_file_name, not_found, page,
};

/// 2025-11-20 08:00:00 UTC, an integral mtime.
const STAT: Stat = Stat {
    size: 10,
    mtime_sec: 1_763_625_600,
    mtime_nsec: 0,
};
const LAST_MODIFIED: &str = "Thu, 20 Nov 2025 08:00:00 GMT";
/// md5("1763625600.0-10"), as Starlette computes it.
const ETAG: &str = "\"580d69000039cfcc6501c3193e63441a\"";
const CONTENT: &[u8] = b"0123456789";

fn fields(response: &Response) -> Vec<(String, String)> {
    response
        .headers
        .fields()
        .iter()
        .map(|(name, value)| {
            (
                String::from_utf8(name.clone()).unwrap(),
                String::from_utf8(value.clone()).unwrap(),
            )
        })
        .collect()
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect()
}

fn answer(path: &str, range: Option<&str>, if_range: Option<&str>) -> Result<Response, Fallback> {
    let page = page(path).expect("a page");
    file_response(
        &page,
        &STAT,
        CONTENT.to_vec(),
        range.map(str::as_bytes),
        if_range.map(str::as_bytes),
    )
}

#[test]
fn every_literal_route_has_its_page_and_nothing_else_does() {
    let expected = [
        ("/", "index.html", "text/html", REVALIDATE),
        ("/index.html", "index.html", "text/html", REVALIDATE),
        ("/public.js", "public.js", "text/javascript", REVALIDATE),
        ("/common.js", "common.js", "text/javascript", REVALIDATE),
        ("/theme.js", "theme.js", "text/javascript", REVALIDATE),
        ("/styles.css", "styles.css", "text/css", REVALIDATE),
        ("/login", "login.html", "text/html", LOGIN_PAGE_HEADERS),
        ("/login.html", "login.html", "text/html", LOGIN_PAGE_HEADERS),
        ("/login.js", "login.js", "text/javascript", REVALIDATE),
        ("/login.css", "login.css", "text/css", REVALIDATE),
        ("/telegram.js", "telegram.js", "text/javascript", REVALIDATE),
        ("/telegram.css", "telegram.css", "text/css", REVALIDATE),
    ];
    for (path, file, media_type, headers) in expected {
        let page = page(path).expect(path);
        assert_eq!(page.file, PathBuf::from(file), "{path}");
        assert_eq!(page.media_type, media_type, "{path}");
        assert_eq!(page.headers, headers, "{path}");
        assert!(ROUTES.contains(&format!("GET {path}").as_str()), "{path}");
    }
    assert!(ROUTES.contains(&"GET /icons/{name}"));
    // And the two paths of the Telegram page (slice 2, tests/telegram.rs).
    assert_eq!(ROUTES.len(), expected.len() + 3);
    // /telegram and /telegram.html are an HTMLResponse, not a FileResponse page;
    // /health stays with the original (ADR-028).
    for other in [
        "/telegram",
        "/telegram.html",
        "/health",
        "/index.html/",
        "/login/",
        "/INDEX.HTML",
        "/%69ndex.html",
        "",
        "/admin",
    ] {
        assert_eq!(page(other), None, "{other}");
    }
    let icon = icon_page("elec-on.svg");
    assert_eq!(icon.file, PathBuf::from("icons").join("elec-on.svg"));
    assert_eq!(icon.media_type, "image/svg+xml");
    assert_eq!(icon.headers, REVALIDATE);
}

#[test]
fn the_glob_matches_as_cpython_3_13_does() {
    for name in ["a.svg", ".svg", ".h.svg", "x.y.svg", "é.svg", "a b.svg"] {
        assert!(is_icon_file_name(name, false), "{name}");
        assert!(is_icon_file_name(name, true), "{name}");
    }
    // Windows: re.IGNORECASE, where U+017F (long s) folds to s.
    for name in ["U.SVG", "k.sVg", "x.\u{17F}vg"] {
        assert!(!is_icon_file_name(name, false), "{name}");
        assert!(is_icon_file_name(name, true), "{name}");
    }
    for name in [
        "svg",
        "a.svgx",
        "a.svg.bak",
        "a_svg",
        "",
        "a.sv",
        "a.\u{212A}vg",
        "a.s\u{1E7F}g",
    ] {
        assert!(!is_icon_file_name(name, false), "{name}");
        assert!(!is_icon_file_name(name, true), "{name}");
    }
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("static-pages-rs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn the_icon_snapshot_lists_every_entry_type_and_tolerates_a_missing_directory() {
    let dir = scratch("icons");
    for name in ["a.svg", ".hidden.svg", "U.SVG", "b.png", "c.svg.bak"] {
        std::fs::write(dir.join(name), b"<svg/>").unwrap();
    }
    std::fs::create_dir(dir.join("d.svg")).unwrap();
    let icons = IconFiles::read(&dir);
    let mut expected = vec![".hidden.svg", "a.svg", "d.svg"];
    if cfg!(windows) {
        expected.push("U.SVG");
    }
    expected.sort_unstable();
    assert_eq!(icons.names().collect::<Vec<_>>(), expected);
    // The lookup is exact, as `name not in ICON_FILES` is.
    assert!(icons.contains("a.svg"));
    assert!(!icons.contains("A.svg"));
    assert!(!icons.contains("b.png"));
    assert_eq!(IconFiles::read(&dir.join("missing")), IconFiles::default());
    assert_eq!(IconFiles::read(&dir.join("a.svg")), IconFiles::default());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_whole_file_has_starlettes_head() {
    let response = answer("/styles.css", None, None).unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(
        fields(&response),
        pairs(&[
            ("cache-control", "no-cache"),
            ("content-type", "text/css; charset=utf-8"),
            ("accept-ranges", "bytes"),
            ("content-length", "10"),
            ("last-modified", LAST_MODIFIED),
            ("etag", ETAG),
        ])
    );
    assert_eq!(response.body, CONTENT);
    let index = answer("/", None, None).unwrap();
    assert_eq!(fields(&index)[1].1, "text/html; charset=utf-8");
    let icon = file_response(&icon_page("a.svg"), &STAT, CONTENT.to_vec(), None, None).unwrap();
    assert_eq!(fields(&icon)[1].1, "image/svg+xml");
}

#[test]
fn the_login_page_keeps_the_routes_frame_deny_fields_in_front() {
    let response = answer("/login", None, None).unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(
        fields(&response),
        pairs(&[
            ("cache-control", "no-cache"),
            ("x-frame-options", "DENY"),
            ("content-security-policy", "frame-ancestors 'none'"),
            ("content-type", "text/html; charset=utf-8"),
            ("accept-ranges", "bytes"),
            ("content-length", "10"),
            ("last-modified", LAST_MODIFIED),
            ("etag", ETAG),
        ])
    );
}

#[test]
fn one_range_gives_206_with_content_range_appended_and_the_length_in_place() {
    for (path, route_fields) in [
        ("/styles.css", &[("cache-control", "no-cache")][..]),
        (
            "/login",
            &[
                ("cache-control", "no-cache"),
                ("x-frame-options", "DENY"),
                ("content-security-policy", "frame-ancestors 'none'"),
            ][..],
        ),
    ] {
        let response = answer(path, Some("bytes=2-5"), None).unwrap();
        assert_eq!(response.status, 206, "{path}");
        let mut expected = pairs(route_fields);
        let media = if path == "/login" {
            "text/html; charset=utf-8"
        } else {
            "text/css; charset=utf-8"
        };
        expected.extend(pairs(&[
            ("content-type", media),
            ("accept-ranges", "bytes"),
            ("content-length", "4"),
            ("last-modified", LAST_MODIFIED),
            ("etag", ETAG),
            ("content-range", "bytes 2-5/10"),
        ]));
        assert_eq!(fields(&response), expected, "{path}");
        assert_eq!(response.body, b"2345", "{path}");
    }
    let suffix = answer("/common.js", Some("bytes=-3"), None).unwrap();
    assert_eq!(suffix.status, 206);
    assert_eq!(suffix.body, b"789");
}

#[test]
fn a_bad_range_is_a_new_plain_text_response_without_the_routes_headers() {
    for path in ["/styles.css", "/login"] {
        let unsatisfiable = answer(path, Some("bytes=99999999-"), None).unwrap();
        assert_eq!(unsatisfiable.status, 416, "{path}");
        assert_eq!(
            fields(&unsatisfiable),
            pairs(&[
                ("content-range", "bytes */10"),
                ("content-length", "0"),
                ("content-type", "text/plain; charset=utf-8"),
            ]),
            "{path}"
        );
        assert!(unsatisfiable.body.is_empty());
        for (range, text) in [
            ("bytes", "Malformed range header."),
            ("items=0-1", "Only support bytes range"),
            ("bytes=", "Range header: range must be requested"),
            ("bytes=5-3", "Range header: start must be less than end"),
        ] {
            let malformed = answer(path, Some(range), None).unwrap();
            assert_eq!(malformed.status, 400, "{path} {range}");
            assert_eq!(
                fields(&malformed),
                pairs(&[
                    ("content-length", &text.len().to_string()),
                    ("content-type", "text/plain; charset=utf-8"),
                ]),
                "{path} {range}"
            );
            assert_eq!(malformed.body, text.as_bytes(), "{path} {range}");
        }
    }
}

#[test]
fn if_range_decides_between_the_range_and_the_whole_file() {
    assert_eq!(
        answer("/styles.css", Some("bytes=0-1"), Some(ETAG))
            .unwrap()
            .status,
        206
    );
    assert_eq!(
        answer("/styles.css", Some("bytes=0-1"), Some(LAST_MODIFIED))
            .unwrap()
            .status,
        206
    );
    for other in ["\"other\"", "W/\"580d69000039cfcc6501c3193e63441a\"", ""] {
        let response = answer("/styles.css", Some("bytes=0-1"), Some(other)).unwrap();
        assert_eq!(response.status, 200, "{other}");
        assert_eq!(response.body, CONTENT);
    }
    // Without a Range field, If-Range alone changes nothing; nor do the conditional fields,
    // which the route never reads (there is never a 304).
    assert_eq!(
        answer("/styles.css", None, Some("\"other\""))
            .unwrap()
            .status,
        200
    );
}

#[test]
fn what_rust_cannot_answer_is_left_to_the_original() {
    assert_eq!(
        answer("/styles.css", Some("bytes=0-1,4-5"), None),
        Err(Fallback::SeveralRanges)
    );
    let page = page("/styles.css").unwrap();
    let shorter = file_response(&page, &STAT, b"012".to_vec(), None, None);
    assert_eq!(shorter, Err(Fallback::SizeChanged));
    let partial = file_response(&page, &STAT, b"012".to_vec(), Some(b"bytes=0-1"), None);
    assert_eq!(partial, Err(Fallback::SizeChanged));
    // An mtime outside what `formatdate` takes on this platform: Python raises before it sends.
    let far = Stat {
        mtime_sec: 400_000_000_000,
        ..STAT
    };
    assert!(matches!(
        file_response(&page, &far, CONTENT.to_vec(), None, None),
        Err(Fallback::Head(_))
    ));
    // A 416 or 400 needs only the stat, as in Starlette.
    let unsatisfiable = file_response(&page, &STAT, Vec::new(), Some(b"bytes=50-"), None);
    assert_eq!(unsatisfiable.unwrap().status, 416);
}

#[test]
fn an_unknown_icon_is_fastapis_404() {
    let response = not_found().unwrap();
    assert_eq!(response.status, 404);
    let body =
        "{\"detail\":\"\u{41d}\u{435} \u{437}\u{43d}\u{430}\u{439}\u{434}\u{435}\u{43d}\u{43e}\"}";
    assert_eq!(response.body, body.as_bytes());
    assert_eq!(
        fields(&response),
        pairs(&[
            ("content-length", "34"),
            ("content-type", "application/json")
        ])
    );
}
