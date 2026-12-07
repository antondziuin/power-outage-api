//! CPython 3.13 operations on JSON-shaped values ([`PyValue`]), for the unit crates of the port.
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 1). Units that
//! read and build state dicts (`state["lines"]`, `line.get("schedule")`, `for day in days.values()`)
//! raise the exceptions of those operations on unexpected shapes; this crate gives each one with
//! CPython's class and message (`KeyError: 'lines'`, `TypeError: string indices must be integers,
//! not 'str'`, `AttributeError: 'list' object has no attribute 'get'`, `TypeError: 'int' object is
//! not iterable`, `TypeError: unhashable type: 'list'`), and `==` as Python compares these values:
//! `True == 1 == 1.0`, dicts as maps, `nan != nan` except as container items (see [`py_eq`]).
//! [`py_dict!`] builds a dict in key order. [`sorted`] and [`py_lt`] order values as Python's
//! `sorted()` and `<` do, raising its `TypeError` for values it cannot order.

#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::sync::LazyLock;

pub use indexmap::IndexMap;
pub use py_value::{PyError, PyInt, PyValue};

mod order;
pub use order::{cmp_int, cmp_int_float, cmp_numbers, not_supported, py_lt, sort_order, sorted};

pub type Dict = IndexMap<String, PyValue>;

pub static NONE: PyValue = PyValue::Null;
pub static EMPTY_DICT: LazyLock<PyValue> = LazyLock::new(|| PyValue::Dict(Dict::new()));

/// `text[n:]` (code points).
pub fn skip_chars(text: &str, n: usize) -> &str {
    text.char_indices().nth(n).map_or("", |(at, _)| &text[at..])
}

fn number(value: &PyValue) -> Option<Result<&PyInt, f64>> {
    match value {
        PyValue::Bool(b) => Some(Err(f64::from(u8::from(*b)))),
        PyValue::Int(i) => Some(Ok(i)),
        PyValue::Float(x) => Some(Err(*x)),
        _ => None,
    }
}

fn int_eq_float(i: &PyInt, x: f64) -> bool {
    if !x.is_finite() || x.fract() != 0.0 {
        return false;
    }
    match i {
        PyInt::Small(v)
            if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&x) =>
        {
            x as i64 == *v
        }
        PyInt::Small(_) => false,
        PyInt::Big(text) => format!("{x:.0}") == *text,
    }
}

fn scalar_eq(a: &PyValue, b: &PyValue) -> bool {
    match (a, b) {
        (PyValue::Null, PyValue::Null) => true,
        (PyValue::Str(x), PyValue::Str(y)) => x == y,
        _ => match (number(a), number(b)) {
            (Some(Ok(x)), Some(Ok(y))) => x == y,
            (Some(Ok(i)), Some(Err(x))) | (Some(Err(x)), Some(Ok(i))) => int_eq_float(i, x),
            (Some(Err(x)), Some(Err(y))) => x == y,
            _ => false,
        },
    }
}

/// Python `==` of two values: `True == 1 == 1.0`, dicts compare as maps, `nan != nan`. Container
/// items compare by `x is y or x == y`, and every NaN `json.loads` gives is the one object
/// `json.decoder.NaN` (the rust-anything driver shares one too), so NaN items are equal.
pub fn py_eq(a: &PyValue, b: &PyValue) -> bool {
    let mut pairs = vec![(a, b, false)];
    while let Some(pair) = pairs.pop() {
        match pair {
            (PyValue::List(x), PyValue::List(y), _) if x.len() == y.len() => {
                pairs.extend(x.iter().zip(y).map(|(p, q)| (p, q, true)));
            }
            (PyValue::Dict(x), PyValue::Dict(y), _) if x.len() == y.len() => {
                for (key, value) in x {
                    match y.get(key) {
                        Some(other) => pairs.push((value, other, true)),
                        None => return false,
                    }
                }
            }
            (PyValue::List(_) | PyValue::Dict(_), _, _)
            | (_, PyValue::List(_) | PyValue::Dict(_), _) => {
                return false;
            }
            (PyValue::Float(x), PyValue::Float(y), true) if x.is_nan() && y.is_nan() => {}
            (x, y, _) if !scalar_eq(x, y) => return false,
            _ => {}
        }
    }
    true
}

/// `x is y or x == y`: how containers, tuples and dict keys compare their items.
pub fn py_eq_item(a: &PyValue, b: &PyValue) -> bool {
    match (a, b) {
        (PyValue::Float(x), PyValue::Float(y)) if x.is_nan() && y.is_nan() => true,
        _ => py_eq(a, b),
    }
}

pub fn is_true(value: Option<&PyValue>) -> bool {
    matches!(value, Some(PyValue::Bool(true)))
}

pub fn is_false(value: Option<&PyValue>) -> bool {
    matches!(value, Some(PyValue::Bool(false)))
}

pub fn is_str(value: Option<&PyValue>, text: &str) -> bool {
    matches!(value, Some(PyValue::Str(s)) if s == text)
}

pub fn truthy(value: Option<&PyValue>) -> bool {
    value.is_some_and(PyValue::truthy)
}

/// `f"{value or fallback}"`.
pub fn str_or(value: &PyValue, fallback: &str) -> String {
    match value.truthy() {
        true => value.py_str(),
        false => fallback.to_string(),
    }
}

pub fn no_attribute(value: &PyValue, name: &str) -> PyError {
    let class = value.type_name();
    PyError::new(
        "AttributeError",
        format!("'{class}' object has no attribute '{name}'"),
    )
}

/// `value[key]` with a `str` key.
pub fn item<'a>(value: &'a PyValue, key: &str) -> Result<&'a PyValue, PyError> {
    let message = match value {
        PyValue::Dict(map) => {
            return map
                .get(key)
                .ok_or_else(|| PyError::new("KeyError", py_text::repr(key)));
        }
        PyValue::List(_) => "list indices must be integers or slices, not str".to_string(),
        PyValue::Str(_) => "string indices must be integers, not 'str'".to_string(),
        other => format!("'{}' object is not subscriptable", other.type_name()),
    };
    Err(PyError::new("TypeError", message))
}

/// The dict behind `value.<method>(...)`, or the `AttributeError` of any other value.
pub fn dict<'a>(value: &'a PyValue, method: &str) -> Result<&'a Dict, PyError> {
    match value {
        PyValue::Dict(map) => Ok(map),
        other => Err(no_attribute(other, method)),
    }
}

/// `value.get(key)`.
pub fn get<'a>(value: &'a PyValue, key: &str) -> Result<Option<&'a PyValue>, PyError> {
    Ok(dict(value, "get")?.get(key))
}

/// `(value or {}).<method>(...)`: the dict, empty for a falsy value.
pub fn or_dict<'a>(value: Option<&'a PyValue>, method: &str) -> Result<&'a Dict, PyError> {
    match value {
        Some(v) if v.truthy() => dict(v, method),
        _ => dict(&EMPTY_DICT, method),
    }
}

/// `{**value}`.
pub fn mapping_items(value: &PyValue) -> Result<&Dict, PyError> {
    match value {
        PyValue::Dict(map) => Ok(map),
        other => Err(PyError::new(
            "TypeError",
            format!("'{}' object is not a mapping", other.type_name()),
        )),
    }
}

/// The items of `for x in value`: a list's items, a dict's keys, a `str`'s characters.
pub fn iterate(value: &PyValue) -> Result<Vec<Cow<'_, PyValue>>, PyError> {
    let text = |s: String| Cow::Owned(PyValue::Str(s));
    Ok(match value {
        PyValue::List(items) => items.iter().map(Cow::Borrowed).collect(),
        PyValue::Dict(map) => map.keys().map(|k| text(k.clone())).collect(),
        PyValue::Str(s) => s.chars().map(|c| text(c.to_string())).collect(),
        other => {
            let class = other.type_name();
            return Err(PyError::new(
                "TypeError",
                format!("'{class}' object is not iterable"),
            ));
        }
    })
}

/// `for x in value or []`.
pub fn iterate_or(value: Option<&PyValue>) -> Result<Vec<Cow<'_, PyValue>>, PyError> {
    match value {
        Some(v) if v.truthy() => iterate(v),
        _ => Ok(Vec::new()),
    }
}

/// A dict keyed by any hashable value, as `{line["id"]: line for ...}` builds it: a key equal to
/// an earlier one (`1`, `1.0`, `True`) keeps the first key and takes the later value.
#[derive(Default)]
pub struct AnyKeyDict<'a>(pub Vec<(&'a PyValue, &'a PyValue)>);

impl<'a> AnyKeyDict<'a> {
    pub fn insert(&mut self, key: &'a PyValue, value: &'a PyValue) -> Result<(), PyError> {
        if let PyValue::List(_) | PyValue::Dict(_) = key {
            let class = key.type_name();
            return Err(PyError::new(
                "TypeError",
                format!("unhashable type: '{class}'"),
            ));
        }
        match self.0.iter_mut().find(|(k, _)| py_eq_item(k, key)) {
            Some(entry) => entry.1 = value,
            None => self.0.push((key, value)),
        }
        Ok(())
    }

    pub fn get(&self, key: &PyValue) -> Option<&'a PyValue> {
        self.0
            .iter()
            .find(|(k, _)| py_eq_item(k, key))
            .map(|(_, v)| *v)
    }
}

/// A Rust value as the `PyValue` the original builds.
pub trait ToPy {
    fn to_py(self) -> PyValue;
}

impl ToPy for PyValue {
    fn to_py(self) -> PyValue {
        self
    }
}

impl ToPy for &str {
    fn to_py(self) -> PyValue {
        PyValue::Str(self.to_string())
    }
}

impl ToPy for String {
    fn to_py(self) -> PyValue {
        PyValue::Str(self)
    }
}

impl ToPy for bool {
    fn to_py(self) -> PyValue {
        PyValue::Bool(self)
    }
}

impl<T: ToPy> ToPy for Option<T> {
    fn to_py(self) -> PyValue {
        self.map_or(PyValue::Null, ToPy::to_py)
    }
}

/// Builds a dict from `key => value` pairs.
#[macro_export]
macro_rules! py_dict {
    ($($key:expr => $value:expr),* $(,)?) => {
        $crate::PyValue::Dict($crate::IndexMap::from_iter([
            $(($key.to_string(), $crate::ToPy::to_py($value))),*
        ]))
    };
}
