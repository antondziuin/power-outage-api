//! pydantic-core 2.41's numbers in Python lax mode: `int` (`str_as_int`, `float_as_int`),
//! `float` (`str_as_float`), `StrictInt`, and the `ge`/`gt`/`le`/`lt` and `allow_inf_nan`
//! constraints with their error types and messages.

use crate::{Errors, Loc};
use py_value::{PyInt, PyValue};

/// `Field(ge=, gt=, le=, lt=)` of an `int` field, as exact integers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IntBounds {
    pub ge: Option<i128>,
    pub gt: Option<i128>,
    pub le: Option<i128>,
    pub lt: Option<i128>,
}

impl IntBounds {
    /// No bounds.
    pub const NONE: IntBounds = IntBounds {
        ge: None,
        gt: None,
        le: None,
        lt: None,
    };

    /// `Field(ge=ge, le=le)`.
    pub const fn range(ge: i128, le: i128) -> Self {
        IntBounds {
            ge: Some(ge),
            gt: None,
            le: Some(le),
            lt: None,
        }
    }
}

/// `Field(ge=, gt=, le=, lt=, allow_inf_nan=)` of a `float` field.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloatBounds {
    pub ge: Option<f64>,
    pub gt: Option<f64>,
    pub le: Option<f64>,
    pub lt: Option<f64>,
    pub allow_inf_nan: bool,
}

impl FloatBounds {
    /// No bounds; `inf` and `nan` allowed (pydantic's default).
    pub const NONE: FloatBounds = FloatBounds {
        ge: None,
        gt: None,
        le: None,
        lt: None,
        allow_inf_nan: true,
    };
}

/// Why a text is not a lax `int`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntTextError {
    /// `int_parsing`.
    Parsing,
    /// `int_parsing_size`: the text as it is starts with `-?[1-9][0-9]*` longer than 4300
    /// characters.
    Size,
}

/// The longest int text pydantic-core parses (Python's `int_max_str_digits`).
const MAX_INT_TEXT: usize = 4300;

/// pydantic-core 2.41's lax `str` to `int` (`str_as_int`): the text as it is, read as jiter
/// reads a JSON int ([`json_int`]); `Size` there ends it. Any other failure reads the text once
/// more after `clean_int_str` ([`clean_int`]), and that second read fails only with `Parsing`,
/// also past 4300 digits. So whitespace, a `+`, leading zeros or underscores in front of more
/// than 4300 digits give `Parsing`, and `0-5` is -5 (the zeros go before the `-`).
pub fn str_as_int(text: &str) -> Result<PyInt, IntTextError> {
    if let Some(int) = json_int(text)? {
        return Ok(int);
    }
    clean_int(text)
        .and_then(|clean| json_int(&clean).ok().flatten())
        .ok_or(IntTextError::Parsing)
}

/// jiter's `NumberInt::try_from` on the text: `-`?, then `0` alone or a digit run that starts
/// with 1-9, and nothing after it (`Ok(None)` otherwise). `Size` as soon as the minus and the
/// run pass 4300 characters, whatever follows.
fn json_int(text: &str) -> Result<Option<PyInt>, IntTextError> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    let bytes = digits.as_bytes();
    match bytes.first() {
        Some(b'0') => return Ok((bytes.len() == 1).then_some(PyInt::Small(0))),
        Some(b'1'..=b'9') => {}
        _ => return Ok(None),
    }
    let run = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if text.len() - digits.len() + run > MAX_INT_TEXT {
        return Err(IntTextError::Size);
    }
    Ok((run == bytes.len()).then(|| int_from_text(text.to_string())))
}

/// pydantic-core's `clean_int_str`: Rust's `trim` (Unicode `White_Space`), one sign (`-` kept
/// for the end, or `+`), a fraction of zeros (`2.000`; not `2.`), the leading zeros and the
/// underscores among them up to the first other digit or a `-` (`strip_leading_zeros`; all of
/// them leave the last character), then every `_` when none is first, last or doubled.
fn clean_int(text: &str) -> Option<String> {
    let text = text.trim();
    let (negative, text) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let text = match text.rsplit_once('.') {
        Some((whole, zeros)) if !zeros.is_empty() && zeros.bytes().all(|b| b == b'0') => whole,
        _ => text,
    };
    let text = match text.as_bytes().first()? {
        b'1'..=b'9' => text,
        b'0' => match text.bytes().position(|b| b != b'0' && b != b'_') {
            Some(at) if matches!(text.as_bytes()[at], b'1'..=b'9' | b'-') => &text[at..],
            Some(_) => return None,
            None => &text[text.len() - 1..],
        },
        _ => return None,
    };
    let text = if text.starts_with('_') || text.ends_with('_') || text.contains("__") {
        text.to_string()
    } else {
        text.replace('_', "")
    };
    Some(if negative { format!("-{text}") } else { text })
}

/// An int from its canonical decimal text.
fn int_from_text(text: String) -> PyInt {
    text.parse::<i64>().map_or(PyInt::Big(text), PyInt::Small)
}

/// pydantic-core's lax `str` to `float`: Rust's `f64` parser on the trimmed text (`inf`,
/// `infinity` and `nan` in any case, a sign, `5.`, `.5`, exponents); failing that, the untrimmed
/// text without its underscores, refused when it starts or ends with `_` or holds `__`.
pub fn str_as_float(text: &str) -> Option<f64> {
    if let Ok(value) = text.trim().parse::<f64>() {
        return Some(value);
    }
    if text.starts_with('_') || text.ends_with('_') || text.contains("__") {
        return None;
    }
    text.replace('_', "").parse::<f64>().ok()
}

/// `float(int)`, `None` where Python raises `OverflowError` (both round half to even).
pub fn int_as_float(int: &PyInt) -> Option<f64> {
    let value = match int {
        PyInt::Small(value) => *value as f64,
        PyInt::Big(text) => text.parse::<f64>().ok()?,
    };
    value.is_finite().then_some(value)
}

/// The int clamped to `i128`: comparisons with any `i128` bound give Python's answer.
pub fn int_as_i128(int: &PyInt) -> i128 {
    match int {
        PyInt::Small(value) => i128::from(*value),
        PyInt::Big(text) => text.parse::<i128>().unwrap_or(if text.starts_with('-') {
            i128::MIN
        } else {
            i128::MAX
        }),
    }
}

/// A float bound as pydantic-core's message shows it: Rust's `f64` Display (`600.0` is `600`,
/// `1e20` is `100000000000000000000`, `1e-07` is `0.0000001`, `-0.0` is `-0`).
fn bound_text(bound: f64) -> String {
    format!("{bound}")
}

impl Errors<'_> {
    fn bound_error(&mut self, kind: &'static str, words: &str, bound: String) {
        self.push(
            None::<Loc>,
            kind,
            format!("Input should be {words} {bound}"),
        );
    }

    /// The `ge`/`gt`/`le`/`lt` checks of an int, in pydantic-core's order.
    fn int_bounds(&mut self, int: PyInt, bounds: IntBounds) -> Option<PyInt> {
        let n = int_as_i128(&int);
        let failed = [
            (
                bounds.le.filter(|b| n > *b),
                "less_than_equal",
                "less than or equal to",
            ),
            (bounds.lt.filter(|b| n >= *b), "less_than", "less than"),
            (
                bounds.ge.filter(|b| n < *b),
                "greater_than_equal",
                "greater than or equal to",
            ),
            (
                bounds.gt.filter(|b| n <= *b),
                "greater_than",
                "greater than",
            ),
        ];
        match failed.into_iter().find(|(bound, _, _)| bound.is_some()) {
            Some((Some(bound), kind, words)) => {
                self.bound_error(kind, words, bound.to_string());
                None
            }
            _ => Some(int),
        }
    }

    /// A `StrictInt` value at this location: an `int` that is not a `bool`.
    pub fn strict_int(&mut self, value: &PyValue, bounds: IntBounds) -> Option<PyInt> {
        let PyValue::Int(int) = value else {
            self.push(None, "int_type", "Input should be a valid integer");
            return None;
        };
        self.int_bounds(int.clone(), bounds)
    }

    /// A lax `int` value at this location: an int, a bool, an integral finite float inside
    /// `i64`'s range, or a text [`str_as_int`] reads.
    pub fn lax_int(&mut self, value: &PyValue, bounds: IntBounds) -> Option<PyInt> {
        let int = match value {
            PyValue::Int(int) => int.clone(),
            PyValue::Bool(b) => PyInt::Small(i64::from(*b)),
            PyValue::Float(x) if !x.is_finite() => {
                self.push(None, "finite_number", "Input should be a finite number");
                return None;
            }
            PyValue::Float(x) if x.fract() != 0.0 => {
                let msg = "Input should be a valid integer, got a number with a fractional part";
                self.push(None, "int_from_float", msg);
                return None;
            }
            PyValue::Float(x) if *x > i64::MIN as f64 && *x < i64::MAX as f64 => {
                PyInt::Small(*x as i64)
            }
            PyValue::Float(_) | PyValue::Str(_) => {
                let parsed = match value {
                    PyValue::Str(text) => str_as_int(text),
                    _ => Err(IntTextError::Size),
                };
                match parsed {
                    Ok(int) => int,
                    Err(IntTextError::Parsing) => {
                        let msg =
                            "Input should be a valid integer, unable to parse string as an integer";
                        self.push(None, "int_parsing", msg);
                        return None;
                    }
                    Err(IntTextError::Size) => {
                        let msg =
                            "Unable to parse input string as an integer, exceeded maximum size";
                        self.push(None, "int_parsing_size", msg);
                        return None;
                    }
                }
            }
            _ => {
                self.push(None, "int_type", "Input should be a valid integer");
                return None;
            }
        };
        self.int_bounds(int, bounds)
    }

    /// A lax `float` value at this location: a float, an int (`float_type` past the float
    /// range), a bool, or a text [`str_as_float`] reads; then `allow_inf_nan` and the bounds.
    #[expect(
        clippy::neg_cmp_op_on_partial_ord,
        reason = "NaN fails every bound, as pydantic-core's negated comparisons do"
    )]
    pub fn lax_float(&mut self, value: &PyValue, bounds: FloatBounds) -> Option<f64> {
        let x = match value {
            PyValue::Float(x) => Some(*x),
            PyValue::Int(int) => int_as_float(int),
            PyValue::Bool(b) => Some(f64::from(u8::from(*b))),
            PyValue::Str(text) => match str_as_float(text) {
                Some(x) => Some(x),
                None => {
                    let msg = "Input should be a valid number, unable to parse string as a number";
                    self.push(None, "float_parsing", msg);
                    return None;
                }
            },
            _ => None,
        };
        let Some(x) = x else {
            self.push(None, "float_type", "Input should be a valid number");
            return None;
        };
        if !bounds.allow_inf_nan && !x.is_finite() {
            self.push(None, "finite_number", "Input should be a finite number");
            return None;
        }
        let failed = [
            (
                bounds.le.filter(|b| !(x <= *b)),
                "less_than_equal",
                "less than or equal to",
            ),
            (bounds.lt.filter(|b| !(x < *b)), "less_than", "less than"),
            (
                bounds.ge.filter(|b| !(x >= *b)),
                "greater_than_equal",
                "greater than or equal to",
            ),
            (
                bounds.gt.filter(|b| !(x > *b)),
                "greater_than",
                "greater than",
            ),
        ];
        match failed.into_iter().find(|(bound, _, _)| bound.is_some()) {
            Some((Some(bound), kind, words)) => {
                self.bound_error(kind, words, bound_text(bound));
                None
            }
            _ => Some(x),
        }
    }
}
