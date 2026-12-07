//! The checks the original makes on Python values, for a caller that holds them (the harness,
//! later the routes): a scope argument, a token argument and a stored `allowed_sources` value.

use super::{SCOPES, UNKNOWN_SCOPE};
use py_value::{PyError, PyValue};

/// `scope not in SCOPES` (a frozenset): the scope, or `ValueError`; a list or dict cannot be
/// hashed (`TypeError`).
pub fn scope(value: &PyValue) -> Result<&str, PyError> {
    match value {
        PyValue::Str(t) if SCOPES.contains(&t.as_str()) => Ok(t),
        PyValue::List(_) | PyValue::Dict(_) => Err(unhashable(value)),
        _ => Err(PyError::new("ValueError", UNKNOWN_SCOPE)),
    }
}

/// `isinstance(token, str)`: the token, or `None`.
pub fn token(value: &PyValue) -> Option<&str> {
    match value {
        PyValue::Str(t) => Some(t),
        _ => None,
    }
}

fn unhashable(value: &PyValue) -> PyError {
    let message = format!("unhashable type: '{}'", value.type_name());
    PyError::new("TypeError", message)
}

/// `set(previous)` of a stored `allowed_sources` value, as `sorted(set(previous) | set(oe))`
/// needs it: the items `for` visits (`TypeError` for a value that is not iterable), each
/// hashable (`TypeError` for a list or dict). An item that is not a str cannot be ordered with
/// the OE source ids: `TypeError` naming the two types in alphabetical order (which pair the
/// original names depends on the order of its set, README).
pub fn source_set(previous: &PyValue) -> Result<Vec<String>, PyError> {
    let items = previous.iter_items()?;
    if let Some(item) = items
        .iter()
        .find(|v| matches!(v, PyValue::List(_) | PyValue::Dict(_)))
    {
        return Err(unhashable(item));
    }
    let mut out = Vec::new();
    for item in &items {
        match item {
            PyValue::Str(t) => out.push(t.clone()),
            other => {
                let mut names = [other.type_name(), "str"];
                names.sort_unstable();
                let [a, b] = names;
                let message = format!("'<' not supported between instances of '{a}' and '{b}'");
                return Err(PyError::new("TypeError", message));
            }
        }
    }
    Ok(out)
}
