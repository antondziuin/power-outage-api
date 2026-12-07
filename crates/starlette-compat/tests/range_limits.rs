//! Regression tests for `S-05`: capping multipart byte-range amplification in `starlette-compat`.

use starlette_compat::range::{MAX_RANGE_PARTS, MAX_RANGES, RangeError, parse_range_header};
use starlette_compat::{FileAnswer, FileResponse, Stat};

fn disjoint_range_header(count: usize) -> Vec<u8> {
    let specs: Vec<String> = (0..count).map(|i| format!("{0}-{0}", i * 2)).collect();
    format!("bytes={}", specs.join(",")).into_bytes()
}

#[test]
fn range_header_caps_merged_ranges_and_raw_parts() {
    let size = 1_000_000;

    // Exactly MAX_RANGES disjoint ranges is accepted.
    let at_cap = disjoint_range_header(MAX_RANGES);
    let parsed = parse_range_header(&at_cap, size).expect("MAX_RANGES allowed");
    assert_eq!(parsed.len(), MAX_RANGES);

    // MAX_RANGES + 1 disjoint ranges returns TooManyRanges.
    let over_merged = disjoint_range_header(MAX_RANGES + 1);
    assert_eq!(
        parse_range_header(&over_merged, size),
        Err(RangeError::TooManyRanges)
    );

    // Overlapping parts within MAX_RANGE_PARTS still merge into a single range.
    let overlapping_ok = format!("bytes={}", vec!["0-1"; MAX_RANGE_PARTS].join(",")).into_bytes();
    assert_eq!(parse_range_header(&overlapping_ok, size), Ok(vec![(0, 2)]));

    // More than MAX_RANGE_PARTS comma-separated parts (even overlapping or empty) stops early.
    let overlapping_over =
        format!("bytes={}", vec!["0-1"; MAX_RANGE_PARTS + 1].join(",")).into_bytes();
    assert_eq!(
        parse_range_header(&overlapping_over, size),
        Err(RangeError::TooManyRanges)
    );

    let comma_flood = format!("bytes={}", ",".repeat(10_000)).into_bytes();
    assert_eq!(
        parse_range_header(&comma_flood, size),
        Err(RangeError::TooManyRanges)
    );
}

#[test]
fn file_response_falls_back_to_full_200_on_abusive_multipart_ranges() {
    let stat = Stat {
        size: 100_000,
        mtime_sec: 1_763_625_600,
        mtime_nsec: 0,
    };
    let file = FileResponse::new(200, &[], "text/javascript", &stat).unwrap();

    // Up to MAX_RANGES still returns Multiple.
    let ok_header = disjoint_range_header(MAX_RANGES);
    match file.answer(Some(&ok_header), None) {
        FileAnswer::Multiple { ranges } => assert_eq!(ranges.len(), MAX_RANGES),
        other => panic!("expected Multiple at cap, got {other:?}"),
    }

    // Above MAX_RANGES or with 50,000 tiny ranges falls back to Full 200 (RFC 9110 §14.2).
    for abusive in [
        disjoint_range_header(MAX_RANGES + 1),
        disjoint_range_header(50_000),
    ] {
        match file.answer(Some(&abusive), None) {
            FileAnswer::Full { status, headers } => {
                assert_eq!(status, 200);
                assert_eq!(headers.get("content-length"), Some(&b"100000"[..]));
            }
            other => panic!("expected Full 200 fallback, got {other:?}"),
        }
    }
}
