//! What the original does with whatever a case passes, on the values as the bindings pass them
//! (`src/pyconv.rs`: `{"$bytes": [...]}`, `{"$int": "..."}`, `{"$tuple": [...]}`, ...), with
//! CPython 3.13's exception texts: `n < 0`, `field << 3`, `len()`, `bytes + x`,
//! `struct.pack("<Q", x)`, `x[key]`, `x.get(key)`, `f"{x:x}"`, `bytes([x])`, iteration, `str()`
//! and `int()`.

use num_bigint::{BigInt, BigUint, Sign};
use py_args::{PyArg, type_name};
use py_value::PyInt;
use serde_json::Value;

use super::api;

/// `Err("Class: message")` for the bindings.
pub fn raise(class: &str, message: impl std::fmt::Display) -> String {
    format!("{class}: {message}")
}

/// An `int` (a `bool` is one).
pub fn int_of(v: &Value) -> Option<BigInt> {
    match v {
        Value::Bool(b) => Some(BigInt::from(u8::from(*b))),
        Value::Number(n) if !n.is_f64() => n.to_string().parse().ok(),
        Value::Object(o) if o.len() == 1 => o.get("$int")?.as_str()?.parse().ok(),
        _ => None,
    }
}

/// A `float`.
pub fn float_of(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) if n.is_f64() => n.as_f64(),
        Value::Object(o) if o.len() == 1 => {
            if let Some(text) = o.get("$float") {
                return text.as_str()?.parse().ok();
            }
            Some(match o.get("$num")?.as_str()? {
                "Infinity" => f64::INFINITY,
                "-Infinity" => f64::NEG_INFINITY,
                "-0" => -0.0,
                _ => f64::NAN,
            })
        }
        _ => None,
    }
}

/// A `bytes` value.
pub fn bytes_of(v: &Value) -> Option<Vec<u8>> {
    match PyArg::of(v) {
        PyArg::Seq("bytes", items) => Some(
            items
                .iter()
                .map(|b| b.as_u64().and_then(|b| u8::try_from(b).ok()).unwrap_or(0))
                .collect(),
        ),
        _ => None,
    }
}

/// `str(value)`.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_value::bridge::repr(other),
    }
}

pub fn truthy(v: &Value) -> bool {
    py_value::bridge::truthy(v)
}

fn negative() -> String {
    raise(api::NegativeVarint.class(), api::NegativeVarint)
}

/// `varint(n)`'s checks: `n < 0` (an int, bool or float compares), then `n & 0x7F` (an int).
pub fn uint(v: &Value) -> Result<BigUint, String> {
    if let Some(n) = int_of(v) {
        return n.to_biguint().ok_or_else(negative);
    }
    match float_of(v) {
        Some(f) if f < 0.0 => Err(negative()),
        Some(_) => Err(raise(
            "TypeError",
            "unsupported operand type(s) for &: 'float' and 'int'",
        )),
        None => Err(raise(
            "TypeError",
            format!(
                "'<' not supported between instances of '{}' and 'int'",
                type_name(v)
            ),
        )),
    }
}

/// `varint((field << 3) | wire)`.
pub fn key(field: &Value, wire: u8) -> Result<Vec<u8>, String> {
    let field = int_of(field).ok_or_else(|| {
        let shown = type_name(field);
        raise(
            "TypeError",
            format!("unsupported operand type(s) for <<: '{shown}' and 'int'"),
        )
    })?;
    api::varint_int(&((field << 3u8) | BigInt::from(wire))).map_err(|_| negative())
}

/// `len(value)`.
fn len_of(v: &Value) -> Result<usize, String> {
    PyArg::of(v).py_len()
}

/// The bytes `pstr(field, value)` appends after the length: a `str` is encoded, `bytes` pass;
/// `len()` fails first for a value without one, then `bytes + value`.
pub fn pstr_value(v: &Value) -> Result<Vec<u8>, String> {
    if let Value::String(s) = v {
        return Ok(s.as_bytes().to_vec());
    }
    len_of(v)?;
    bytes_of(v).ok_or_else(|| {
        let shown = type_name(v);
        raise("TypeError", format!("can't concat {shown} to bytes"))
    })
}

/// `pstr(field, value)`.
pub fn pstr(field: &Value, value: &Value) -> Result<Vec<u8>, String> {
    let mut out = key(field, 2)?;
    let value = pstr_value(value)?;
    out.extend(api::varint(value.len() as u64));
    out.extend(value);
    Ok(out)
}

/// `struct.pack("<Q", value)`.
pub fn pack_q(v: &Value) -> Result<u64, String> {
    let n = int_of(v).ok_or_else(|| raise("error", "required argument is not an integer"))?;
    u64::try_from(n).map_err(|_| {
        raise(
            "error",
            "'Q' format requires 0 <= number <= 18446744073709551615",
        )
    })
}

/// `value[key]` with a `str` key.
pub fn item<'a>(v: &'a Value, key: &str) -> Result<&'a Value, String> {
    let missing = || raise("KeyError", py_text::repr(key));
    match PyArg::of(v) {
        PyArg::Dict(map) => map.get(key).ok_or_else(missing),
        PyArg::Pairs(_) => get(v, key)?.ok_or_else(missing),
        PyArg::Seq(name @ ("list" | "tuple"), _) => Err(raise(
            "TypeError",
            format!("{name} indices must be integers or slices, not str"),
        )),
        PyArg::Seq("bytes", _) => Err(raise(
            "TypeError",
            "byte indices must be integers or slices, not str",
        )),
        PyArg::Str(_) => Err(raise(
            "TypeError",
            "string indices must be integers, not 'str'",
        )),
        other => Err(raise(
            "TypeError",
            format!("'{}' object is not subscriptable", other.type_name()),
        )),
    }
}

/// `value.get(key)` on a dict; `AttributeError` for any other type.
pub fn get<'a>(v: &'a Value, key: &str) -> Result<Option<&'a Value>, String> {
    match PyArg::of(v) {
        PyArg::Dict(map) => Ok(map.get(key)),
        PyArg::Pairs(pairs) => Ok(pairs.iter().rev().find_map(|p| match p.as_array() {
            Some(pair) if pair.len() == 2 && pair[0] == key => Some(&pair[1]),
            _ => None,
        })),
        other => Err(raise(
            "AttributeError",
            format!("'{}' object has no attribute 'get'", other.type_name()),
        )),
    }
}

/// `f"{value:x}"`.
pub fn hex(v: &Value) -> Result<String, String> {
    if let Some(n) = int_of(v) {
        let sign = if n.sign() == Sign::Minus { "-" } else { "" };
        return Ok(format!("{sign}{}", n.magnitude().to_str_radix(16)));
    }
    let shown = type_name(v);
    if float_of(v).is_some() || v.is_string() {
        return Err(raise(
            "ValueError",
            format!("Unknown format code 'x' for object of type '{shown}'"),
        ));
    }
    Err(raise(
        "TypeError",
        format!("unsupported format string passed to {shown}.__format__"),
    ))
}

/// `bytes([value])`.
pub fn byte(v: &Value) -> Result<u8, String> {
    match int_of(v) {
        Some(n) => {
            u8::try_from(n).map_err(|_| raise("ValueError", "bytes must be in range(0, 256)"))
        }
        None => Err(raise(
            "TypeError",
            format!(
                "'{}' object cannot be interpreted as an integer",
                type_name(v)
            ),
        )),
    }
}

/// `pstr(field, item)` for each item of `for item in value`.
pub fn pstr_items(v: &Value) -> Result<Vec<Vec<u8>>, String> {
    PyArg::of(v).items()?.iter().map(pstr_value).collect()
}

/// The argument `pdecode(data)` walks, as bytes: `len(data)` and `data[0] & 0x7F` fail first for
/// anything but `bytes` or an empty sized value.
pub fn proto_data(v: &Value) -> Result<Vec<u8>, String> {
    if let Some(b) = bytes_of(v) {
        return Ok(b);
    }
    if len_of(v)? == 0 {
        return Ok(Vec::new());
    }
    // `data[0]`: a set is not subscriptable, a dict looks the key 0 up.
    let first = PyArg::of(v).index(0)?;
    if int_of(&first).is_some() {
        // A sequence of ints decodes like bytes until a slice of it is used as bytes (then
        // `AttributeError` or `TypeError`, depending on the field). No case passes one.
        return Err(raise(
            "NotImplementedError",
            "pdecode over a sequence of ints is not ported",
        ));
    }
    let shown = type_name(&first);
    Err(raise(
        "TypeError",
        format!("unsupported operand type(s) for &: '{shown}' and 'int'"),
    ))
}

/// `int(bytes)`: ASCII digits with `_`, a sign and ASCII whitespace (`bytes.isspace`) around.
fn int_of_bytes(b: &[u8]) -> Option<PyInt> {
    let text = std::str::from_utf8(b).ok()?;
    let inner = text.trim_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    if !inner
        .bytes()
        .all(|c| c.is_ascii_digit() || b"+-_".contains(&c))
    {
        return None;
    }
    py_text::parse_int(inner).ok()
}

impl api::PyData for Value {
    fn is_none(&self) -> bool {
        self.is_null()
    }
    fn truthy(&self) -> bool {
        truthy(self)
    }
    fn py_str(&self) -> String {
        py_str(self)
    }
    fn text(&self) -> Option<&str> {
        self.as_str()
    }
    fn list(&self) -> Option<Vec<&Self>> {
        self.as_array().map(|items| items.iter().collect())
    }
    fn int(&self) -> Option<PyInt> {
        if let Some(n) = int_of(self) {
            return Some(
                i64::try_from(&n).map_or_else(|_| PyInt::Big(n.to_string()), PyInt::Small),
            );
        }
        if let Some(f) = float_of(self) {
            return py_value::PyValue::Float(f).py_int().ok();
        }
        match self {
            Value::String(s) => py_text::parse_int(s).ok(),
            other => int_of_bytes(&bytes_of(other)?),
        }
    }
}
