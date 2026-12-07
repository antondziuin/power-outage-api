//! The pieces of the Rust API that the recorded scripts do not reach: the production UUID
//! source and the pure checks on values the harness cannot pass.

use kd_service_rs::port::api;
use py_value::PyValue;

#[test]
fn os_uuid4_is_a_version_4_uuid() {
    let (a, b) = (api::os_uuid4(), api::os_uuid4());
    let (Ok(a), Ok(b)) = (a, b) else {
        panic!("the OS random generator failed");
    };
    assert_ne!(a, b);
    let parts: Vec<&str> = a.split('-').collect();
    let lengths: Vec<usize> = parts.iter().map(|p| p.len()).collect();
    assert_eq!(lengths, [8, 4, 4, 4, 12], "{a}");
    assert!(a.chars().all(|c| c == '-' || c.is_ascii_hexdigit()));
    assert!(parts[2].starts_with('4'), "{a}");
    assert!(matches!(&parts[3][..1], "8" | "9" | "a" | "b"), "{a}");
}

#[test]
fn checks_take_any_script_digits_and_python_whitespace() {
    assert_eq!(api::normalize_code(" ١٢٣٤\u{2003}").as_deref(), Ok("١٢٣٤"));
    assert!(api::normalize_code("12345678\u{1c}").is_ok());
    assert!(api::normalize_code("123456789").is_err());
    assert_eq!(
        api::normalize_phone("+380 (67) 123\u{a0}45-67").as_deref(),
        Ok("+380671234567")
    );
    assert!(api::normalize_phone("+38067123\u{200b}").is_err());
    let proof = "x".repeat(16384);
    assert_eq!(
        api::normalize_recaptcha_token(&format!(" {proof}\n")),
        Ok(proof)
    );
}

#[test]
fn fcm_token_preview_cuts_code_points() {
    let token = PyValue::Str("ґ".repeat(20));
    let preview = api::fcm_token_preview(Some(&token)).map(|v| v.py_str());
    assert_eq!(preview, Ok("ґ".repeat(14)));
    assert_eq!(api::fcm_token_preview(None), Ok(PyValue::Null));
    let error = api::fcm_token_preview(Some(&PyValue::Float(1.5))).map_err(|e| e.to_string());
    assert_eq!(
        error,
        Err("TypeError: 'float' object is not subscriptable".to_string())
    );
}
