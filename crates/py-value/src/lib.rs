//! Python values as CPython's `json` decoder builds them, with dict insertion order kept, and
//! the Python semantics the original applies to them: truthiness, `str()`, `repr()`, `int()`,
//! iteration.
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 1).
//! `py-json` parses into a sorted map, which is right for the canonical `sort_keys=True` text
//! but loses the order the original keeps everywhere else (ADR-016: Python dict key order in
//! JSON; `scraper._normalize_streets` iterates a dict in page order) and decodes whole documents
//! only. [`decode::raw_decode`] is `JSONDecoder.raw_decode` (a value in the middle of a text,
//! as `app/scraper.py` reads the DTEK page), [`decode::loads`] is `json.loads`.
//! [`PyValue::to_py_json`] converts for `py_json::canonical`. Text rules (`isspace`, `repr` of a
//! `str`, `int(text)`) come from `py-text`.

#![forbid(unsafe_code)]

#[cfg(feature = "bridge")]
pub mod bridge;
pub mod decode;

pub use decode::{DecodeError, loads, loads_within, raw_decode};
use indexmap::IndexMap;
pub use py_text::PyInt;

/// A Python value built from JSON (`None`, `bool`, `int`, `float`, `str`, `list`, `dict`).
#[derive(Debug)]
pub enum PyValue {
    Null,
    Bool(bool),
    Int(PyInt),
    Float(f64),
    Str(String),
    List(Vec<PyValue>),
    /// A Python `dict`: insertion order; a repeated key keeps its first place and its last value.
    Dict(IndexMap<String, PyValue>),
}

/// A Python exception: its class name and message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyError {
    pub class: &'static str,
    pub message: String,
}

impl PyError {
    pub fn new(class: &'static str, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for PyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for PyError {}

/// `int(text)` as Python raises it.
pub fn int_from_str(text: &str) -> Result<PyInt, PyError> {
    py_text::parse_int(text).map_err(|e| PyError::new("ValueError", e.int_message(text)))
}

/// `str(float)`: `float.__repr__`, with `nan` and `inf`.
pub fn float_str(x: f64) -> String {
    match x {
        x if x.is_nan() => "nan".to_string(),
        x if x.is_infinite() => if x > 0.0 { "inf" } else { "-inf" }.to_string(),
        x => py_json::float_repr(x),
    }
}

impl PyValue {
    /// The Python type name, as error messages print it.
    pub fn type_name(&self) -> &'static str {
        match self {
            PyValue::Null => "NoneType",
            PyValue::Bool(_) => "bool",
            PyValue::Int(_) => "int",
            PyValue::Float(_) => "float",
            PyValue::Str(_) => "str",
            PyValue::List(_) => "list",
            PyValue::Dict(_) => "dict",
        }
    }

    /// `bool(value)`.
    pub fn truthy(&self) -> bool {
        match self {
            PyValue::Null => false,
            PyValue::Bool(b) => *b,
            PyValue::Int(i) => *i != PyInt::Small(0),
            PyValue::Float(x) => *x != 0.0,
            PyValue::Str(s) => !s.is_empty(),
            PyValue::List(items) => !items.is_empty(),
            PyValue::Dict(map) => !map.is_empty(),
        }
    }

    /// `value.get(key)` on a dict; `None` for a missing key or a value that is not a dict.
    pub fn get(&self, key: &str) -> Option<&PyValue> {
        match self {
            PyValue::Dict(map) => map.get(key),
            _ => None,
        }
    }

    /// `str(value)` (also `format(value, "")` in an f-string).
    pub fn py_str(&self) -> String {
        match self {
            PyValue::Str(s) => s.clone(),
            other => other.repr(),
        }
    }

    /// `repr(value)`.
    pub fn repr(&self) -> String {
        let mut out = String::new();
        self.write_repr(&mut out);
        out
    }

    fn write_repr(&self, out: &mut String) {
        enum Piece<'a> {
            Val(&'a PyValue),
            Lit(&'static str),
            Key(&'a str),
        }
        let mut stack = vec![Piece::Val(self)];
        while let Some(piece) = stack.pop() {
            match piece {
                Piece::Lit(s) => out.push_str(s),
                Piece::Key(k) => {
                    out.push_str(&py_text::repr(k));
                    out.push_str(": ");
                }
                Piece::Val(PyValue::Null) => out.push_str("None"),
                Piece::Val(PyValue::Bool(b)) => out.push_str(if *b { "True" } else { "False" }),
                Piece::Val(PyValue::Int(i)) => out.push_str(&i.to_string()),
                Piece::Val(PyValue::Float(x)) => out.push_str(&float_str(*x)),
                Piece::Val(PyValue::Str(s)) => out.push_str(&py_text::repr(s)),
                Piece::Val(PyValue::List(items)) => {
                    out.push('[');
                    stack.push(Piece::Lit("]"));
                    for (i, item) in items.iter().enumerate().rev() {
                        stack.push(Piece::Val(item));
                        if i > 0 {
                            stack.push(Piece::Lit(", "));
                        }
                    }
                }
                Piece::Val(PyValue::Dict(map)) => {
                    out.push('{');
                    stack.push(Piece::Lit("}"));
                    for (i, (key, item)) in map.iter().enumerate().rev() {
                        stack.push(Piece::Val(item));
                        stack.push(Piece::Key(key));
                        if i > 0 {
                            stack.push(Piece::Lit(", "));
                        }
                    }
                }
            }
        }
    }

    /// The items `for x in value` visits: list items, dict keys, the characters of a `str`.
    pub fn iter_items(&self) -> Result<Vec<PyValue>, PyError> {
        Ok(match self {
            PyValue::List(items) => items.clone(),
            PyValue::Dict(map) => map.keys().cloned().map(PyValue::Str).collect(),
            PyValue::Str(s) => s.chars().map(|c| PyValue::Str(c.to_string())).collect(),
            other => {
                return Err(PyError::new(
                    "TypeError",
                    format!("'{}' object is not iterable", other.type_name()),
                ));
            }
        })
    }

    /// `int(value)`.
    pub fn py_int(&self) -> Result<PyInt, PyError> {
        match self {
            PyValue::Bool(b) => Ok(PyInt::Small(i64::from(*b))),
            PyValue::Int(i) => Ok(i.clone()),
            PyValue::Float(x) if x.is_nan() => Err(PyError::new(
                "ValueError",
                "cannot convert float NaN to integer",
            )),
            PyValue::Float(x) if x.is_infinite() => Err(PyError::new(
                "OverflowError",
                "cannot convert float infinity to integer",
            )),
            // The exact decimal expansion of the truncated float, as Python's int(float).
            PyValue::Float(x) => int_from_str(&format!("{:.0}", x.trunc().abs()))
                .map(|i| if *x < 0.0 { negate(i) } else { i }),
            PyValue::Str(s) => int_from_str(s),
            other => Err(PyError::new(
                "TypeError",
                format!(
                    "int() argument must be a string, a bytes-like object or a real number, not '{}'",
                    other.type_name()
                ),
            )),
        }
    }

    /// The same value for `py_json::canonical` (whose dicts are sorted, as `sort_keys=True`).
    pub fn to_py_json(&self) -> py_json::PyJson {
        use py_json::PyJson;
        rebuild(
            self,
            |scalar| match scalar {
                PyValue::Bool(b) => PyJson::Bool(*b),
                PyValue::Int(i) => PyJson::Int(i.to_string()),
                PyValue::Float(x) => PyJson::Float(*x),
                PyValue::Str(s) => PyJson::Str(s.clone()),
                _ => PyJson::Null,
            },
            PyJson::List,
            |map, values| PyJson::Dict(map.keys().cloned().zip(values).collect()),
        )
    }

    /// The dict, or the value itself when it is something else. `PyValue` implements `Drop`,
    /// so a pattern cannot move its contents out; these take them.
    pub fn into_dict(mut self) -> Result<IndexMap<String, PyValue>, PyValue> {
        if let PyValue::Dict(map) = &mut self {
            return Ok(std::mem::take(map));
        }
        Err(self)
    }

    /// The list, or the value itself when it is something else.
    pub fn into_list(mut self) -> Result<Vec<PyValue>, PyValue> {
        if let PyValue::List(items) = &mut self {
            return Ok(std::mem::take(items));
        }
        Err(self)
    }

    /// The string, or the value itself when it is something else.
    pub fn into_str(mut self) -> Result<String, PyValue> {
        if let PyValue::Str(text) = &mut self {
            return Ok(std::mem::take(text));
        }
        Err(self)
    }

    fn is_container(&self) -> bool {
        matches!(self, PyValue::List(_) | PyValue::Dict(_))
    }
}

// Cloning, comparing and dropping keep their own stacks: a value nested as deep as CPython
// decodes (2998 containers) would otherwise need more than 2 MiB of native stack (tests/depth.rs
// runs them on a 512 KiB thread).

/// Builds a value of `T` bottom-up from `value` without recursion: `leaf` maps a scalar, `list`
/// and `dict` build a container from its children, already mapped.
fn rebuild<T>(
    value: &PyValue,
    leaf: impl Fn(&PyValue) -> T,
    list: impl Fn(Vec<T>) -> T,
    dict: impl Fn(&IndexMap<String, PyValue>, Vec<T>) -> T,
) -> T {
    enum Task<'a> {
        Visit(&'a PyValue),
        List(usize),
        Dict(&'a IndexMap<String, PyValue>),
    }
    let mut tasks = vec![Task::Visit(value)];
    let mut done: Vec<T> = Vec::new();
    while let Some(task) = tasks.pop() {
        match task {
            Task::Visit(PyValue::List(items)) => {
                tasks.push(Task::List(items.len()));
                tasks.extend(items.iter().rev().map(Task::Visit));
            }
            Task::Visit(PyValue::Dict(map)) => {
                tasks.push(Task::Dict(map));
                tasks.extend(map.values().rev().map(Task::Visit));
            }
            Task::Visit(scalar) => done.push(leaf(scalar)),
            Task::List(n) => {
                let items = done.split_off(done.len() - n);
                done.push(list(items));
            }
            Task::Dict(map) => {
                let values = done.split_off(done.len() - map.len());
                done.push(dict(map, values));
            }
        }
    }
    // The last task builds `value` itself, so `done` holds exactly one value here.
    done.pop().unwrap_or_else(|| leaf(&PyValue::Null))
}

impl Clone for PyValue {
    fn clone(&self) -> Self {
        rebuild(
            self,
            |scalar| match scalar {
                PyValue::Bool(b) => PyValue::Bool(*b),
                PyValue::Int(i) => PyValue::Int(i.clone()),
                PyValue::Float(x) => PyValue::Float(*x),
                PyValue::Str(s) => PyValue::Str(s.clone()),
                _ => PyValue::Null,
            },
            PyValue::List,
            |map, values| PyValue::Dict(map.keys().cloned().zip(values).collect()),
        )
    }
}

/// Python's `==` on these values: dicts compare as maps (order does not matter), `nan != nan`.
impl PartialEq for PyValue {
    fn eq(&self, other: &Self) -> bool {
        let mut pairs = vec![(self, other)];
        while let Some(pair) = pairs.pop() {
            match pair {
                (PyValue::List(a), PyValue::List(b)) if a.len() == b.len() => {
                    pairs.extend(a.iter().zip(b));
                }
                (PyValue::Dict(a), PyValue::Dict(b)) if a.len() == b.len() => {
                    for (key, value) in a {
                        let Some(other) = b.get(key) else {
                            return false;
                        };
                        pairs.push((value, other));
                    }
                }
                (PyValue::Null, PyValue::Null) => {}
                (PyValue::Bool(a), PyValue::Bool(b)) if a == b => {}
                (PyValue::Int(a), PyValue::Int(b)) if a == b => {}
                (PyValue::Float(a), PyValue::Float(b)) if a == b => {}
                (PyValue::Str(a), PyValue::Str(b)) if a == b => {}
                _ => return false,
            }
        }
        true
    }
}

impl Drop for PyValue {
    fn drop(&mut self) {
        let mut pending = Vec::new();
        take_children(self, &mut pending);
        while let Some(mut value) = pending.pop() {
            // Emptied first, so dropping `value` does not recurse.
            take_children(&mut value, &mut pending);
        }
    }
}

fn take_children(value: &mut PyValue, pending: &mut Vec<PyValue>) {
    match value {
        PyValue::List(items) if items.iter().any(PyValue::is_container) => {
            pending.append(items);
        }
        PyValue::Dict(map) if map.values().any(PyValue::is_container) => {
            pending.extend(std::mem::take(map).into_values());
        }
        _ => {}
    }
}

fn negate(i: PyInt) -> PyInt {
    match i {
        PyInt::Small(0) => PyInt::Small(0),
        PyInt::Small(v) => PyInt::Small(-v),
        PyInt::Big(text) => int_from_str(&format!("-{text}")).unwrap_or(PyInt::Big(text)),
    }
}
