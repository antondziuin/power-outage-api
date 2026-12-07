//! Python semantics for the arguments as the bindings pass them (`src/pyconv.rs`: `{"$bytes":
//! [...]}`, `{"$int": "..."}`, `{"$tuple": [...]}`, ...): `int` of any size, truthiness,
//! `str()`/`repr()` and `dict.get`, as the original applies them to whatever a case passes.

use num_bigint::BigInt;
use serde_json::{Map, Value};

/// `Err("Class: message")` for the bindings.
pub fn raise(class: &str, message: impl std::fmt::Display) -> String {
    format!("{class}: {message}")
}

/// A Python value decoded from the bindings' JSON.
pub enum Py<'a> {
    None,
    Bool(bool),
    Int(BigInt),
    Float(f64),
    Str(&'a str),
    Bytes(Vec<u8>),
    List(&'a [Value]),
    Tuple(&'a [Value]),
    Set(&'a [Value]),
    Dict(&'a Map<String, Value>),
    /// A dict with keys that are not all `str`: `[[key, value], ...]`.
    Pairs(&'a [Value]),
    Other,
}

fn items(x: &Value) -> &[Value] {
    x.as_array().map(Vec::as_slice).unwrap_or_default()
}

pub fn py(v: &Value) -> Py<'_> {
    match v {
        Value::Null => Py::None,
        Value::Bool(b) => Py::Bool(*b),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) if !n.is_f64() => Py::Int(i.into()),
            (_, Some(u)) if !n.is_f64() => Py::Int(u.into()),
            _ => Py::Float(n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) => Py::Str(s),
        Value::Array(items) => Py::List(items),
        Value::Object(o) => {
            let marker = o.iter().next().filter(|_| o.len() == 1);
            match marker {
                Some((k, x)) if k == "$int" => x
                    .as_str()
                    .and_then(|s| s.parse().ok())
                    .map_or(Py::Other, Py::Int),
                Some((k, x)) if k == "$float" => {
                    Py::Float(x.as_str().and_then(|s| s.parse().ok()).unwrap_or(f64::NAN))
                }
                Some((k, x)) if k == "$num" => Py::Float(match x.as_str() {
                    Some("Infinity") => f64::INFINITY,
                    Some("-Infinity") => f64::NEG_INFINITY,
                    Some("-0") => -0.0,
                    _ => f64::NAN,
                }),
                Some((k, x)) if k == "$bytes" => Py::Bytes(
                    items(x)
                        .iter()
                        .filter_map(Value::as_u64)
                        .map(|b| b as u8)
                        .collect(),
                ),
                Some((k, x)) if k == "$tuple" => Py::Tuple(items(x)),
                Some((k, x)) if k == "$set" => Py::Set(items(x)),
                Some((k, x)) if k == "$dict" => Py::Pairs(items(x)),
                Some((k, _)) if k == "$repr" || k == "$undefined" => Py::Other,
                _ => Py::Dict(o),
            }
        }
    }
}

/// The value as an `int` (`bool` is one), or `TypeError`.
pub fn int(v: &Value) -> Result<BigInt, String> {
    match py(v) {
        Py::Int(i) => Ok(i),
        Py::Bool(b) => Ok(BigInt::from(u8::from(b))),
        _ => Err(raise("TypeError", "an integer is required")),
    }
}

/// `bool(value)`.
pub fn truthy(v: &Value) -> bool {
    match py(v) {
        Py::None => false,
        Py::Bool(b) => b,
        Py::Int(i) => i != BigInt::ZERO,
        Py::Float(f) => f != 0.0,
        Py::Str(s) => !s.is_empty(),
        Py::Bytes(b) => !b.is_empty(),
        Py::List(x) | Py::Tuple(x) | Py::Set(x) | Py::Pairs(x) => !x.is_empty(),
        Py::Dict(d) => !d.is_empty(),
        Py::Other => true,
    }
}

/// `value.get(key)` for a dict; `None` for any other type (which has no `get`).
pub fn get<'a>(v: &'a Value, key: &str) -> Option<Option<&'a Value>> {
    match py(v) {
        Py::Dict(d) => Some(d.get(key)),
        Py::Pairs(pairs) => {
            Some(
                pairs
                    .iter()
                    .rev()
                    .find_map(|p| match p.as_array().map(Vec::as_slice) {
                        Some([Value::String(k), x]) if k == key => Some(x),
                        _ => None,
                    }),
            )
        }
        _ => None,
    }
}

/// `str(value)`.
pub fn str_of(v: &Value) -> String {
    match py(v) {
        Py::Str(s) => s.to_string(),
        _ => repr(v),
    }
}

fn float_repr(f: f64) -> String {
    if f.is_nan() {
        "nan".into()
    } else if f.is_infinite() {
        if f > 0.0 { "inf" } else { "-inf" }.into()
    } else {
        py_json::float_repr(f)
    }
}

fn join(items: &[Value]) -> String {
    items.iter().map(repr).collect::<Vec<_>>().join(", ")
}

/// `repr(value)`. Sets print in the bindings' sorted order, not CPython's hash order.
pub fn repr(v: &Value) -> String {
    match py(v) {
        Py::None => "None".into(),
        Py::Bool(b) => if b { "True" } else { "False" }.into(),
        Py::Int(i) => i.to_string(),
        Py::Float(f) => float_repr(f),
        Py::Str(s) => py_text::repr(s),
        Py::Bytes(b) => super::api::bytes_repr(&b),
        Py::List(x) => format!("[{}]", join(x)),
        Py::Tuple([one]) => format!("({},)", repr(one)),
        Py::Tuple(x) => format!("({})", join(x)),
        Py::Set([]) => "set()".into(),
        Py::Set(x) => format!("{{{}}}", join(x)),
        Py::Dict(d) => {
            let items: Vec<String> = d
                .iter()
                .map(|(k, x)| format!("{}: {}", py_text::repr(k), repr(x)))
                .collect();
            format!("{{{}}}", items.join(", "))
        }
        Py::Pairs(pairs) => {
            let items: Vec<String> = pairs
                .iter()
                .filter_map(|p| match p.as_array().map(Vec::as_slice) {
                    Some([k, x]) => Some(format!("{}: {}", repr(k), repr(x))),
                    _ => None,
                })
                .collect();
            format!("{{{}}}", items.join(", "))
        }
        Py::Other => "<object>".into(),
    }
}
