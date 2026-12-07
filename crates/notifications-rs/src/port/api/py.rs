//! The checks `notifications.py` makes on the types of its arguments, for a caller that holds
//! Python values (the harness; a route that parses a request). Each returns the typed argument
//! of [`super::NotificationStore`] or the original's exception.

use super::{Street, check_channel, check_source_id, check_street};
use py_value::{PyError, PyInt, PyValue};

fn value_error(message: &str) -> PyError {
    PyError::new("ValueError", message)
}

/// The `TypeError` of hashing a list or dict (`x in {...}`).
pub fn unhashable(value: &PyValue) -> Option<PyError> {
    matches!(value, PyValue::List(_) | PyValue::Dict(_)).then(|| {
        let message = format!("unhashable type: '{}'", value.type_name());
        PyError::new("TypeError", message)
    })
}

/// `_channel(value)`.
pub fn channel(value: &PyValue) -> Result<&'static str, PyError> {
    if let Some(e) = unhashable(value) {
        return Err(e);
    }
    match value {
        PyValue::Str(text) => check_channel(text),
        _ => Err(value_error("Unknown notification channel")),
    }
}

/// `_streets(values)`: the exact pairs of any iterable, in order (duplicates kept).
pub fn streets(values: &PyValue) -> Result<Vec<Street>, PyError> {
    let mut out = Vec::new();
    for value in values.iter_items()? {
        let PyValue::List(parts) = &value else {
            return Err(value_error("Expected exact settlement/street pairs"));
        };
        let [PyValue::Str(settlement), PyValue::Str(street)] = parts.as_slice() else {
            return Err(value_error(if parts.len() == 2 {
                "Invalid settlement/street pair"
            } else {
                "Expected exact settlement/street pairs"
            }));
        };
        check_street(settlement, street)?;
        out.push((settlement.clone(), street.clone()));
    }
    Ok(out)
}

/// The `source_id` check of `sync_catalog`.
pub fn source_id(value: &PyValue) -> Result<&str, PyError> {
    match value {
        PyValue::Str(text) => check_source_id(text).map(|()| text.as_str()),
        _ => Err(value_error("Invalid source_id")),
    }
}

/// `expected_revision` of `sync_catalog`: `None` or an int. An int beyond i64 is not carried
/// (the original never finds it and returns 0; the harness refuses such a step).
pub fn revision(value: &PyValue) -> Result<Option<i64>, PyError> {
    match value {
        PyValue::Null => Ok(None),
        PyValue::Int(PyInt::Small(i)) => Ok(Some(*i)),
        PyValue::Int(PyInt::Big(_)) => Err(PyError::new("TypeError", "a big int is not carried")),
        _ => Err(value_error("Invalid catalogue revision")),
    }
}

/// An int in `low..=high` (`type(x) is int`, so not a bool), else `ValueError(message)`.
fn bounded(value: &PyValue, low: i64, high: i64, message: &str) -> Result<i64, PyError> {
    match value {
        PyValue::Int(PyInt::Small(i)) if (low..=high).contains(i) => Ok(*i),
        _ => Err(value_error(message)),
    }
}

/// `unread_only`, `limit` and `offset` of `list` (an offset beyond i64 is not carried).
pub fn page(
    unread_only: &PyValue,
    limit: &PyValue,
    offset: &PyValue,
) -> Result<(bool, i64, i64), PyError> {
    const PAGE: &str = "Invalid notification page";
    let PyValue::Bool(unread_only) = unread_only else {
        return Err(value_error(PAGE));
    };
    let limit = bounded(limit, 1, 100, PAGE)?;
    let offset = bounded(offset, 0, i64::MAX, PAGE)?;
    Ok((*unread_only, limit, offset))
}

/// `limit` of `pending_delivery`.
pub fn batch(limit: &PyValue) -> Result<i64, PyError> {
    bounded(limit, 1, 100, "Invalid delivery batch")
}

/// `lease_seconds` of `claim_delivery`.
pub fn lease(lease_seconds: &PyValue) -> Result<i64, PyError> {
    bounded(lease_seconds, 1, 600, "Invalid delivery lease")
}

/// `retry_after` of `delivery_failed`: a finite, non-negative int or float, as the float that
/// `self.clock() + retry_after` adds (an int beyond the float range is `OverflowError`, as
/// `math.isfinite` raises it).
pub fn retry_after(value: &PyValue) -> Result<f64, PyError> {
    const DELAY: &str = "Invalid notification retry delay";
    let x = match value {
        PyValue::Int(PyInt::Small(i)) => *i as f64,
        PyValue::Int(PyInt::Big(text)) => {
            let x: f64 = text.parse().unwrap_or(f64::INFINITY);
            if x.is_infinite() {
                let message = "int too large to convert to float";
                return Err(PyError::new("OverflowError", message));
            }
            x
        }
        PyValue::Float(x) => *x,
        _ => return Err(value_error(DELAY)),
    };
    if !x.is_finite() || x < 0.0 {
        return Err(value_error(DELAY));
    }
    Ok(x)
}

/// `telegram_id` and `blocked` of `set_telegram_blocked`.
pub fn block_report(telegram_id: &PyValue, blocked: &PyValue) -> Result<(i64, bool), PyError> {
    const REPORT: &str = "Invalid Telegram block report";
    let id = bounded(telegram_id, 1, (1 << 52) - 1, REPORT)?;
    match blocked {
        PyValue::Bool(b) => Ok((id, *b)),
        _ => Err(value_error(REPORT)),
    }
}

/// `subscription_id` and `present` of `establish_import_baseline` (an id beyond i64 is not
/// carried).
pub fn baseline(
    subscription_id: &PyValue,
    present: &PyValue,
) -> Result<(i64, Option<bool>), PyError> {
    const BASELINE: &str = "Invalid imported notification baseline";
    let id = bounded(subscription_id, 1, i64::MAX, BASELINE)?;
    match present {
        PyValue::Null => Ok((id, None)),
        PyValue::Bool(b) => Ok((id, Some(*b))),
        _ => Err(value_error(BASELINE)),
    }
}
