//! `json.loads(bytes)` and `json.dumps(value, separators=(",", ":"))` (`ensure_ascii=True`) of
//! values `py_value` holds.

use py_value::{PyError, PyInt, PyValue};

/// `json.loads(bytes)`: `json.detect_encoding`, `decode(..., "surrogatepass")`, the decoder.
pub fn loads_bytes(data: &[u8]) -> Result<PyValue, PyError> {
    let decoded = crate::decode(data, crate::detect_encoding(data))
        .map_err(|m| PyError::new("UnicodeDecodeError", m))?;
    py_value::loads(&decoded).map_err(|e| match e {
        py_value::DecodeError::Json(message) => PyError::new("JSONDecodeError", message),
        py_value::DecodeError::Other(e) => e,
    })
}

/// `json.dumps(value, separators=(",", ":"))` (ASCII only, Python float text, NaN/Infinity).
pub fn dumps(value: &PyValue) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

/// A `str` as `json.dumps` with `ensure_ascii=True` writes it.
pub fn json_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            c => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
}

/// `float.__repr__` as `json.dumps` writes a float.
pub fn json_float(x: f64) -> String {
    match x {
        x if x.is_nan() => "NaN".into(),
        x if x.is_infinite() => if x > 0.0 { "Infinity" } else { "-Infinity" }.into(),
        x => py_json::float_repr(x),
    }
}

enum Piece<'a> {
    Value(&'a PyValue),
    Key(&'a str, bool),
    Comma,
    Close(char),
}

fn write_json(root: &PyValue, out: &mut String) {
    let mut todo = vec![Piece::Value(root)];
    while let Some(piece) = todo.pop() {
        match piece {
            Piece::Key(k, first) => {
                if !first {
                    out.push(',');
                }
                json_str(k, out);
                out.push(':');
            }
            Piece::Comma => out.push(','),
            Piece::Close(c) => out.push(c),
            Piece::Value(value) => match value {
                PyValue::Null => out.push_str("null"),
                PyValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
                PyValue::Int(PyInt::Small(i)) => out.push_str(&i.to_string()),
                PyValue::Int(PyInt::Big(digits)) => out.push_str(digits),
                PyValue::Float(x) => out.push_str(&json_float(*x)),
                PyValue::Str(s) => json_str(s, out),
                PyValue::List(items) => {
                    out.push('[');
                    todo.push(Piece::Close(']'));
                    for (i, v) in items.iter().enumerate().rev() {
                        todo.push(Piece::Value(v));
                        if i > 0 {
                            todo.push(Piece::Comma);
                        }
                    }
                }
                PyValue::Dict(map) => {
                    out.push('{');
                    todo.push(Piece::Close('}'));
                    for (i, (k, v)) in map.iter().enumerate().rev() {
                        todo.push(Piece::Value(v));
                        todo.push(Piece::Key(k, i == 0));
                    }
                }
            },
        }
    }
}
