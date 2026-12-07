//! The checks `client_db.py` makes on the types of its arguments, for a caller that holds
//! Python values (the harness; a route that parses a request).

use super::{DIRECTIONS, ORDERING, PRESENCE, STATUSES, USERS_INVALID, UserQuery};
use notifications_rs::port::api::py::unhashable;
use py_value::{PyError, PyValue};

/// `users(...)`'s checks on `q`, `status`, `subscriptions`, `token`, `sort` and `direction` in
/// the original's order: `x not in {...}` raises `TypeError` for a list or dict, any other
/// value outside its set (or a `q` that is no str of at most 200 characters) is `ValueError`.
pub fn user_query<'a>(
    limit: i64,
    offset: i64,
    q: &'a PyValue,
    [status, subscriptions, token, sort, direction]: [&'a PyValue; 5],
) -> Result<UserQuery<'a>, PyError> {
    let sorts = ORDERING.map(|(k, _)| k);
    let sets: [(&PyValue, &[&str]); 5] = [
        (status, &STATUSES),
        (subscriptions, &PRESENCE),
        (token, &PRESENCE),
        (sort, &sorts),
        (direction, &DIRECTIONS),
    ];
    let mut texts = Vec::new();
    for (value, allowed) in sets {
        if let Some(e) = unhashable(value) {
            return Err(e);
        }
        match value {
            PyValue::Str(text) if allowed.contains(&text.as_str()) => texts.push(text.as_str()),
            _ => return Err(PyError::new("ValueError", USERS_INVALID)),
        }
    }
    let q = match q {
        PyValue::Str(text) if text.chars().count() <= 200 => text.as_str(),
        _ => return Err(PyError::new("ValueError", USERS_INVALID)),
    };
    Ok(UserQuery {
        limit,
        offset,
        q,
        status: texts[0],
        subscriptions: texts[1],
        token: texts[2],
        sort: texts[3],
        direction: texts[4],
    })
}

/// `authenticate`'s first check: a token that is no str is refused (`None`).
pub fn token(value: &PyValue) -> Option<&str> {
    match value {
        PyValue::Str(text) => Some(text),
        _ => None,
    }
}
