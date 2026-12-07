//! CPython `str` semantics the original relies on, for the unit crates of the port.
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 1) for the
//! text rules that differ between Python and Rust's standard library:
//!
//! * `str.isspace` / `str.strip()` count `\x1c`..`\x1f` as whitespace; Rust's `trim` does not.
//! * `int(text)` and `float(text)` accept surrounding whitespace, `_` between digits and every
//!   Unicode decimal digit (`'١'`, `'１'`), but not `\x1c`..`\x1f` around the number.
//! * `repr(text)` escapes by `str.isprintable`, which needs CPython's Unicode tables.
//! * `str.isdecimal()` and `\w` of a `str` pattern in `re` (`str.isalnum()` or `_`) follow
//!   CPython's Unicode tables, not Rust's `char` predicates.
//!
//! The Unicode tables in `tables.rs` are generated from CPython 3.13 by `make_tables.py`.

#![forbid(unsafe_code)]

mod tables;

/// `sys.get_int_max_str_digits()` default: `int(text)` refuses more digits than this.
pub const INT_MAX_STR_DIGITS: usize = 4300;

/// `str.isspace()` for one character.
pub fn is_space(c: char) -> bool {
    matches!(
        c,
        '\t'..='\r'
            | '\x1c'..=' '
            | '\u{85}'
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
    )
}

/// `text.strip()`.
pub fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// `text.lstrip()`.
pub fn lstrip(text: &str) -> &str {
    text.trim_start_matches(is_space)
}

/// `text.rstrip()`.
pub fn rstrip(text: &str) -> &str {
    text.trim_end_matches(is_space)
}

/// `str.isprintable()` for one character (CPython 3.13, Unicode 15.1).
pub fn is_printable(c: char) -> bool {
    let cp = u32::from(c);
    let at = tables::NON_PRINTABLE.partition_point(|&(start, _)| start <= cp);
    at == 0 || tables::NON_PRINTABLE[at - 1].1 < cp
}

/// `unicodedata.decimal(c, None)`: the value of a decimal digit of any script.
pub fn decimal(c: char) -> Option<u32> {
    let cp = u32::from(c);
    let at = tables::DECIMAL_ZEROS.partition_point(|&zero| zero <= cp);
    let zero = *tables::DECIMAL_ZEROS.get(at.checked_sub(1)?)?;
    (cp - zero < 10).then_some(cp - zero)
}

/// `str.isdecimal()` for one character (general category Nd), which is also `\d` of a `str`
/// pattern in `re`.
pub fn is_decimal(c: char) -> bool {
    decimal(c).is_some()
}

/// `text.isdecimal()`: false for the empty string.
pub fn str_is_decimal(text: &str) -> bool {
    !text.is_empty() && text.chars().all(is_decimal)
}

/// `\w` of a `str` pattern in `re` (which also decides `\b`): `str.isalnum()` or `_`
/// (CPython 3.13, Unicode 15.1). Rust's `char::is_alphanumeric` differs (combining marks, `No`
/// digits).
pub fn is_word(c: char) -> bool {
    let cp = u32::from(c);
    let at = tables::WORD.partition_point(|&(_, last)| last < cp);
    tables::WORD.get(at).is_some_and(|&(first, _)| first <= cp)
}

/// `repr(text)` for a `str`.
pub fn repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for c in text.chars() {
        let cp = u32::from(c);
        match c {
            _ if c == quote || c == '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ if cp < 0x20 || cp == 0x7f => out.push_str(&format!("\\x{cp:02x}")),
            _ if cp < 0x7f || is_printable(c) => out.push(c),
            _ if cp <= 0xff => out.push_str(&format!("\\x{cp:02x}")),
            _ if cp <= 0xffff => out.push_str(&format!("\\u{cp:04x}")),
            _ => out.push_str(&format!("\\U{cp:08x}")),
        }
    }
    out.push(quote);
    out
}

/// A Python `int`: an `i64`, or the decimal text of a larger one (sign included, no leading
/// zeros).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PyInt {
    Small(i64),
    Big(String),
}

impl PyInt {
    /// The value clamped to `i64`. Comparisons with any `i64` bound give the same answer as
    /// Python's comparisons with the exact value.
    pub fn saturating_i64(&self) -> i64 {
        match self {
            PyInt::Small(value) => *value,
            PyInt::Big(text) if text.starts_with('-') => i64::MIN,
            PyInt::Big(_) => i64::MAX,
        }
    }
}

impl std::fmt::Display for PyInt {
    /// `str(value)` / `repr(value)`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PyInt::Small(value) => write!(f, "{value}"),
            PyInt::Big(text) => f.write_str(text),
        }
    }
}

/// Why `int(text)` or `float(text)` raised `ValueError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NumberError {
    /// `invalid literal for int() with base 10: ...` / `could not convert string to float: ...`.
    Invalid,
    /// More than [`INT_MAX_STR_DIGITS`] digits (`int` only); holds the digit count.
    TooManyDigits(usize),
}

impl NumberError {
    /// CPython's `ValueError` text for `int(text)`.
    pub fn int_message(&self, text: &str) -> String {
        match self {
            NumberError::Invalid => {
                let shown: String = repr(text).chars().take(200).collect();
                format!("invalid literal for int() with base 10: {shown}")
            }
            NumberError::TooManyDigits(digits) => format!(
                "Exceeds the limit ({INT_MAX_STR_DIGITS} digits) for integer string conversion: \
                 value has {digits} digits; use sys.set_int_max_str_digits() to increase the limit"
            ),
        }
    }

    /// CPython's `ValueError` text for `float(text)`.
    pub fn float_message(text: &str) -> String {
        format!("could not convert string to float: {}", repr(text))
    }
}

/// `_PyUnicode_TransformDecimalAndSpaceToASCII`: non-ASCII whitespace becomes a space and
/// decimal digits become ASCII digits; any other non-ASCII character makes the text invalid.
/// Then the ASCII whitespace (`Py_ISSPACE`) around it is dropped; `\x1c`..`\x1f` stay.
fn ascii_number(text: &str) -> Result<String, NumberError> {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii() {
            out.push(c);
        } else if is_space(c) {
            out.push(' ');
        } else {
            let digit = decimal(c).ok_or(NumberError::Invalid)?;
            out.push(char::from(b'0' + digit as u8));
        }
    }
    let trimmed = out.trim_matches(|c: char| matches!(c, ' ' | '\t'..='\r'));
    Ok(trimmed.to_string())
}

/// `digit (["_"] digit)*` at the start of `text`: the digits without underscores, and the rest.
fn digit_part(text: &str) -> Option<(String, &str)> {
    let bytes = text.as_bytes();
    if !bytes.first()?.is_ascii_digit() {
        return None;
    }
    let mut digits = String::new();
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'0'..=b'9' => digits.push(char::from(bytes[at])),
            b'_' if bytes.get(at + 1).is_some_and(u8::is_ascii_digit) => {}
            _ => break,
        }
        at += 1;
    }
    Some((digits, &text[at..]))
}

fn split_sign(text: &str) -> (bool, &str) {
    match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    }
}

/// `int(text)` (base 10).
pub fn parse_int(text: &str) -> Result<PyInt, NumberError> {
    let ascii = ascii_number(text)?;
    let (negative, unsigned) = split_sign(&ascii);
    let (digits, rest) = digit_part(unsigned).ok_or(NumberError::Invalid)?;
    if !rest.is_empty() {
        return Err(NumberError::Invalid);
    }
    if digits.len() > INT_MAX_STR_DIGITS {
        return Err(NumberError::TooManyDigits(digits.len()));
    }
    let significant = digits.trim_start_matches('0');
    let signed = if negative && !significant.is_empty() {
        format!("-{significant}")
    } else if significant.is_empty() {
        "0".to_string()
    } else {
        significant.to_string()
    };
    Ok(signed
        .parse::<i64>()
        .map_or(PyInt::Big(signed), PyInt::Small))
}

/// `float(text)`.
pub fn parse_float(text: &str) -> Result<f64, NumberError> {
    let ascii = ascii_number(text)?;
    let (negative, unsigned) = split_sign(&ascii);
    let lower = unsigned.to_ascii_lowercase();
    let magnitude = match lower.as_str() {
        "inf" | "infinity" => f64::INFINITY,
        "nan" => f64::NAN,
        _ => {
            let (whole, rest) = digit_part(unsigned).unwrap_or((String::new(), unsigned));
            let (fraction, rest) = match rest.strip_prefix('.') {
                Some(after) => digit_part(after).unwrap_or((String::new(), after)),
                None => (String::new(), rest),
            };
            if whole.is_empty() && fraction.is_empty() {
                return Err(NumberError::Invalid);
            }
            let exponent = match rest.strip_prefix(['e', 'E']) {
                Some(after) => {
                    let (exp_negative, exp_unsigned) = split_sign(after);
                    let (exp_digits, tail) =
                        digit_part(exp_unsigned).ok_or(NumberError::Invalid)?;
                    if !tail.is_empty() {
                        return Err(NumberError::Invalid);
                    }
                    format!("e{}{exp_digits}", if exp_negative { "-" } else { "" })
                }
                None if rest.is_empty() => String::new(),
                None => return Err(NumberError::Invalid),
            };
            let literal = format!("{}.{}{exponent}", or_zero(&whole), or_zero(&fraction));
            literal.parse::<f64>().map_err(|_| NumberError::Invalid)?
        }
    };
    Ok(if negative { -magnitude } else { magnitude })
}

fn or_zero(digits: &str) -> &str {
    if digits.is_empty() { "0" } else { digits }
}
