//! Fields of any type with pydantic's presence rules (`missing`, defaults, `X | None`), the
//! remaining strict and literal types, `model_fields_set`, and `model_dump` with
//! `exclude_unset`, `exclude_none` and `include`.

use crate::{ErrorDetail, Errors, Loc, Map, ValidationError};
use py_value::{PyInt, PyValue};

/// What the input gave for a field: nothing, an explicit `None` (only for `X | None`), or a
/// value. `Unset` keeps the field out of `model_fields_set`.
#[derive(Clone, Debug, PartialEq)]
pub enum Given<T> {
    Unset,
    Null,
    Value(T),
}

impl<T> Given<T> {
    /// Whether the field is in `model_fields_set`.
    pub fn is_set(&self) -> bool {
        !matches!(self, Given::Unset)
    }

    /// The value; `None` when unset or `None`.
    pub fn into_option(self) -> Option<T> {
        match self {
            Given::Value(value) => Some(value),
            Given::Unset | Given::Null => None,
        }
    }
}

/// `model_fields_set`: the names of the fields the input gave (or a validator assigned).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FieldsSet(Vec<&'static str>);

impl FieldsSet {
    /// Whether `field` is set.
    pub fn contains(&self, field: &str) -> bool {
        self.0.contains(&field)
    }

    /// Whether no field is set (`not self.model_fields_set`).
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Marks `field` as set.
    pub fn insert(&mut self, field: &'static str) {
        if !self.contains(field) {
            self.0.push(field);
        }
    }

    /// A field with a default: its value, or `default` when unset.
    pub fn or<T>(&mut self, field: &'static str, given: Given<T>, default: T) -> T {
        if given.is_set() {
            self.insert(field);
        }
        given.into_option().unwrap_or(default)
    }

    /// A field `X | None = None`: `None` when unset or `None`.
    pub fn opt<T>(&mut self, field: &'static str, given: Given<T>) -> Option<T> {
        if given.is_set() {
            self.insert(field);
        }
        given.into_option()
    }

    /// A required field (always set).
    pub fn req<T>(&mut self, field: &'static str, value: T) -> T {
        self.insert(field);
        value
    }
}

impl Errors<'_> {
    /// A field that may be absent: `Unset` when it is, `Null` for `None` when `nullable`, else
    /// `f` validates the value at the field's location. `None` when `f` added errors.
    pub fn given<T>(
        &mut self,
        map: &Map,
        field: &str,
        nullable: bool,
        f: impl FnOnce(&mut Errors<'_>, &PyValue) -> Option<T>,
    ) -> Option<Given<T>> {
        match map.get(field) {
            None => Some(Given::Unset),
            Some(PyValue::Null) if nullable => Some(Given::Null),
            Some(value) => f(&mut self.at(field), value).map(Given::Value),
        }
    }

    /// A required field: `missing` when absent, else `f` at the field's location.
    pub fn required<T>(
        &mut self,
        map: &Map,
        field: &str,
        f: impl FnOnce(&mut Errors<'_>, &PyValue) -> Option<T>,
    ) -> Option<T> {
        let Some(value) = map.get(field) else {
            self.push(
                Some(Loc::Key(field.to_string())),
                "missing",
                "Field required",
            );
            return None;
        };
        f(&mut self.at(field), value)
    }

    /// A `StrictBool` value at this location.
    pub fn bool(&mut self, value: &PyValue) -> Option<bool> {
        if let PyValue::Bool(b) = value {
            return Some(*b);
        }
        self.push(None, "bool_type", "Input should be a valid boolean");
        None
    }

    /// A `Literal[...]` of strings at this location: one of `choices`, else `literal_error`
    /// ("Input should be 'a', 'b' or 'c'").
    pub fn literal(&mut self, value: &PyValue, choices: &[&'static str]) -> Option<&'static str> {
        if let PyValue::Str(text) = value
            && let Some(choice) = choices.iter().find(|c| **c == text)
        {
            return Some(choice);
        }
        let shown: Vec<String> = choices
            .iter()
            .map(|c| PyValue::Str(c.to_string()).repr())
            .collect();
        let text = match shown.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
            _ => shown.concat(),
        };
        self.push(None, "literal_error", format!("Input should be {text}"));
        None
    }

    /// A `list[...]` value at this location with `Field(min_length=, max_length=)`: `list_type`,
    /// `too_long` on the input length before any item, the items at their index, then
    /// `too_short` once the items are valid.
    pub fn list_of<T>(
        &mut self,
        value: &PyValue,
        (min, max): (usize, usize),
        mut item: impl FnMut(&mut Errors<'_>, &PyValue) -> Option<T>,
    ) -> Option<Vec<T>> {
        let PyValue::List(items) = value else {
            self.push(None, "list_type", "Input should be a valid list");
            return None;
        };
        let (n, before) = (items.len(), self.count());
        if n > max {
            let msg = format!(
                "List should have at most {} after validation, not {n}",
                crate::plural(max, "item")
            );
            self.push(None, "too_long", msg);
            return None;
        }
        let mut out = Vec::with_capacity(n);
        for (i, value) in items.iter().enumerate() {
            self.loc.push(Loc::Index(i));
            out.extend(item(self, value));
            self.loc.pop();
        }
        if self.count() > before {
            return None;
        }
        if out.len() < min {
            let msg = format!(
                "List should have at least {} after validation, not {}",
                crate::plural(min, "item"),
                out.len()
            );
            self.push(None, "too_short", msg);
            return None;
        }
        Some(out)
    }
}

/// One value of a [`Dump`]: a plain value, a nested model or a list of them.
#[derive(Clone, Debug, PartialEq)]
pub enum DumpValue {
    Value(PyValue),
    Model(Dump),
    List(Vec<DumpValue>),
}

/// A validated model's fields in declaration order with their `model_fields_set` membership:
/// what `model_dump` reads.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Dump(Vec<(&'static str, DumpValue, bool)>);

/// A value a [`Dump`] can hold.
pub trait ToDump {
    fn to_dump(&self) -> DumpValue;
}

impl ToDump for String {
    fn to_dump(&self) -> DumpValue {
        DumpValue::Value(PyValue::Str(self.clone()))
    }
}

impl ToDump for &str {
    fn to_dump(&self) -> DumpValue {
        DumpValue::Value(PyValue::Str(self.to_string()))
    }
}

impl ToDump for bool {
    fn to_dump(&self) -> DumpValue {
        DumpValue::Value(PyValue::Bool(*self))
    }
}

impl ToDump for f64 {
    fn to_dump(&self) -> DumpValue {
        DumpValue::Value(PyValue::Float(*self))
    }
}

impl ToDump for i64 {
    fn to_dump(&self) -> DumpValue {
        DumpValue::Value(PyValue::Int(PyInt::Small(*self)))
    }
}

impl ToDump for PyInt {
    fn to_dump(&self) -> DumpValue {
        DumpValue::Value(PyValue::Int(self.clone()))
    }
}

impl<T: ToDump> ToDump for Option<T> {
    fn to_dump(&self) -> DumpValue {
        self.as_ref()
            .map_or(DumpValue::Value(PyValue::Null), ToDump::to_dump)
    }
}

impl<T: ToDump> ToDump for Vec<T> {
    fn to_dump(&self) -> DumpValue {
        DumpValue::List(self.iter().map(ToDump::to_dump).collect())
    }
}

impl DumpValue {
    fn to_py(&self, unset: bool, none: bool) -> PyValue {
        match self {
            DumpValue::Value(value) => value.clone(),
            DumpValue::Model(dump) => dump.to_py(unset, none, None),
            DumpValue::List(items) => {
                PyValue::List(items.iter().map(|i| i.to_py(unset, none)).collect())
            }
        }
    }

    fn is_none(&self) -> bool {
        matches!(self, DumpValue::Value(PyValue::Null))
    }
}

impl Dump {
    /// Adds a field; `set` tells whether it is in `model_fields_set`.
    pub fn field(mut self, name: &'static str, value: &impl ToDump, set: bool) -> Self {
        self.0.push((name, value.to_dump(), set));
        self
    }

    /// Adds a field whose membership `fields` holds.
    pub fn of(self, fields: &FieldsSet, name: &'static str, value: &impl ToDump) -> Self {
        let set = fields.contains(name);
        self.field(name, value, set)
    }

    fn to_py(&self, unset: bool, none: bool, include: Option<&[&str]>) -> PyValue {
        let kept = self.0.iter().filter(|(name, value, set)| {
            (!unset || *set)
                && !(none && value.is_none())
                && include.is_none_or(|names| names.contains(name))
        });
        PyValue::Dict(
            kept.map(|(name, value, _)| (name.to_string(), value.to_py(unset, none)))
                .collect(),
        )
    }

    /// `model_dump()`.
    pub fn all(&self) -> PyValue {
        self.to_py(false, false, None)
    }

    /// `model_dump(exclude_unset=True)` (nested models too).
    pub fn exclude_unset(&self) -> PyValue {
        self.to_py(true, false, None)
    }

    /// `model_dump(exclude_none=True)` (nested models too).
    pub fn exclude_none(&self) -> PyValue {
        self.to_py(false, true, None)
    }

    /// `model_dump(include={...})` of top-level fields.
    pub fn include(&self, names: &[&str]) -> PyValue {
        self.to_py(false, false, Some(names))
    }
}

/// A pydantic model: validation at a location, and its dump.
pub trait Model: Sized {
    /// The class name: `ValidationError.title` and the `model_type` message.
    const TITLE: &'static str;

    /// Validates `value` with errors at `e`'s location; `None` when it added errors.
    fn validate_in(e: &mut Errors<'_>, value: &PyValue) -> Option<Self>;

    /// The fields in declaration order with their set flags.
    fn dump(&self) -> Dump;

    /// `Model.model_validate(value)`.
    fn model_validate(value: &PyValue) -> Result<Self, ValidationError> {
        Self::validate_at(value, &[]).map_err(|errors| ValidationError {
            title: Self::TITLE,
            errors,
        })
    }

    /// Validation with every error location under `loc` (FastAPI's `["body"]`).
    fn validate_at(value: &PyValue, loc: &[Loc]) -> Result<Self, Vec<ErrorDetail>> {
        let mut errors = Vec::new();
        let model = Self::validate_in(&mut Errors::new(loc, &mut errors), value);
        match model {
            Some(model) if errors.is_empty() => Ok(model),
            _ => Err(errors),
        }
    }

    /// FastAPI's validation of a body parameter: `TypeAdapter(Model).validate_python(value,
    /// from_attributes=True)` with every error under `loc` (`["body"]`).
    fn validate_body(value: &PyValue, loc: &[Loc]) -> Result<Self, Vec<ErrorDetail>> {
        let mut errors = Vec::new();
        let mut e = Errors::new(loc, &mut errors);
        e.from_attributes = true;
        let model = Self::validate_in(&mut e, value);
        match model {
            Some(model) if errors.is_empty() => Ok(model),
            _ => Err(errors),
        }
    }

    /// `model_dump()`.
    fn model_dump(&self) -> PyValue {
        self.dump().all()
    }
}

impl ToDump for Dump {
    /// A nested model (`model.dump()`).
    fn to_dump(&self) -> DumpValue {
        DumpValue::Model(self.clone())
    }
}
