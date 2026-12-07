//! pydantic 2.12 (pydantic-core 2.41) model validation, as `Model.model_validate(value)` runs
//! it in Python mode on values decoded from JSON (FastAPI request bodies), for models with
//! `ConfigDict(extra="forbid")`.
//!
//! A model validator walks its fields in declaration order with [`Errors`]: a missing required
//! field is `missing`; a `StrictStr`/`StrictBool` takes only `str`/`bool`; string limits count
//! code points and are checked min, max, then pattern (one error per field); a list is
//! `list_type` unless it is a list, `too_long` on the input length before any item is checked,
//! then every item at its index, then `too_short` once the items are valid. After the fields,
//! every unknown key is `extra_forbidden` in input order. A `mode="after"` validator runs only
//! when nothing failed; its `ValueError` is `value_error` with "Value error, " before the
//! message, at the model's own location. A value that is not a dict is `model_type`.
//!
//! [`ValidationError`] holds the model's title and the errors (`type`, `loc`, `msg`) in that
//! order, as `exc.title` and `exc.errors()` give them.

use indexmap::IndexMap;
use py_value::{PyError, PyInt, PyValue};

mod fields;
mod number;

pub use fields::{Dump, DumpValue, FieldsSet, Given, Model, ToDump};
pub use number::{
    FloatBounds, IntBounds, IntTextError, int_as_float, int_as_i128, str_as_float, str_as_int,
};

/// A JSON object as a model's input.
pub type Map = IndexMap<String, PyValue>;

/// One part of an error location: a field name or a list index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Loc {
    Key(String),
    Index(usize),
}

/// One entry of `ValidationError.errors()`: its `type`, `loc` and `msg`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorDetail {
    pub kind: &'static str,
    pub loc: Vec<Loc>,
    pub msg: String,
}

/// `pydantic.ValidationError`: the model's title and its errors in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationError {
    pub title: &'static str,
    pub errors: Vec<ErrorDetail>,
}

impl ValidationError {
    /// `[{"type", "loc", "msg"}]` of `exc.errors()`.
    pub fn to_py(&self) -> PyValue {
        let loc = |l: &Loc| match l {
            Loc::Key(k) => PyValue::Str(k.clone()),
            Loc::Index(i) => PyValue::Int(PyInt::Small(i64::try_from(*i).unwrap_or(i64::MAX))),
        };
        let item = |e: &ErrorDetail| {
            PyValue::Dict(IndexMap::from([
                ("type".to_string(), PyValue::Str(e.kind.to_string())),
                (
                    "loc".to_string(),
                    PyValue::List(e.loc.iter().map(loc).collect()),
                ),
                ("msg".to_string(), PyValue::Str(e.msg.clone())),
            ]))
        };
        PyValue::List(self.errors.iter().map(item).collect())
    }

    /// `ValidationError("<title>: <errors>")`, the errors as
    /// `json.dumps(..., ensure_ascii=False, separators=(",", ":"), sort_keys=True)`: the form
    /// the unit crates' harnesses record.
    pub fn to_error(&self) -> PyError {
        let text = py_json::canonical(&self.to_py().to_py_json());
        PyError::new("ValidationError", format!("{}: {text}", self.title))
    }
}

/// A `pattern=`: its text (as messages show it) and how pydantic-core's Rust regex matches it.
pub type Pattern = (&'static str, fn(&str) -> bool);

/// The limits of a constrained `StrictStr` field (`Field(min_length=, max_length=,
/// pattern=)`); `pattern` is the pattern text and how pydantic-core's Rust regex matches it.
#[derive(Clone, Copy)]
pub struct Text {
    pub min: usize,
    pub max: usize,
    pub pattern: Option<Pattern>,
}

impl Text {
    /// No limits (a plain `StrictStr`).
    pub const ANY: Text = Text::len(0, usize::MAX);

    /// Length limits only.
    pub const fn len(min: usize, max: usize) -> Self {
        Text {
            min,
            max,
            pattern: None,
        }
    }

    /// Length limits and a pattern.
    pub const fn matching(min: usize, max: usize, pattern: Pattern) -> Self {
        Text {
            min,
            max,
            pattern: Some(pattern),
        }
    }
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

/// The errors of one validation, at locations under `loc`.
pub struct Errors<'a> {
    pub loc: Vec<Loc>,
    pub out: &'a mut Vec<ErrorDetail>,
    /// `validate_python(value, from_attributes=True)`, as FastAPI validates a body: a value
    /// that is not a dict is `model_attributes_type` instead of `model_type`, nested models too.
    pub from_attributes: bool,
}

impl<'a> Errors<'a> {
    /// Errors at `loc` (empty for the top-level model).
    pub fn new(loc: &[Loc], out: &'a mut Vec<ErrorDetail>) -> Self {
        Errors {
            loc: loc.to_vec(),
            out,
            from_attributes: false,
        }
    }

    /// One error at `loc` plus `at`.
    pub fn push(&mut self, at: Option<Loc>, kind: &'static str, msg: impl Into<String>) {
        let loc = self.loc.iter().cloned().chain(at).collect();
        self.out.push(ErrorDetail {
            kind,
            loc,
            msg: msg.into(),
        });
    }

    /// How many errors there are so far (to tell whether a model's fields failed).
    pub fn count(&self) -> usize {
        self.out.len()
    }

    /// The model's input dict, or `model_type` for any other value (`model_attributes_type`
    /// with `from_attributes`).
    pub fn model<'v>(&mut self, value: &'v PyValue, class: &str) -> Option<&'v Map> {
        if let PyValue::Dict(map) = value {
            return Some(map);
        }
        if self.from_attributes {
            let msg = "Input should be a valid dictionary or object to extract fields from";
            self.push(None, "model_attributes_type", msg);
            return None;
        }
        let msg = format!("Input should be a valid dictionary or instance of {class}");
        self.push(None, "model_type", msg);
        None
    }

    /// The field's value, its default when missing, or `missing` (`None` default: required).
    fn field<'v, T>(
        &mut self,
        map: &'v Map,
        field: &str,
        default: Option<T>,
    ) -> Result<&'v PyValue, Option<T>> {
        match (map.get(field), default) {
            (Some(value), _) => Ok(value),
            (None, Some(default)) => Err(Some(default)),
            (None, None) => {
                self.push(
                    Some(Loc::Key(field.to_string())),
                    "missing",
                    "Field required",
                );
                Err(None)
            }
        }
    }

    /// A `StrictStr` field.
    pub fn strict_str(
        &mut self,
        map: &Map,
        field: &str,
        default: Option<&str>,
        limits: Text,
    ) -> Option<String> {
        let value = match self.field(map, field, default) {
            Ok(value) => value,
            Err(default) => return default.map(str::to_string),
        };
        self.at(field).text(value, limits)
    }

    /// A `StrictStr` value at this location (a field, or a list item).
    pub fn text(&mut self, value: &PyValue, limits: Text) -> Option<String> {
        let PyValue::Str(s) = value else {
            self.push(None, "string_type", "Input should be a valid string");
            return None;
        };
        let n = s.chars().count();
        if n < limits.min {
            let msg = format!(
                "String should have at least {}",
                plural(limits.min, "character")
            );
            self.push(None, "string_too_short", msg);
        } else if n > limits.max {
            let msg = format!(
                "String should have at most {}",
                plural(limits.max, "character")
            );
            self.push(None, "string_too_long", msg);
        } else if let Some((pattern, _)) = limits.pattern.filter(|(_, matches)| !matches(s)) {
            self.push(
                None,
                "string_pattern_mismatch",
                format!("String should match pattern '{pattern}'"),
            );
        } else {
            return Some(s.clone());
        }
        None
    }

    /// A `StrictBool` field.
    pub fn strict_bool(&mut self, map: &Map, field: &str, default: Option<bool>) -> Option<bool> {
        match self.field(map, field, default) {
            Err(default) => default,
            Ok(PyValue::Bool(b)) => Some(*b),
            Ok(_) => {
                let at = Some(Loc::Key(field.to_string()));
                self.push(at, "bool_type", "Input should be a valid boolean");
                None
            }
        }
    }

    /// A required `list[...]` field with `Field(min_length=, max_length=)`; `item` validates
    /// one item at its index.
    pub fn list<T>(
        &mut self,
        map: &Map,
        field: &str,
        (min, max): (usize, usize),
        mut item: impl FnMut(&mut Errors<'_>, &PyValue) -> Option<T>,
    ) -> Option<Vec<T>> {
        let value = self.field(map, field, None::<()>).ok()?;
        let mut inner = self.at(field);
        let PyValue::List(items) = value else {
            inner.push(None, "list_type", "Input should be a valid list");
            return None;
        };
        let (n, before) = (items.len(), inner.count());
        if n > max {
            let msg = format!(
                "List should have at most {} after validation, not {n}",
                plural(max, "item")
            );
            inner.push(None, "too_long", msg);
            return None;
        }
        let mut out = Vec::with_capacity(n);
        for (i, value) in items.iter().enumerate() {
            inner.loc.push(Loc::Index(i));
            out.extend(item(&mut inner, value));
            inner.loc.pop();
        }
        if inner.count() > before {
            return None;
        }
        if out.len() < min {
            let msg = format!(
                "List should have at least {} after validation, not {}",
                plural(min, "item"),
                out.len()
            );
            inner.push(None, "too_short", msg);
            return None;
        }
        Some(out)
    }

    /// `extra="forbid"`: every key that is not one of `fields`, in input order.
    pub fn extras(&mut self, map: &Map, fields: &[&str]) {
        for key in map.keys().filter(|k| !fields.contains(&k.as_str())) {
            self.push(
                Some(Loc::Key(key.clone())),
                "extra_forbidden",
                "Extra inputs are not permitted",
            );
        }
    }

    /// A `ValueError(message)` raised by a model validator.
    pub fn value_error(&mut self, message: &str) {
        self.push(None, "value_error", format!("Value error, {message}"));
    }

    /// The errors of a field or item one level down.
    pub fn at(&mut self, field: &str) -> Errors<'_> {
        let mut loc = self.loc.clone();
        loc.push(Loc::Key(field.to_string()));
        Errors {
            loc,
            out: self.out,
            from_attributes: self.from_attributes,
        }
    }
}
