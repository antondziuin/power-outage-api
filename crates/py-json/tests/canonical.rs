//! `py_json` against what CPython 3.13 prints for the same input (values checked with
//! `json.dumps(json.loads(text), ensure_ascii=False, sort_keys=True, separators=(",", ":"))`
//! and `repr(float)`).

use py_json::{canonical, float_repr, loads};

#[test]
fn float_repr_matches_python() {
    for (x, repr) in [
        (0.0, "0.0"),
        (-0.0, "-0.0"),
        (1.0, "1.0"),
        (0.1, "0.1"),
        (1e16, "1e+16"),
        (1.5e16, "1.5e+16"),
        (1234567890123456.0, "1234567890123456.0"),
        (1e-5, "1e-05"),
        (0.0001, "0.0001"),
        (2.5e-7, "2.5e-07"),
        (5e-324, "5e-324"),
        (1.7976931348623157e308, "1.7976931348623157e+308"),
        (-2.25e17, "-2.25e+17"),
    ] {
        assert_eq!(float_repr(x), repr);
    }
}

#[test]
fn canonical_text_of_python_shapes() {
    for (text, expected) in [
        (
            r#"{"b": 1, "a": [1.5, -0, 1E400, NaN, -Infinity, true, null]}"#,
            r#"{"a":[1.5,0,Infinity,NaN,-Infinity,true,null],"b":1}"#,
        ),
        (r#"{"k": 2, "k": 3}"#, r#"{"k":3}"#),
        (
            r#""\u00e9\ud83d\ude00\n\u0001\/\"""#,
            "\"é😀\\n\\u0001/\\\"\"",
        ),
        (
            "123456789012345678901234567890",
            "123456789012345678901234567890",
        ),
        ("  [ 1 , 2.50 ]\n", "[1,2.5]"),
    ] {
        assert_eq!(canonical(&loads(text).expect(text)), expected);
    }
}

#[test]
fn errors_carry_the_python_exception_class() {
    for bad in [
        "",
        "{",
        "[1,]",
        "01",
        "{} x",
        "\u{feff}{}",
        "\"\t\"",
        "-",
        "{'a': 1}",
    ] {
        assert_eq!(loads(bad).expect_err(bad).class, "JSONDecodeError", "{bad}");
    }
    assert_eq!(
        loads(&"1".repeat(4301)).expect_err("digits").class,
        "ValueError"
    );
    assert!(loads(&"1".repeat(4300)).is_ok());
    assert_eq!(
        loads(&"[".repeat(2999)).expect_err("depth").class,
        "RecursionError"
    );
}
