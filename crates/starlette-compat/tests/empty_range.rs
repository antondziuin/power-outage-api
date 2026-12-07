//! A single range that is empty (`start == end`): Starlette answers 206 with no body and a
//! `content-range` whose end is `end - 1`, which is -1 for `bytes=0--1`. Checked with Starlette
//! 1.0.0 (`FileResponse` on a 10-byte file): `bytes=0--1` gives `bytes 0--1/10`, `bytes=5-4`
//! gives `bytes 5-4/10`, both with `content-length: 0`.

use starlette_compat::{FileAnswer, FileResponse, Stat};

#[test]
fn an_empty_range_keeps_pythons_negative_end() {
    let stat = Stat {
        size: 10,
        mtime_sec: 1_763_625_600,
        mtime_nsec: 0,
    };
    let file = FileResponse::new(200, &[], "text/plain", &stat).unwrap();
    for (range, content_range, start) in [
        ("bytes=0--1", "bytes 0--1/10", 0),
        ("bytes=5-4", "bytes 5-4/10", 5),
    ] {
        let answer = file.answer(Some(range.as_bytes()), None);
        let FileAnswer::Partial {
            headers,
            start: from,
            end,
        } = &answer
        else {
            panic!("{range}: {answer:?}");
        };
        assert_eq!((*from, *end), (start, start), "{range}");
        assert_eq!(
            headers.get("content-range"),
            Some(content_range.as_bytes()),
            "{range}"
        );
        assert_eq!(headers.get("content-length"), Some(&b"0"[..]), "{range}");
        assert_eq!(answer.body(b"0123456789", &stat), Some(&b""[..]), "{range}");
    }
}
