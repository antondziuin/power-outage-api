//! [`PyValue`] in the JSON encoding of the rust-anything Python bindings (feature `bridge`).
//!
//! A unit crate's wrappers take and return `serde_json::Value`; the generated `pyconv.rs` turns
//! it into the Python object, with markers for what JSON cannot hold (`{"$int": "..."}`,
//! `{"$num": "NaN"}`, `{"$tuple": [...]}`, ...). [`to_bridge`] gives the value that becomes the
//! same Python object as a `PyValue`; [`from_bridge`] reads a Python argument back.
//! [`repr`] and [`truthy`] are `repr()` and `bool()` of any argument the bindings pass, tuples,
//! sets and bytes included.

use crate::{PyInt, PyValue, rebuild};
use serde_json::{Map, Number, Value, json};

/// The value the bindings turn into the same Python object (dict order kept). Iterative, like
/// `Clone`; the bindings' own conversion to Python still recurses once per level, so a caller
/// handing a deep value to Python checks [`deeper_than`] first.
pub fn to_bridge(value: &PyValue) -> Value {
    rebuild(
        value,
        |scalar| match scalar {
            PyValue::Bool(b) => Value::Bool(*b),
            PyValue::Int(PyInt::Small(i)) => Value::from(*i),
            PyValue::Int(PyInt::Big(text)) => json!({ "$int": text }),
            PyValue::Float(x) if x.is_nan() => json!({"$num": "NaN"}),
            PyValue::Float(x) if x.is_infinite() => {
                json!({"$num": if *x > 0.0 { "Infinity" } else { "-Infinity" }})
            }
            PyValue::Float(x) if *x == 0.0 && x.is_sign_negative() => json!({"$num": "-0"}),
            PyValue::Float(x) => Number::from_f64(*x).map_or(Value::Null, Value::Number),
            PyValue::Str(s) => Value::String(s.clone()),
            _ => Value::Null,
        },
        Value::Array,
        |map, values| Value::Object(map.keys().cloned().zip(values).collect::<Map<_, _>>()),
    )
}

/// A Python argument as the bindings pass it, as a [`PyValue`]. `Err` names the Python type of
/// a value `PyValue` cannot hold (`tuple`, `set`, `bytes`, a `dict` with keys that are not
/// `str`), wherever it is nested.
pub fn from_bridge(value: &Value) -> Result<PyValue, &'static str> {
    enum Step<'a> {
        Visit(&'a Value),
        BuildList(usize),
        BuildDict(&'a Map<String, Value>),
    }
    let mut stack = vec![Step::Visit(value)];
    let mut out: Vec<PyValue> = Vec::new();
    while let Some(step) = stack.pop() {
        match step {
            Step::BuildList(len) => {
                let items = out.split_off(out.len() - len);
                out.push(PyValue::List(items));
            }
            Step::BuildDict(map) => {
                let values = out.split_off(out.len() - map.len());
                out.push(PyValue::Dict(map.keys().cloned().zip(values).collect()));
            }
            Step::Visit(v) => {
                let scalar = match v {
                    Value::Null => PyValue::Null,
                    Value::Bool(b) => PyValue::Bool(*b),
                    Value::Number(n) => match n.as_i64() {
                        Some(i) if !n.is_f64() => PyValue::Int(PyInt::Small(i)),
                        _ if !n.is_f64() => PyValue::Int(PyInt::Big(n.to_string())),
                        _ => PyValue::Float(n.as_f64().unwrap_or(f64::NAN)),
                    },
                    Value::String(s) => PyValue::Str(s.clone()),
                    Value::Array(items) => {
                        stack.push(Step::BuildList(items.len()));
                        stack.extend(items.iter().rev().map(Step::Visit));
                        continue;
                    }
                    Value::Object(map) => match marker(map) {
                        Some(("$int", Value::String(text))) => {
                            PyValue::Int(crate::int_from_str(text).map_err(|_| "int")?)
                        }
                        Some(("$float", Value::String(text))) => {
                            PyValue::Float(text.parse().map_err(|_| "float")?)
                        }
                        Some(("$num", Value::String(text))) => {
                            PyValue::Float(match text.as_str() {
                                "Infinity" => f64::INFINITY,
                                "-Infinity" => f64::NEG_INFINITY,
                                "-0" => -0.0,
                                _ => f64::NAN,
                            })
                        }
                        Some(("$tuple", _)) => return Err("tuple"),
                        Some(("$set", _)) => return Err("set"),
                        Some(("$bytes", _)) => return Err("bytes"),
                        Some(("$dict", _)) => return Err("dict"),
                        _ => {
                            stack.push(Step::BuildDict(map));
                            stack.extend(map.values().rev().map(Step::Visit));
                            continue;
                        }
                    },
                };
                out.push(scalar);
            }
        }
    }
    Ok(out.pop().unwrap_or(PyValue::Null))
}

/// A one-key object whose key starts with `$`: a marker of the bindings.
fn marker(map: &Map<String, Value>) -> Option<(&str, &Value)> {
    let (key, inner) = map.iter().next()?;
    (map.len() == 1 && key.starts_with('$')).then_some((key.as_str(), inner))
}

/// `bool(value)` of a Python argument as the bindings pass it (tuples, sets and bytes included).
/// An omitted argument (`{"$undefined": true}`) is false, like the `None` the binding gives it.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => match marker(map) {
            Some(("$undefined", _)) => false,
            Some(("$num", n)) => n != "-0",
            Some(("$float", Value::String(t))) => t.parse::<f64>().is_ok_and(|x| x != 0.0),
            Some((_, Value::Array(items))) => !items.is_empty(),
            Some(_) => true,
            None => !map.is_empty(),
        },
    }
}

/// `bytes.__repr__`.
fn bytes_repr(items: &[Value]) -> String {
    let bytes: Vec<u8> = items
        .iter()
        .map(|b| u8::try_from(b.as_u64().unwrap_or_default()).unwrap_or_default())
        .collect();
    let quote = if bytes.contains(&b'\'') && !bytes.contains(&b'"') {
        '"'
    } else {
        '\''
    };
    let mut out = format!("b{quote}");
    for b in bytes {
        match b {
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\\' => out.push_str("\\\\"),
            b if char::from(b) == quote => out.extend(['\\', quote]),
            0x20..0x7f => out.push(char::from(b)),
            b => out.push_str(&format!("\\x{b:02x}")),
        }
    }
    out.push(quote);
    out
}

/// `repr(value)` (also `str(value)` of anything but a `str`) of a Python argument as the
/// bindings pass it. A set prints in the encoding's
/// (sorted) order, where CPython uses hash order.
pub fn repr(value: &Value) -> String {
    enum Piece<'a> {
        Val(&'a Value),
        Lit(&'static str),
        Key(&'a str),
    }
    fn push_items<'a>(stack: &mut Vec<Piece<'a>>, items: &'a [Value], close: &'static str) {
        stack.push(Piece::Lit(close));
        for (i, item) in items.iter().enumerate().rev() {
            stack.push(Piece::Val(item));
            if i > 0 {
                stack.push(Piece::Lit(", "));
            }
        }
    }
    let mut out = String::new();
    let mut stack = vec![Piece::Val(value)];
    while let Some(piece) = stack.pop() {
        match piece {
            Piece::Lit(s) => out.push_str(s),
            Piece::Key(k) => {
                out.push_str(&py_text::repr(k));
                out.push_str(": ");
            }
            Piece::Val(Value::Null) => out.push_str("None"),
            Piece::Val(Value::Bool(b)) => out.push_str(if *b { "True" } else { "False" }),
            Piece::Val(Value::Number(n)) if n.is_f64() => {
                out.push_str(&crate::float_str(n.as_f64().unwrap_or(f64::NAN)));
            }
            Piece::Val(Value::Number(n)) => out.push_str(&n.to_string()),
            Piece::Val(Value::String(s)) => out.push_str(&py_text::repr(s)),
            Piece::Val(Value::Array(items)) => {
                out.push('[');
                push_items(&mut stack, items, "]");
            }
            Piece::Val(Value::Object(map)) => match marker(map) {
                Some(("$tuple", Value::Array(items))) if items.len() == 1 => {
                    out.push('(');
                    stack.push(Piece::Lit(",)"));
                    stack.push(Piece::Val(&items[0]));
                }
                Some(("$tuple", Value::Array(items))) => {
                    out.push('(');
                    push_items(&mut stack, items, ")");
                }
                Some(("$set", Value::Array(items))) if items.is_empty() => out.push_str("set()"),
                Some(("$set", Value::Array(items))) => {
                    out.push('{');
                    push_items(&mut stack, items, "}");
                }
                Some(("$bytes", Value::Array(items))) => out.push_str(&bytes_repr(items)),
                Some(("$int" | "$float", Value::String(text))) => out.push_str(text),
                Some(("$num", n)) => out.push_str(match n.as_str() {
                    Some("NaN") => "nan",
                    Some("Infinity") => "inf",
                    Some("-Infinity") => "-inf",
                    _ => "-0.0",
                }),
                Some(("$dict", Value::Array(pairs))) => {
                    out.push('{');
                    stack.push(Piece::Lit("}"));
                    for (i, p) in pairs.iter().enumerate().rev() {
                        stack.push(Piece::Val(&p[1]));
                        stack.push(Piece::Lit(": "));
                        stack.push(Piece::Val(&p[0]));
                        if i > 0 {
                            stack.push(Piece::Lit(", "));
                        }
                    }
                }
                _ => {
                    out.push('{');
                    stack.push(Piece::Lit("}"));
                    for (i, (k, v)) in map.iter().enumerate().rev() {
                        stack.push(Piece::Val(v));
                        stack.push(Piece::Key(k));
                        if i > 0 {
                            stack.push(Piece::Lit(", "));
                        }
                    }
                }
            },
        }
    }
    out
}

/// Whether `value` holds anything `limit` or more containers deep (the value itself is level 0).
/// Used to refuse results the bindings and the recorder cannot carry to Python
/// (`MAX_BRIDGE_DEPTH`, rust/notes/unit-playbook.md).
pub fn deeper_than(value: &PyValue, limit: usize) -> bool {
    let mut stack = vec![(value, 0)];
    while let Some((value, level)) = stack.pop() {
        if level >= limit {
            return true;
        }
        match value {
            PyValue::List(items) => stack.extend(items.iter().map(|v| (v, level + 1))),
            PyValue::Dict(map) => stack.extend(map.values().map(|v| (v, level + 1))),
            _ => {}
        }
    }
    false
}
