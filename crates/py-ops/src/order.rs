//! Python's `<` and `sorted()` on [`PyValue`]s, with CPython's `TypeError` for values `<` cannot
//! compare.
//!
//! Rust's `sort_by` needs a total order: a comparator that answers `Equal` for pairs Python
//! cannot order (`'a'` and `1`) or for NaN is not one, and since Rust 1.81 the sort may panic on
//! it ("user-provided comparison function does not correctly implement a total order"). So
//! [`sorted`] sorts with the total preorder [`sort_order`] and then asks Python's [`py_lt`] of
//! every adjacent pair, as logs-rs's `sort_items` does.

use super::{PyError, PyInt, PyValue, number, py_eq_item};
use std::cmp::Ordering;

/// The group of a value in [`sort_order`]: `<` compares values within a group only.
fn kind(value: &PyValue) -> u8 {
    match value {
        PyValue::Str(_) => 0,
        PyValue::Bool(_) | PyValue::Int(_) | PyValue::Float(_) => 1,
        PyValue::List(_) => 2,
        PyValue::Null | PyValue::Dict(_) => 3,
    }
}

/// `(negative, digits)` of an int, without a sign or leading zeros (zero is `(false, "0")`).
fn int_digits(value: &PyInt) -> (bool, String) {
    let (negative, digits) = match value {
        PyInt::Small(v) => (*v < 0, v.unsigned_abs().to_string()),
        PyInt::Big(text) => match text.strip_prefix('-') {
            Some(rest) => (true, rest.to_string()),
            None => (false, text.trim_start_matches('+').to_string()),
        },
    };
    let digits = digits.trim_start_matches('0');
    match digits.is_empty() {
        true => (false, "0".to_string()),
        false => (negative, digits.to_string()),
    }
}

/// Python's order of two ints of any size.
pub fn cmp_int(a: &PyInt, b: &PyInt) -> Ordering {
    if let (PyInt::Small(x), PyInt::Small(y)) = (a, b) {
        return x.cmp(y);
    }
    let ((na, da), (nb, db)) = (int_digits(a), int_digits(b));
    let magnitude = da.len().cmp(&db.len()).then_with(|| da.cmp(&db));
    match (na, nb) {
        (false, false) => magnitude,
        (true, true) => magnitude.reverse(),
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
    }
}

/// Python's exact comparison of an int and a float (`None` when the float is NaN): no rounding
/// of the int to a float, so `2**53 + 1 > 2.0**53`.
pub fn cmp_int_float(i: &PyInt, x: f64) -> Option<Ordering> {
    if x.is_nan() {
        return None;
    }
    if x.is_infinite() {
        return Some(if x > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    // A finite float's integer part is an integer exactly; `{:.0}` prints all its digits.
    let whole = PyInt::Big(format!("{:.0}", x.trunc()));
    let fraction = x.fract();
    let tie = 0.0_f64.partial_cmp(&fraction).unwrap_or(Ordering::Equal);
    Some(cmp_int(i, &whole).then(tie))
}

/// Python's comparison of two numbers (`bool`, `int` of any size, `float`): `None` when either
/// is NaN or either is not a number.
pub fn cmp_numbers(a: &PyValue, b: &PyValue) -> Option<Ordering> {
    match (number(a)?, number(b)?) {
        (Ok(x), Ok(y)) => Some(cmp_int(x, y)),
        (Ok(x), Err(y)) => cmp_int_float(x, y),
        (Err(x), Ok(y)) => cmp_int_float(y, x).map(Ordering::reverse),
        (Err(x), Err(y)) => x.partial_cmp(&y),
    }
}

/// CPython's `TypeError` for `a <op> b` on values it cannot order.
pub fn not_supported(op: &str, a: &PyValue, b: &PyValue) -> PyError {
    let (x, y) = (a.type_name(), b.type_name());
    PyError::new(
        "TypeError",
        format!("'{op}' not supported between instances of '{x}' and '{y}'"),
    )
}

/// Python's `a < b`: strs by code point, numbers by exact value (`False < 0.5 < 1 < 2**70`,
/// false whenever NaN is involved), lists item by item (the first items that are not `==`
/// decide, else the length). Any other pair is CPython's `TypeError`.
pub fn py_lt(a: &PyValue, b: &PyValue) -> Result<bool, PyError> {
    let (mut a, mut b) = (a, b);
    loop {
        match (a, b) {
            (PyValue::Str(x), PyValue::Str(y)) => return Ok(x < y),
            (PyValue::List(x), PyValue::List(y)) => {
                match x.iter().zip(y).find(|(p, q)| !py_eq_item(p, q)) {
                    Some((p, q)) => {
                        a = p;
                        b = q;
                    }
                    None => return Ok(x.len() < y.len()),
                }
            }
            _ if kind(a) == 1 && kind(b) == 1 => {
                return Ok(cmp_numbers(a, b) == Some(Ordering::Less));
            }
            _ => return Err(not_supported("<", a, b)),
        }
    }
}

fn is_nan(value: &PyValue) -> bool {
    matches!(value, PyValue::Float(x) if x.is_nan())
}

/// A total preorder that agrees with Python's `<` wherever `<` orders two values: groups `<`
/// cannot compare across come in a fixed order (strs, numbers, lists, then `None` and dicts,
/// which are all equal), NaN comes after every other number, lists compare item by item.
/// Safe for `sort_by`, unlike a comparator that answers `Equal` for pairs Python refuses.
pub fn sort_order(a: &PyValue, b: &PyValue) -> Ordering {
    let mut stack = vec![(std::slice::from_ref(a), std::slice::from_ref(b), 0usize)];
    while let Some((x, y, idx)) = stack.pop() {
        if idx >= x.len() || idx >= y.len() {
            let ord = x.len().cmp(&y.len());
            if ord.is_ne() {
                return ord;
            }
            continue;
        }
        stack.push((x, y, idx + 1));
        let (p, q) = (&x[idx], &y[idx]);
        let ord = match (p, q) {
            (PyValue::Str(sx), PyValue::Str(sy)) => sx.cmp(sy),
            (PyValue::List(lx), PyValue::List(ly)) => {
                stack.push((lx.as_slice(), ly.as_slice(), 0));
                continue;
            }
            _ if kind(p) != kind(q) => kind(p).cmp(&kind(q)),
            _ if kind(p) == 1 => cmp_numbers(p, q).unwrap_or_else(|| is_nan(p).cmp(&is_nan(q))),
            _ => Ordering::Equal,
        };
        if ord.is_ne() {
            return ord;
        }
    }
    Ordering::Equal
}

/// `sorted(values)`: stable, and the original's `TypeError` when two values cannot be ordered.
///
/// Every comparison sort compares each pair that ends up adjacent in its result, and
/// [`sort_order`] puts a pair Python cannot order next to each other, so asking `<` of each
/// adjacent pair (`later < earlier`, the operand order of CPython's insertion sort and run
/// counting) raises exactly when Python's sort raises, for the values sets of JSON items hold
/// (str, numbers, `None`). Which pair Python's message names depends on the order it visits the
/// values in (for a set, on string hashing, so on `PYTHONHASHSEED`); with more than two kinds
/// involved it may name another pair than this function. Without NaN the result is Python's;
/// with NaN Python's order depends on its merge steps and is not reproduced.
pub fn sorted(mut values: Vec<PyValue>) -> Result<Vec<PyValue>, PyError> {
    values.sort_by(sort_order);
    for pair in values.windows(2) {
        py_lt(&pair[1], &pair[0])?;
    }
    Ok(values)
}
