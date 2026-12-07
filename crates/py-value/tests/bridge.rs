//! `py_value::bridge` (feature `bridge`): `cargo test --features bridge`.
#![cfg(feature = "bridge")]

use py_value::bridge::{deeper_than, from_bridge, repr, to_bridge, truthy};
use py_value::{PyInt, PyValue, loads};
use serde_json::json;

#[test]
fn scalars_and_markers() {
    let value = loads(r#"{"b": [1, 2.0, -0.0, 1e400, -1e400, NaN, 123456789012345678901234567890, null, true, "x"], "a": {}}"#)
        .expect("json");
    let bridged = to_bridge(&value);
    assert_eq!(
        bridged,
        json!({"b": [1, 2.0, {"$num": "-0"}, {"$num": "Infinity"}, {"$num": "-Infinity"}, {"$num": "NaN"},
                     {"$int": "123456789012345678901234567890"}, null, true, "x"], "a": {}})
    );
    // Key order is the decoder's (insertion) order.
    assert_eq!(
        bridged
            .as_object()
            .map(|m| m.keys().cloned().collect::<Vec<_>>()),
        Some(vec!["b".into(), "a".into()])
    );
    let back = from_bridge(&bridged).expect("round trip");
    assert_eq!(to_bridge(&back), bridged);
    assert!(matches!(from_bridge(&json!(2.0)), Ok(PyValue::Float(x)) if x == 2.0));
    assert!(matches!(
        from_bridge(&json!(2)),
        Ok(PyValue::Int(PyInt::Small(2)))
    ));
    assert!(
        matches!(from_bridge(&json!({"$float": "300.0"})), Ok(PyValue::Float(x)) if x == 300.0)
    );
}

#[test]
fn refuses_what_a_pyvalue_cannot_hold() {
    assert_eq!(from_bridge(&json!({"$tuple": []})).err(), Some("tuple"));
    assert_eq!(
        from_bridge(&json!([{"a": {"$bytes": [1]}}])).err(),
        Some("bytes")
    );
    assert_eq!(from_bridge(&json!({"$set": []})).err(), Some("set"));
    assert_eq!(from_bridge(&json!({"$dict": [[1, 2]]})).err(), Some("dict"));
    // Two keys: an ordinary dict, even when a key starts with `$`.
    assert!(matches!(
        from_bridge(&json!({"$object": "Source", "attrs": {}})),
        Ok(PyValue::Dict(_))
    ));
}

#[test]
fn depth() {
    let nested = |n: usize| loads(&format!("{}1{}", "[".repeat(n), "]".repeat(n))).expect("json");
    assert!(!deeper_than(&nested(999), 1000));
    assert!(deeper_than(&nested(1000), 1000));
    assert!(!deeper_than(
        &loads(&format!("{}{}", "[".repeat(1000), "]".repeat(1000))).expect("json"),
        1000
    ));
    // A value as deep as CPython decodes converts without recursion, on a small stack.
    std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(move || {
            let deep = nested(2998);
            let bridged = to_bridge(&deep);
            assert!(deeper_than(&deep, 2998));
            std::mem::forget(bridged);
        })
        .expect("thread")
        .join()
        .expect("no overflow");
}

#[test]
fn repr_of_arguments() {
    let cases = [
        (json!({"$tuple": [1]}), "(1,)"),
        (json!({"$tuple": ["a", null]}), "('a', None)"),
        (json!({"$tuple": []}), "()"),
        (json!({"$set": []}), "set()"),
        (json!({"$set": [1, 2]}), "{1, 2}"),
        (json!({"$dict": [[1, "a"]]}), "{1: 'a'}"),
        (
            json!({"k": [1.5, true, 1e300]}),
            "{'k': [1.5, True, 1e+300]}",
        ),
        (json!({"$num": "NaN"}), "nan"),
        (json!({"$num": "-Infinity"}), "-inf"),
        (json!({"$num": "-0"}), "-0.0"),
        (
            json!({"$int": "123456789012345678901234567890"}),
            "123456789012345678901234567890",
        ),
        (json!("it's"), r#""it's""#),
        (json!({"$bytes": [0, 39, 92]}), r#"b"\x00'\\""#),
        (json!({"$bytes": [97, 34, 39]}), r#"b'a"\''"#),
    ];
    for (value, expected) in cases {
        assert_eq!(repr(&value), expected, "{value}");
    }
}

#[test]
fn truthiness_of_arguments() {
    for value in [
        json!([]),
        json!({}),
        json!({"$tuple": []}),
        json!({"$bytes": []}),
        json!({"$num": "-0"}),
        json!({"$undefined": true}),
        json!(0),
        json!(0.0),
        json!(""),
        json!(null),
        json!(false),
    ] {
        assert!(!truthy(&value), "{value}");
    }
    for value in [
        json!([0]),
        json!({"a": 0}),
        json!({"$set": [0]}),
        json!({"$num": "NaN"}),
        json!(-1),
        json!(0.5),
        json!(" "),
        json!(true),
        json!({"$int": "100000000000000000000"}),
    ] {
        assert!(truthy(&value), "{value}");
    }
}
