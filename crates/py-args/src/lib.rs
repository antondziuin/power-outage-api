//! Python arguments as the rust-anything bindings hand them to a unit's wrapper functions: a
//! `serde_json::Value` in the recorder's encoding (`{"$tuple": [..]}`, `{"$set": [..]}`,
//! `{"$bytes": [..]}`, `{"$dict": [[key, value], ..]}` for a dict with keys that are not all `str`,
//! `{"$int": ".."}`, `{"$float": ".."}`, `{"$num": ".."}`), and what Python does with them:
//! the type name its error messages print, `iter`/`list`, `len`, `value[i]`, and attribute
//! access on a dataclass instance.
//!
//! A dataclass instance is recorded as `{"$object": "Name", "attrs": {..}}`; the diff driver
//! loads only the port, so it cannot rebuild the class and hands the port that dict as it is.
//! [`attr`] reads an attribute of such an instance.
//!
//! Errors are `"Class: message"` texts, as the generated bindings raise them. Not a unit of the
//! original: a support crate (rust/notes/unit-playbook.md, section 1).

#![forbid(unsafe_code)]

use serde_json::{Map, Value, json};

/// A Python argument as `iter`, `len` and indexing see it.
#[derive(Clone, Copy, Debug)]
pub enum PyArg<'a> {
    /// A `list`, `tuple`, `set` or `bytes` (items are ints): the type name and the items.
    Seq(&'static str, &'a [Value]),
    /// A `dict` with `str` keys.
    Dict(&'a Map<String, Value>),
    /// A `dict` with other keys: `[key, value]` pairs.
    Pairs(&'a [Value]),
    Str(&'a str),
    /// Not iterable: `NoneType`, `bool`, `int` or `float`.
    Scalar(&'static str),
}

impl<'a> PyArg<'a> {
    pub fn of(value: &'a Value) -> Self {
        match value {
            Value::Array(items) => PyArg::Seq("list", items),
            Value::String(s) => PyArg::Str(s),
            Value::Null => PyArg::Scalar("NoneType"),
            Value::Bool(_) => PyArg::Scalar("bool"),
            Value::Number(n) if n.is_f64() => PyArg::Scalar("float"),
            Value::Number(_) => PyArg::Scalar("int"),
            Value::Object(o) if o.len() == 1 => match o.iter().next() {
                Some((k, Value::Array(items))) => match k.as_str() {
                    "$tuple" => PyArg::Seq("tuple", items),
                    "$set" => PyArg::Seq("set", items),
                    "$bytes" => PyArg::Seq("bytes", items),
                    "$dict" => PyArg::Pairs(items),
                    _ => PyArg::Dict(o),
                },
                Some((k, _)) if k == "$int" => PyArg::Scalar("int"),
                Some((k, _)) if k == "$float" || k == "$num" => PyArg::Scalar("float"),
                _ => PyArg::Dict(o),
            },
            Value::Object(o) => PyArg::Dict(o),
        }
    }

    /// `type(value).__name__`.
    pub fn type_name(self) -> &'static str {
        match self {
            PyArg::Seq(name, _) | PyArg::Scalar(name) => name,
            PyArg::Dict(_) | PyArg::Pairs(_) => "dict",
            PyArg::Str(_) => "str",
        }
    }

    /// `list(value)`: the items, the keys of a dict, the characters of a `str`.
    pub fn items(self) -> Result<Vec<Value>, String> {
        Ok(match self {
            PyArg::Seq(_, items) => items.to_vec(),
            PyArg::Dict(map) => map.keys().map(|k| json!(k)).collect(),
            PyArg::Pairs(pairs) => pairs
                .iter()
                .map(|p| p.get(0).cloned().unwrap_or_default())
                .collect(),
            PyArg::Str(s) => s.chars().map(|c| json!(c.to_string())).collect(),
            PyArg::Scalar(name) => {
                return Err(format!("TypeError: '{name}' object is not iterable"));
            }
        })
    }

    /// `len(value)`.
    pub fn py_len(self) -> Result<usize, String> {
        Ok(match self {
            PyArg::Seq(_, items) | PyArg::Pairs(items) => items.len(),
            PyArg::Dict(map) => map.len(),
            PyArg::Str(s) => s.chars().count(),
            PyArg::Scalar(name) => {
                return Err(format!("TypeError: object of type '{name}' has no len()"));
            }
        })
    }

    /// `value[index]`: a negative index counts from the end; a dict looks the int key up (equal
    /// to `False`/`True` and to a float of the same value, as Python's hashing makes it).
    pub fn index(self, index: i64) -> Result<Value, String> {
        let at = |len: usize| {
            let len = i64::try_from(len).unwrap_or(i64::MAX);
            let i = if index < 0 { index + len } else { index };
            (0..len)
                .contains(&i)
                .then(|| usize::try_from(i).unwrap_or(0))
        };
        let out_of_range = |name: &str| match name {
            "bytes" => "IndexError: index out of range".to_string(),
            name => format!("IndexError: {name} index out of range"),
        };
        match self {
            PyArg::Seq("set", _) | PyArg::Scalar(_) => Err(format!(
                "TypeError: '{}' object is not subscriptable",
                self.type_name()
            )),
            PyArg::Seq(name, items) => at(items.len())
                .map(|i| items[i].clone())
                .ok_or_else(|| out_of_range(name)),
            PyArg::Str(s) => at(s.chars().count())
                .and_then(|i| s.chars().nth(i))
                .map(|c| json!(c.to_string()))
                .ok_or_else(|| out_of_range("string")),
            PyArg::Pairs(pairs) => pairs
                .iter()
                .find(|p| p.get(0).and_then(number) == Some(index as f64))
                .map(|p| p.get(1).cloned().unwrap_or_default())
                .ok_or_else(|| format!("KeyError: {index}")),
            PyArg::Dict(_) => Err(format!("KeyError: {index}")),
        }
    }
}

/// The value of a Python number (`bool` included) as `==` compares it with an `int`.
fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => n.as_f64(),
        Value::Object(o) => o
            .get("$float")
            .and_then(Value::as_str)
            .and_then(|f| f.parse().ok())
            .or_else(|| (o.get("$num")? == "-0").then_some(0.0)),
        _ => None,
    }
}

/// `type(value).__name__`.
pub fn type_name(value: &Value) -> &'static str {
    PyArg::of(value).type_name()
}

/// `value.<name>` where the original expects an instance of the dataclass `class`: the
/// instance arrives as `{"$object": class, "attrs": {..}}` (see the crate docs); any other value
/// raises `AttributeError: '<type>' object has no attribute '<name>'`, as it would in Python.
pub fn attr<'a>(value: &'a Value, class: &str, name: &str) -> Result<&'a Value, String> {
    let instance = value
        .as_object()
        .filter(|o| o.len() == 2 && o.get("$object").is_some_and(|c| c == class));
    let fields = instance.and_then(|o| o.get("attrs")?.as_object());
    let owner = if fields.is_some() {
        class
    } else {
        type_name(value)
    };
    let error = || format!("AttributeError: '{owner}' object has no attribute '{name}'");
    fields.and_then(|fields| fields.get(name)).ok_or_else(error)
}
