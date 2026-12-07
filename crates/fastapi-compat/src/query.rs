//! Query and path parameters as FastAPI 0.135.2 reads and validates them.
//!
//! * The query string: `urllib.parse.parse_qsl(keep_blank_values=True)` as Starlette's
//!   `QueryParams` runs it, and `QueryParams.get` (the last value of a repeated name, ADR-016).
//! * pydantic-core 2.41's lax `str` to `int` (`pydantic_compat::str_as_int`: the text as jiter
//!   reads an int, `int_parsing_size` only when it starts with `-?[1-9][0-9]*` longer than 4300
//!   characters; else once more after `clean_int_str`) and `str` to `bool` (`str_as_bool`, no
//!   whitespace stripped).
//! * `request_params_to_args` (`fastapi/dependencies/utils.py:784-886`) for scalar parameters:
//!   each in declaration order, the last value of its name, `missing` when a required one is
//!   absent, the default otherwise; a bound check after the type; errors at `[<in>, <name>]`.
//! * A single query parameter that is a pydantic model (`Annotated[OutageQuery, Query()]`):
//!   its fields take the last value of their names; every other name of the query is an input
//!   key too (one value as a string, several as a list), so `extra="forbid"` reports each at
//!   `["query", <name>]` after the field errors, in first-occurrence order.
//!
//! Moved here from public-data-rs (`parse_qsl`, `last`, `lax_int`) and admin-data-rs
//! (`Params`, `Absent`, `lax_bool`), which re-export them.

use py_text::PyInt;
use pydantic_compat::{ErrorDetail, IntTextError, Loc, int_as_i128, str_as_int};
use starlette_compat::uvicorn::unquote_to_bytes;

/// `urllib.parse.unquote(text)` (UTF-8, `errors="replace"`) of an ASCII text.
fn unquote(text: &str) -> String {
    if !text.contains('%') {
        return text.to_string();
    }
    String::from_utf8_lossy(&unquote_to_bytes(text.as_bytes())).into_owned()
}

/// `parse_qsl(qs, keep_blank_values=True, max_num_fields=max)` of an ASCII query string (uvicorn
/// answers a target with a byte above 0x7F itself, so Starlette's latin-1 and the cache's UTF-8
/// decoding agree). `None` where it raises `ValueError` ("Max number of fields exceeded": every
/// `&` counts, also between empty fields).
pub fn parse_qsl(qs: &str, max_num_fields: Option<usize>) -> Option<Vec<(String, String)>> {
    if qs.is_empty() {
        return Some(Vec::new());
    }
    if max_num_fields.is_some_and(|max| max < 1 + qs.matches('&').count()) {
        return None;
    }
    let pairs = qs
        .split('&')
        .filter(|field| !field.is_empty())
        .map(|field| {
            let (name, value) = field.split_once('=').unwrap_or((field, ""));
            (
                unquote(&name.replace('+', " ")),
                unquote(&value.replace('+', " ")),
            )
        })
        .collect();
    Some(pairs)
}

/// `QueryParams(query).get(name)`: the last value of the name.
pub fn last<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// Why pydantic refuses a text as an `int`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntError {
    /// `int_parsing`
    Parsing,
    /// `int_parsing_size`: the text starts with `-?[1-9][0-9]*` longer than 4300 characters.
    Size,
}

/// pydantic-core's lax `str` to `int` ([`pydantic_compat::str_as_int`]) with this module's
/// error type.
fn py_int(text: &str) -> Result<PyInt, IntError> {
    str_as_int(text).map_err(|error| match error {
        IntTextError::Parsing => IntError::Parsing,
        IntTextError::Size => IntError::Size,
    })
}

/// pydantic-core's lax `str` to `int` (`str_as_int`, version 2.41), the value clamped to `i64`
/// (the bounds `ge`/`le` compare the same then). See [`pydantic_compat::str_as_int`]: the text
/// as jiter reads an int, else once more after `clean_int_str` (Rust's `trim`, one sign, a
/// fraction of zeros, leading zeros and underscores, single `_` between digits).
pub fn lax_int(text: &str) -> Result<i64, IntError> {
    lax_int_wide(text).map(|value| value.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64)
}

/// [`lax_int`] clamped to `i128` instead of `i64`: a bound of `i64::MAX` itself
/// (`le=MAX_SQL_INT`) then compares as pydantic compares the exact value.
pub fn lax_int_wide(text: &str) -> Result<i128, IntError> {
    py_int(text).map(|int| int_as_i128(&int))
}

/// [`lax_int`] as the exact Python int (an unbounded path or query int, e.g. 6-kd-yasno-070's
/// `99999999999999999999999`): `Small` within `i64`, else `Big` with its decimal text.
pub fn lax_py_int(text: &str) -> Result<PyInt, IntError> {
    py_int(text)
}

/// pydantic-core's `str_as_bool`: the text as it is (no whitespace stripped), ASCII case
/// ignored.
pub fn lax_bool(text: &str) -> Option<bool> {
    let any = |words: &[&str]| words.iter().any(|word| text.eq_ignore_ascii_case(word));
    if text == "0" || any(&["f", "n", "no", "off", "false"]) {
        Some(false)
    } else if text == "1" || any(&["t", "y", "on", "yes", "true"]) {
        Some(true)
    } else {
        None
    }
}

/// One error of FastAPI's validation of a query parameter, as `invalid_request` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Invalid {
    /// pydantic's error type.
    pub kind: &'static str,
    /// The query parameter (`loc` is `["query", name]`).
    pub name: &'static str,
}

impl Invalid {
    /// The same error with its location and pydantic's message for a parameter validated by
    /// [`Params`] (`ge`/`le` bounds are not known here: [`message`] of the kind alone).
    pub fn detail(&self) -> ErrorDetail {
        ErrorDetail {
            kind: self.kind,
            loc: vec![Loc::Key("query".into()), Loc::Key(self.name.into())],
            msg: message(self.kind),
        }
    }
}

/// What a parameter is when the query does not give it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Absent {
    /// `Query(...)`: a `missing` error.
    Required,
    /// `Query(None)`.
    None,
    /// `Query(<value>)`.
    Default(i64),
}

/// The query of one request and the errors found so far, for the routes whose parameters are
/// ints with `ge`/`le` and bools (admin-data-rs).
#[derive(Debug)]
pub struct Params<'a> {
    pairs: &'a [(String, String)],
    pub errors: Vec<Invalid>,
}

impl<'a> Params<'a> {
    pub fn new(pairs: &'a [(String, String)]) -> Params<'a> {
        Params {
            pairs,
            errors: Vec::new(),
        }
    }

    /// `QueryParams.get(name)`.
    pub fn text(&self, name: &str) -> Option<&'a str> {
        last(self.pairs, name)
    }

    fn invalid(&mut self, kind: &'static str, name: &'static str) {
        self.errors.push(Invalid { kind, name });
    }

    /// An `int` parameter with `ge` and `le`. `None` when it is absent without a default, or
    /// invalid (then an error is recorded).
    pub fn int(&mut self, name: &'static str, absent: Absent, ge: i64, le: i64) -> Option<i64> {
        let Some(text) = self.text(name) else {
            return match absent {
                Absent::Required => {
                    self.invalid("missing", name);
                    None
                }
                Absent::None => None,
                Absent::Default(value) => Some(value),
            };
        };
        match lax_int_wide(text) {
            Err(IntError::Parsing) => self.invalid("int_parsing", name),
            Err(IntError::Size) => self.invalid("int_parsing_size", name),
            Ok(value) if value < i128::from(ge) => self.invalid("greater_than_equal", name),
            Ok(value) if value > i128::from(le) => self.invalid("less_than_equal", name),
            // INFALLIBLE: the value lies between two i64 bounds.
            Ok(value) => return i64::try_from(value).ok(),
        }
        None
    }

    /// A `bool` parameter with a default.
    pub fn bool(&mut self, name: &'static str, default: bool) -> bool {
        match self.text(name) {
            None => default,
            Some(text) => lax_bool(text).unwrap_or_else(|| {
                self.invalid("bool_parsing", name);
                default
            }),
        }
    }
}

// ---------- FastAPI's parameter validation, general form ----------

/// pydantic's message of an error type whose message has no value in it.
pub fn message(kind: &str) -> String {
    match kind {
        "missing" => "Field required",
        "int_parsing" => "Input should be a valid integer, unable to parse string as an integer",
        "int_parsing_size" => "Unable to parse input string as an integer, exceeded maximum size",
        "bool_parsing" => "Input should be a valid boolean, unable to interpret input",
        "extra_forbidden" => "Extra inputs are not permitted",
        _ => "",
    }
    .to_string()
}

/// The `gt`/`ge`/`lt`/`le` of an `int` parameter (`Query(..., ge=1, le=MAX_SQL_INT)`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Bounds {
    pub gt: Option<i64>,
    pub ge: Option<i64>,
    pub lt: Option<i64>,
    pub le: Option<i64>,
}

/// The type of a parameter, with pydantic's constraints. Every value arrives as a `str`, so
/// `str` and `StrictStr` are the same here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `int` (or `int | None`) with its bounds; any size (big ints stay exact).
    Int(Bounds),
    /// `bool`.
    Bool,
    /// `str` with `min_length` and `max_length` in code points.
    Str {
        min: Option<usize>,
        max: Option<usize>,
    },
    /// `Literal[...]` of strings.
    Literal(&'static [&'static str]),
}

/// A validated parameter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Int(PyInt),
    Bool(bool),
    Str(String),
    /// An absent parameter whose default is `None`.
    None,
}

/// The default of a parameter: `Required` (`Query(...)`, or no default on a path parameter),
/// or the value an absent parameter gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Default {
    Required,
    None,
    Int(i64),
    Bool(bool),
    Str(&'static str),
}

impl Default {
    fn value(self) -> Option<Value> {
        match self {
            Default::Required => None,
            Default::None => Some(Value::None),
            Default::Int(value) => Some(Value::Int(PyInt::Small(value))),
            Default::Bool(value) => Some(Value::Bool(value)),
            Default::Str(value) => Some(Value::Str(value.to_string())),
        }
    }
}

/// One parameter of a route, in declaration order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Field {
    pub name: &'static str,
    pub kind: Kind,
    pub default: Default,
}

/// An error type and pydantic's message, before its location is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub kind: &'static str,
    pub msg: String,
}

impl Failure {
    fn new(kind: &'static str) -> Failure {
        Failure {
            kind,
            msg: message(kind),
        }
    }

    fn with(kind: &'static str, msg: String) -> Failure {
        Failure { kind, msg }
    }

    /// The error at `loc`.
    pub fn at(self, loc: Vec<Loc>) -> ErrorDetail {
        ErrorDetail {
            kind: self.kind,
            loc,
            msg: self.msg,
        }
    }
}

fn characters(count: usize) -> &'static str {
    if count == 1 {
        "character"
    } else {
        "characters"
    }
}

/// `'a', 'b' or 'c'`: pydantic's `expected` of a `literal_error`.
fn expected(choices: &[&str]) -> String {
    let shown: Vec<String> = choices.iter().map(|c| py_text::repr(c)).collect();
    match shown.split_last() {
        None => String::new(),
        Some((only, [])) => only.clone(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
    }
}

/// The exact value as `i128`: a big int (more digits than `i64` holds) lies beyond every `i64`
/// bound, so its sign alone places it.
fn wide(value: &PyInt) -> i128 {
    match value {
        PyInt::Small(value) => i128::from(*value),
        PyInt::Big(text) if text.starts_with('-') => i128::MIN,
        PyInt::Big(_) => i128::MAX,
    }
}

fn bound(value: &PyInt, bounds: Bounds) -> Result<(), Failure> {
    let value = wide(value);
    let fail = |kind, word: &str, limit: i64| {
        Err(Failure::with(
            kind,
            format!("Input should be {word} {limit}"),
        ))
    };
    let beyond = |limit: Option<i64>, past: fn(i128, i128) -> bool| {
        limit.filter(|limit| past(value, i128::from(*limit)))
    };
    if let Some(gt) = beyond(bounds.gt, |v, l| v <= l) {
        return fail("greater_than", "greater than", gt);
    }
    if let Some(ge) = beyond(bounds.ge, |v, l| v < l) {
        return fail("greater_than_equal", "greater than or equal to", ge);
    }
    if let Some(lt) = beyond(bounds.lt, |v, l| v >= l) {
        return fail("less_than", "less than", lt);
    }
    if let Some(le) = beyond(bounds.le, |v, l| v > l) {
        return fail("less_than_equal", "less than or equal to", le);
    }
    Ok(())
}

/// pydantic's validation of one `str` input against a parameter's type.
pub fn validate(kind: Kind, text: &str) -> Result<Value, Failure> {
    match kind {
        Kind::Int(bounds) => {
            let value = lax_py_int(text).map_err(|error| match error {
                IntError::Parsing => Failure::new("int_parsing"),
                IntError::Size => Failure::new("int_parsing_size"),
            })?;
            bound(&value, bounds)?;
            Ok(Value::Int(value))
        }
        Kind::Bool => lax_bool(text)
            .map(Value::Bool)
            .ok_or_else(|| Failure::new("bool_parsing")),
        Kind::Str { min, max } => {
            let count = text.chars().count();
            if let Some(min) = min.filter(|min| count < *min) {
                let msg = format!("String should have at least {min} {}", characters(min));
                return Err(Failure::with("string_too_short", msg));
            }
            if let Some(max) = max.filter(|max| count > *max) {
                let msg = format!("String should have at most {max} {}", characters(max));
                return Err(Failure::with("string_too_long", msg));
            }
            Ok(Value::Str(text.to_string()))
        }
        Kind::Literal(choices) => match choices.iter().find(|choice| **choice == text) {
            Some(choice) => Ok(Value::Str((*choice).to_string())),
            None => Err(Failure::with(
                "literal_error",
                format!("Input should be {}", expected(choices)),
            )),
        },
    }
}

fn loc(place: &str, name: &str) -> Vec<Loc> {
    vec![Loc::Key(place.to_string()), Loc::Key(name.to_string())]
}

/// `request_params_to_args` for scalar parameters: `place` is `"query"` or `"path"`, `pairs`
/// the query pairs or the path parameters. Each field in order takes the last value of its
/// name; the values of the fields that passed, `None` where an error was added to `errors`.
pub fn extract(
    place: &str,
    pairs: &[(impl AsRef<str>, impl AsRef<str>)],
    fields: &[Field],
    errors: &mut Vec<ErrorDetail>,
) -> Vec<Option<Value>> {
    fields
        .iter()
        .map(|field| {
            let given = pairs
                .iter()
                .rev()
                .find(|(key, _)| key.as_ref() == field.name)
                .map(|(_, value)| value.as_ref());
            let result = match given {
                Some(text) => validate(field.kind, text),
                None => field.default.value().ok_or_else(|| Failure::new("missing")),
            };
            result
                .map_err(|failure| errors.push(failure.at(loc(place, field.name))))
                .ok()
        })
        .collect()
}

/// `request_params_to_args` for a single query parameter that is a pydantic model with
/// `extra="forbid"`: the field values (as [`extract`] gives them), then `extra_forbidden` at
/// `["query", <name>]` for every other name, in first-occurrence order.
pub fn extract_model(
    pairs: &[(String, String)],
    fields: &[Field],
    errors: &mut Vec<ErrorDetail>,
) -> Vec<Option<Value>> {
    let values = extract("query", pairs, fields, errors);
    let mut seen: Vec<&str> = Vec::new();
    for (name, _) in pairs {
        if !fields.iter().any(|field| field.name == name) && !seen.contains(&name.as_str()) {
            seen.push(name);
            errors.push(Failure::new("extra_forbidden").at(loc("query", name)));
        }
    }
    values
}
