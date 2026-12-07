//! `str` predicates whose Unicode sets differ from Rust's `char` methods.
//!
//! These are rust/py-text's functions under this crate's older names (CPython 3.13's tables
//! live there); new code calls `py_text` directly.

/// `str.isspace()` for one character: Rust's `char::is_whitespace` lacks U+001C..U+001F.
pub fn isspace(c: char) -> bool {
    py_text::is_space(c)
}

/// `str.isdecimal()` for one character (general category Nd).
pub fn isdecimal(c: char) -> bool {
    py_text::is_decimal(c)
}

/// `s.isdecimal()`: false for the empty string.
pub fn str_isdecimal(s: &str) -> bool {
    py_text::str_is_decimal(s)
}

/// `s.strip()` with no argument.
pub fn strip(s: &str) -> &str {
    py_text::strip(s)
}
