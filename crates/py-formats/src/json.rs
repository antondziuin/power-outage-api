//! `json.dumps(value, ensure_ascii=False)` of CPython 3.13 with the default separators
//! (`", "`, `": "`) and dict order kept: `NaN`, `Infinity`, big ints and `float.__repr__` as
//! Python writes them.

use py_value::PyValue;

/// `json.dumps(value, ensure_ascii=False)`.
pub fn dumps(value: &PyValue) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

enum Piece<'a> {
    Value(&'a PyValue),
    Key(&'a str, bool),
    Sep(&'static str),
    Close(char),
}

fn write_json(root: &PyValue, out: &mut String) {
    let mut todo = vec![Piece::Value(root)];
    while let Some(piece) = todo.pop() {
        match piece {
            Piece::Key(k, first) => {
                if !first {
                    out.push_str(", ");
                }
                json_str(k, out);
                out.push_str(": ");
            }
            Piece::Sep(sep) => out.push_str(sep),
            Piece::Close(c) => out.push(c),
            Piece::Value(value) => match value {
                PyValue::Null => out.push_str("null"),
                PyValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
                PyValue::Int(i) => out.push_str(&PyValue::Int(i.clone()).py_str()),
                PyValue::Float(x) if x.is_nan() => out.push_str("NaN"),
                PyValue::Float(x) if x.is_infinite() => {
                    out.push_str(if *x > 0.0 { "Infinity" } else { "-Infinity" })
                }
                PyValue::Float(x) => out.push_str(&py_json::float_repr(*x)),
                PyValue::Str(s) => json_str(s, out),
                PyValue::List(items) => {
                    out.push('[');
                    todo.push(Piece::Close(']'));
                    for (i, item) in items.iter().enumerate().rev() {
                        todo.push(Piece::Value(item));
                        if i > 0 {
                            todo.push(Piece::Sep(", "));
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

/// A `str` as `json.dumps(..., ensure_ascii=False)` writes it.
fn json_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match u32::from(c) {
            0x22 => out.push_str(r#"\""#),
            0x5C => out.push_str(r"\\"),
            0x0A => out.push_str(r"\n"),
            0x0D => out.push_str(r"\r"),
            0x09 => out.push_str(r"\t"),
            0x08 => out.push_str(r"\b"),
            0x0C => out.push_str(r"\f"),
            code if code < 0x20 => out.push_str(&format!("{}u{code:04x}", char::from(0x5C))),
            _ => out.push(c),
        }
    }
    out.push('"');
}
