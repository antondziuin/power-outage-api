//! What FastAPI 0.135 does with an endpoint's result that is not a `Response`
//! (`get_request_handler`, `fastapi/routing.py:674-717`), with pydantic 2.12 (pydantic-core
//! 2.41):
//!
//! * With a return annotation or `response_model` (`dict[str, Any]` on 71 routes, the sweep and
//!   address data models on 11): `serialize_response(dump_json=True)` validates the result in
//!   Python lax mode against the annotation (`validate_python(..., from_attributes=True)`; a
//!   failure is `ResponseValidationError`, the app's 500) and writes it with `dump_json`
//!   ([`serialize`], [`Type`], [`Model`]). The body is `Response(content=bytes,
//!   media_type="application/json")`.
//! * Without one: `jsonable_encoder`, then `JSONResponse` ([`crate::json`]).
//!
//! Then a status without a body (below 200, 204, 205, 304) empties the body (its
//! `content-length` stays as computed), and the headers of an injected `response: Response`
//! parameter (`Cache-Control`, `Set-Cookie`, ...) are appended ([`endpoint_response`]).
//!
//! `dump_json` is not `json.dumps`: compact UTF-8; strings escaped as serde_json does (`\"`,
//! `\\`, `\b`, `\f`, `\n`, `\r`, `\t`, other C0 controls as `\u00XX`; U+007F and U+2028 as they
//! are); floats in ryu's shortest form (`1e16`, `1e-7`, `0.000025`, `1000000000000000.0`), NaN
//! and the infinities as `null`; ints of any size as their digits. A value of type `Any` is
//! written by inference under pydantic's depth guard: each inferred value (scalars included)
//! is one level and more than [`MAX_ANY_LEVELS`] is `PydanticSerializationError` "Circular
//! reference detected (depth exceeded)", the app's 500. Typed fields, lists and dicts of the
//! model do not count.

use indexmap::IndexMap;
use py_value::{PyInt, PyValue};
use starlette_compat::response::init_headers;
use starlette_compat::{RawHeaders, Response};

use crate::errors::Unhandled;
use crate::json::{RESPONSE, dumps, jsonable_encoder, jsonable_frames};
use crate::query::{lax_bool, lax_py_int};
use crate::router::RouteClass;

/// The levels of inferred (`Any`) values pydantic-core writes before its depth guard.
pub const MAX_ANY_LEVELS: usize = 99;

/// The deepest level the old `public_data_rs::port::api::json::dump` allowed: its top-level
/// dict is level 1, so its values may go [`MAX_ANY_LEVELS`] deep.
pub const MAX_LEVEL: usize = MAX_ANY_LEVELS + 1;

/// A field type of a response model, as far as the app's response models use them.
#[derive(Debug, PartialEq)]
pub enum Type {
    /// `Any`: no validation; written by inference.
    Any,
    /// `str`: a str only.
    Str,
    /// `bool`: a bool, the ints 0 and 1, the floats 0.0 and 1.0, or pydantic's bool words.
    Bool,
    /// `int` (with `Field(ge=...)`): an int, a bool, a whole float within `i64`, or a lax int
    /// text.
    Int { ge: Option<i64> },
    /// `float` (with `Field(ge=...)`): a float, an int (as `float(int)`), a bool, or a float
    /// text (`"inf"`, `"1_000"`).
    Float { ge: Option<f64> },
    /// `Literal["a", "b"]` of strings.
    Literal(&'static [&'static str]),
    /// `X | None`.
    Optional(&'static Type),
    /// `list[X]`.
    List(&'static Type),
    /// `dict[str, X]`.
    Dict(&'static Type),
    /// A `BaseModel` (extra keys ignored, fields in the model's order).
    Model(&'static Model),
}

/// A pydantic model: its fields in `model_fields` order (for several bases, pydantic orders
/// them over the reversed MRO).
#[derive(Debug, PartialEq)]
pub struct Model {
    pub name: &'static str,
    pub fields: &'static [Field],
}

/// One field of a [`Model`].
#[derive(Debug, PartialEq)]
pub struct Field {
    pub name: &'static str,
    pub kind: &'static Type,
    pub default: Default,
}

/// A field's default (pydantic does not validate it; the serializer writes it as the field's
/// type: a float field's int default is written as a float).
#[derive(Debug, PartialEq)]
pub enum Default {
    Required,
    Null,
    /// `Field(default_factory=list)`.
    EmptyList,
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(&'static str),
}

impl Default {
    fn value(&self) -> Option<PyValue> {
        Some(match self {
            Default::Required => return None,
            Default::Null => PyValue::Null,
            Default::EmptyList => PyValue::List(Vec::new()),
            Default::Int(i) => PyValue::Int(PyInt::Small(*i)),
            Default::Float(x) => PyValue::Float(*x),
            Default::Bool(b) => PyValue::Bool(*b),
            Default::Str(s) => PyValue::Str((*s).to_string()),
        })
    }
}

fn invalid(what: &str) -> Unhandled {
    Unhandled::new(
        "ResponseValidationError",
        format!("1 validation error: {what}"),
    )
}

fn too_deep() -> Unhandled {
    Unhandled::new(
        "PydanticSerializationError",
        "Error serializing to JSON: ValueError: Circular reference detected (depth exceeded)",
    )
}

/// `-2**63 <= x < 2**63`.
fn in_i64(x: f64) -> bool {
    (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&x)
}

fn int_ge(value: PyInt, ge: Option<i64>) -> Result<PyValue, Unhandled> {
    let below = match (&value, ge) {
        (_, None) => false,
        (PyInt::Small(i), Some(bound)) => *i < bound,
        (PyInt::Big(text), Some(_)) => text.starts_with('-'),
    };
    if below {
        return Err(invalid("greater_than_equal"));
    }
    Ok(PyValue::Int(value))
}

fn float_ge(x: f64, ge: Option<f64>) -> Result<PyValue, Unhandled> {
    // NaN compares with nothing: it fails the bound.
    if let Some(bound) = ge
        && x.partial_cmp(&bound).is_none_or(std::cmp::Ordering::is_lt)
    {
        return Err(invalid("greater_than_equal"));
    }
    Ok(PyValue::Float(x))
}

/// `TypeAdapter(kind).validate_python(value)` in lax mode: the validated value, with every
/// model as a dict in its field order and every typed scalar in its type.
pub fn validate(kind: &Type, value: &PyValue) -> Result<PyValue, Unhandled> {
    match (kind, value) {
        (Type::Any, value) => Ok(value.clone()),
        (Type::Str, PyValue::Str(text)) => Ok(PyValue::Str(text.clone())),
        (Type::Str, _) => Err(invalid("string_type")),
        (Type::Bool, PyValue::Bool(b)) => Ok(PyValue::Bool(*b)),
        (Type::Bool, PyValue::Int(PyInt::Small(i @ (0 | 1)))) => Ok(PyValue::Bool(*i == 1)),
        (Type::Bool, PyValue::Float(x)) if *x == 0.0 || *x == 1.0 => Ok(PyValue::Bool(*x == 1.0)),
        (Type::Bool, PyValue::Str(text)) => lax_bool(text)
            .map(PyValue::Bool)
            .ok_or_else(|| invalid("bool_parsing")),
        (Type::Bool, _) => Err(invalid("bool_type")),
        (Type::Int { ge }, PyValue::Int(i)) => int_ge(i.clone(), *ge),
        (Type::Int { ge }, PyValue::Bool(b)) => int_ge(PyInt::Small(i64::from(*b)), *ge),
        (Type::Int { ge }, PyValue::Float(x)) if x.fract() == 0.0 && in_i64(*x) => {
            int_ge(PyInt::Small(*x as i64), *ge)
        }
        (Type::Int { ge }, PyValue::Str(text)) => match lax_py_int(text) {
            Ok(i) => int_ge(i, *ge),
            Err(_) => Err(invalid("int_parsing")),
        },
        (Type::Int { .. }, _) => Err(invalid("int_type")),
        (Type::Float { ge }, PyValue::Float(x)) => float_ge(*x, *ge),
        (Type::Float { ge }, PyValue::Int(i)) => match pydantic_compat::int_as_float(i) {
            Some(x) => float_ge(x, *ge),
            None => Err(invalid("float_parsing")),
        },
        (Type::Float { ge }, PyValue::Bool(b)) => float_ge(f64::from(u8::from(*b)), *ge),
        (Type::Float { ge }, PyValue::Str(text)) => match pydantic_compat::str_as_float(text) {
            Some(x) => float_ge(x, *ge),
            None => Err(invalid("float_parsing")),
        },
        (Type::Float { .. }, _) => Err(invalid("float_type")),
        (Type::Literal(choices), PyValue::Str(text)) if choices.contains(&text.as_str()) => {
            Ok(PyValue::Str(text.clone()))
        }
        (Type::Literal(_), _) => Err(invalid("literal_error")),
        (Type::Optional(_), PyValue::Null) => Ok(PyValue::Null),
        (Type::Optional(inner), value) => validate(inner, value),
        (Type::List(inner), PyValue::List(items)) => Ok(PyValue::List(
            items
                .iter()
                .map(|item| validate(inner, item))
                .collect::<Result<_, _>>()?,
        )),
        (Type::List(_), _) => Err(invalid("list_type")),
        (Type::Dict(inner), PyValue::Dict(map)) => {
            let mut out = IndexMap::with_capacity(map.len());
            for (key, item) in map {
                out.insert(key.clone(), validate(inner, item)?);
            }
            Ok(PyValue::Dict(out))
        }
        (Type::Dict(_), _) => Err(invalid("dict_type")),
        (Type::Model(model), PyValue::Dict(map)) => {
            let mut out = IndexMap::with_capacity(model.fields.len());
            for field in model.fields {
                let item = match map.get(field.name) {
                    Some(item) => validate(field.kind, item)?,
                    None => field.default.value().ok_or_else(|| invalid("missing"))?,
                };
                out.insert(field.name.to_string(), item);
            }
            Ok(PyValue::Dict(out))
        }
        (Type::Model(_), _) => Err(invalid("model_attributes_type")),
    }
}

fn push_str(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_float(out: &mut String, x: f64) {
    if x.is_finite() {
        out.push_str(ryu::Buffer::new().format_finite(x));
    } else {
        out.push_str("null");
    }
}

/// An inferred value at `level`; more than `max` is the depth guard's error.
fn infer(out: &mut String, value: &PyValue, level: usize, max: usize) -> Result<(), Unhandled> {
    if level > max {
        return Err(too_deep());
    }
    match value {
        PyValue::Null => out.push_str("null"),
        PyValue::Bool(true) => out.push_str("true"),
        PyValue::Bool(false) => out.push_str("false"),
        PyValue::Int(i) => out.push_str(&i.to_string()),
        PyValue::Float(x) => push_float(out, *x),
        PyValue::Str(s) => push_str(out, s),
        PyValue::List(items) => {
            out.push('[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                infer(out, item, level + 1, max)?;
            }
            out.push(']');
        }
        PyValue::Dict(map) => {
            out.push('{');
            for (at, (key, item)) in map.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                push_str(out, key);
                out.push(':');
                infer(out, item, level + 1, max)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// A validated value of `kind`.
fn write(out: &mut String, kind: &Type, value: &PyValue) -> Result<(), Unhandled> {
    match (kind, value) {
        (Type::Any, value) => infer(out, value, 1, MAX_ANY_LEVELS),
        (_, PyValue::Null) => {
            out.push_str("null");
            Ok(())
        }
        (Type::Float { .. }, PyValue::Int(i)) => {
            // Only an int default reaches a float field (validation turns every input into a
            // float); pydantic's float serializer writes it as `float(int)`.
            match pydantic_compat::int_as_float(i) {
                Some(x) => push_float(out, x),
                None => out.push_str(&i.to_string()),
            }
            Ok(())
        }
        (Type::Optional(inner), value) => write(out, inner, value),
        (Type::List(inner), PyValue::List(items)) => {
            out.push('[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                write(out, inner, item)?;
            }
            out.push(']');
            Ok(())
        }
        (Type::Dict(inner), PyValue::Dict(map)) => {
            out.push('{');
            for (at, (key, item)) in map.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                push_str(out, key);
                out.push(':');
                write(out, inner, item)?;
            }
            out.push('}');
            Ok(())
        }
        (Type::Model(model), PyValue::Dict(map)) => {
            out.push('{');
            for (at, field) in model.fields.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                push_str(out, field.name);
                out.push(':');
                write(
                    out,
                    field.kind,
                    map.get(field.name).unwrap_or(&PyValue::Null),
                )?;
            }
            out.push('}');
            Ok(())
        }
        // Scalars of their own type (validation made them so).
        (_, scalar) => infer(out, scalar, 1, 1),
    }
}

/// `serialize_response(field=<kind>, dump_json=True)`: validation, then `dump_json`.
pub fn serialize(kind: &Type, value: &PyValue) -> Result<Vec<u8>, Unhandled> {
    let validated = validate(kind, value)?;
    let mut out = String::new();
    write(&mut out, kind, &validated)?;
    Ok(out.into_bytes())
}

/// The body of a route annotated `-> dict[str, Any]`, written without validation (the value is
/// known to be a dict): the top-level value is level 1, `None` past [`MAX_LEVEL`]. This is the
/// function `public_data_rs::port::api::json::dump` was before it moved here.
pub fn dump(value: &PyValue) -> Option<Vec<u8>> {
    let mut out = String::new();
    infer(&mut out, value, 1, MAX_LEVEL).ok()?;
    Some(out.into_bytes())
}

/// `dict[str, Any]`, the return annotation of most routes.
pub static DICT_ANY: Type = Type::Dict(&Type::Any);

/// How a route turns its result into a body.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ResponseModel {
    /// No return annotation: `jsonable_encoder`, then `JSONResponse`.
    None,
    /// A return annotation or `response_model`: validation, then `dump_json`.
    Model(&'static Type),
}

/// The tail of FastAPI's request handler for a result that is not a `Response`: the body as
/// `model` gives it, `status` (the route's `status_code`, else the injected response's, else
/// 200), the body dropped for a status without one, then `injected` (the headers the endpoint
/// set on its `response: Response` parameter) appended. `class` decides `jsonable_encoder`'s
/// recursion budget. An `Err` is the exception the original raises (its 500).
pub fn endpoint_response(
    model: ResponseModel,
    class: RouteClass,
    status: u16,
    content: &PyValue,
    injected: &RawHeaders,
) -> Result<Response, Unhandled> {
    let body = match model {
        ResponseModel::Model(kind) => serialize(kind, content)?,
        ResponseModel::None => {
            let encoded = jsonable_encoder(content, jsonable_frames(class))?;
            // jsonable_encoder's budget is far below the encoder's, so render cannot recurse
            // too deep here.
            dumps(&encoded, &RESPONSE, usize::MAX)?.into_bytes()
        }
    };
    let mut headers = init_headers(status, &[], Some(body.len()), Some("application/json"))?;
    for (name, value) in injected.fields() {
        headers.push_raw(name.clone(), value.clone());
    }
    let body = if status < 200 || matches!(status, 204 | 205 | 304) {
        Vec::new()
    } else {
        body
    };
    Ok(Response {
        status,
        headers,
        body,
    })
}
