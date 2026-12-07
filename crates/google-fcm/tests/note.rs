//! `push_note` and `loads_masked` (the original's `_push_note` in kd_google.py and
//! yasno_google.py). Pushes from the original are compared in rust/yasno-google-rs/tests/api.rs
//! (`lone_surrogate` fixture) and rust/kd-google-rs's recorded cases.

use google_fcm::{
    LISTEN_LEVELS, loads_masked, loads_masked_within, push_note, push_note_within, scan_levels,
};
use py_value::{PyInt, PyValue};

fn note(text: &str) -> Option<String> {
    push_note(text).map(|v| v.repr())
}

#[test]
fn a_kept_lone_surrogate_makes_the_note_none() {
    assert_eq!(note("{\"title\": \"t\", \"x\": \"\\ud83d\"}"), None);
    assert_eq!(note("{\"title\": [\"\\ude00\"]}"), None);
    assert_eq!(note("{\"\\ud83d\": 1, \"\\ud83d\": 2}"), None);
    assert_eq!(note("\"\\ud83d\""), None);
}

#[test]
fn a_dropped_lone_surrogate_keeps_the_note() {
    let kept = note("{\"x\": \"\\ud83d\", \"x\": 1, \"title\": \"dup\"}");
    assert_eq!(kept.as_deref(), Some("{'x': 1, 'title': 'dup'}"));
    let kept = note("{\"x\": {\"\\ude00\": 1}, \"x\": 2}");
    assert_eq!(kept.as_deref(), Some("{'x': 2}"));
    // A raw character of the first mask window does not hide a mask.
    let kept = note("{\"\u{800}\": \"\\ud83d\", \"\u{800}\": 0}");
    assert_eq!(kept.as_deref(), Some("{'\u{800}': 0}"));
    let held = note("{\"\u{800}\": \"\\ud83d\", \"\u{801}\": 0}");
    assert_eq!(held, None);
}

#[test]
fn pairs_and_escaped_backslashes_are_not_lone() {
    let pair = push_note("{\"t\": \"\\ud83d\\ude00\"}").expect("a pair");
    let PyValue::Dict(map) = &pair else {
        panic!("{pair:?}")
    };
    assert_eq!(map.get("t"), Some(&PyValue::Str("\u{1f600}".into())));
    let text = push_note("[\"\\\\ud83d\"]").expect("an escaped backslash");
    assert_eq!(text, PyValue::List(vec![PyValue::Str("\\ud83d".into())]));
    assert_eq!(note("[\"\\ud83d\\ud83d \\ude00\"]"), None);
}

#[test]
fn any_decode_error_makes_the_note_none() {
    assert_eq!(note(&"[".repeat(3000)), None);
    assert_eq!(note(&format!("{}x", "[".repeat(2998))), None);
    assert_eq!(note(&format!("{}x", "[".repeat(10))), None);
    assert_eq!(note("{\"title\": \"\\ud83d\", "), None);
    assert_eq!(note(""), None);
    let deep = format!("{}{}", "[".repeat(2998), "]".repeat(2998));
    assert!(push_note(&deep).is_some());
}

/// When the text uses every mask window, a lone surrogate escape makes the note `None` (a
/// documented limit); without one the note is decoded as usual.
#[test]
fn every_window_used() {
    let mut chars = String::new();
    for k in (1..544u32).filter(|&k| k != 27) {
        let c = k * 0x800;
        if c < 0x1_0000 && k % 2 == 0 {
            chars.push_str(&format!("\\u{c:04x}"));
        } else {
            chars.extend(char::from_u32(c));
        }
    }
    let without = format!("{{\"x\": \"{chars}\"}}");
    assert!(push_note(&without).is_some());
    let with = format!("{{\"x\": \"\\ud83d\", \"x\": \"{chars}\"}}");
    assert_eq!(push_note(&with), None);
}

#[test]
fn loads_masked_keeps_lone_surrogates_out_of_ints() {
    let value = loads_masked("[\"\\ud83d\", 5, \" 7 \"]").expect("decoded");
    let Ok(items) = value.into_list() else {
        panic!("not a list")
    };
    assert!(items[0].py_int().is_err());
    assert_eq!(items[1], PyValue::Int(PyInt::Small(5)));
    assert_eq!(items[2].py_int().ok(), Some(PyInt::Small(7)));
    assert_eq!(loads_masked(&"[".repeat(3000)), None);
    assert_eq!(loads_masked("{not json"), None);
}

/// The C recursion levels CPython 3.13.9 leaves to `json.loads` on the recording host: 2998
/// called from Python code, 2994 in the MCS listen task (rust/kd-google-rs and
/// rust/yasno-google-rs prove both against the original: recorded cases and listen fixtures).
#[test]
fn levels_count_containers_and_constants() {
    let nest = |d: usize, inner: &str| format!("{}{inner}{}", "[".repeat(d), "]".repeat(d));
    assert_eq!(scan_levels(&nest(5, "")), 5);
    assert_eq!(scan_levels(&nest(5, "NaN")), 6);
    assert_eq!(scan_levels(&nest(5, "-Infinity")), 6);
    assert_eq!(scan_levels(&nest(5, "1E5")), 5);
    assert_eq!(scan_levels(TRICKY), 3);
    #[rustfmt::skip]
    let cases = [
        (2998, "", true, false), (2994, "", true, true), (2995, "", true, false),
        (2997, "NaN", true, false), (2998, "NaN", false, false), (2993, "Infinity", true, true),
        (2994, "-Infinity", true, false), (2994, "1.5", true, true), (2999, "", false, false),
    ];
    for (d, inner, direct, listen) in cases {
        let text = nest(d, inner);
        assert_eq!(push_note(&text).is_some(), direct, "{d} {inner}");
        assert_eq!(loads_masked(&text).is_some(), direct, "{d} {inner}");
        let within = push_note_within(&text, LISTEN_LEVELS).is_some();
        assert_eq!(within, listen, "{d} {inner}");
        let within = loads_masked_within(&text, LISTEN_LEVELS).is_some();
        assert_eq!(within, listen, "{d} {inner}");
    }
}

/// Brackets, `N` and `I` inside strings (an escaped quote too) do not count.
const TRICKY: &str = "[\"[[NaN\\\"[{\", {\"I\": [true]}]";
