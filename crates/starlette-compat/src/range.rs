//! `FileResponse._parse_range_header` and `_parse_ranges` (`starlette/responses.py:454-523`).
//!
//! The value is the first `Range` field of the request, decoded as latin-1. `strip` is
//! CPython's `str.strip` (Unicode whitespace: `\x1c`-`\x1f`, `\x85`, `\xa0` too) and the
//! numbers are CPython `int()` (`+5`, ` 5`, `1_0`, any length). A part that does not parse is
//! skipped, not an error.

use py_text::{PyInt, parse_int, strip};

use crate::headers::from_latin1;

/// Maximum merged byte ranges accepted in one `Range` request (`S-05` amplification bound).
pub const MAX_RANGES: usize = 32;

/// Maximum comma-separated parts scanned in a `Range` header before ignoring `Range` (`S-05`).
pub const MAX_RANGE_PARTS: usize = 64;

/// Why Starlette refused the `Range` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RangeError {
    /// `MalformedRangeHeader(content)`: a 400 `PlainTextResponse` with this text.
    Malformed(&'static str),
    /// `RangeNotSatisfiable(max_size)`: a 416 with `content-range: bytes */<size>`.
    NotSatisfiable(u64),
    /// More range parts or merged ranges than the amplification cap allows; callers ignore
    /// `Range` and serve the full 200 response (RFC 9110 section 14.2).
    TooManyRanges,
}

pub const MALFORMED: &str = "Malformed range header.";
pub const ONLY_BYTES: &str = "Only support bytes range";
pub const NO_RANGE: &str = "Range header: range must be requested";
pub const START_AFTER_END: &str = "Range header: start must be less than end";

/// A Python `int` as `i128`, clamped to the `i64` range. Every comparison Starlette makes is
/// with a file size or with another such value plus at most one, so it gives Python's answer.
fn int_value(value: &PyInt) -> i128 {
    i128::from(value.saturating_i64())
}

fn parse_range_part(part: &str, size: i128) -> Option<(i128, i128)> {
    let part = strip(part);
    if part.is_empty() || part == "-" {
        return None;
    }
    let (start_str, end_str) = part.split_once('-')?;
    let start_str = strip(start_str);
    let end_str = strip(end_str);
    // start = int(start_str) if start_str else file_size - int(end_str)
    let start = if start_str.is_empty() {
        size - int_value(&parse_int(end_str).ok()?)
    } else {
        int_value(&parse_int(start_str).ok()?)
    };
    // end = int(end_str) + 1 if start_str and end_str and int(end_str) < file_size else file_size
    let end = if !start_str.is_empty() && !end_str.is_empty() {
        let value = int_value(&parse_int(end_str).ok()?);
        if value < size { value + 1 } else { size }
    } else {
        size
    };
    Some((start, end))
}

/// `_parse_ranges(range_, file_size)`: `(start, end)` pairs, `end` exclusive, not yet checked.
pub fn parse_ranges(range: &str, file_size: u64) -> Vec<(i128, i128)> {
    let size = i128::from(file_size);
    range
        .split(',')
        .filter_map(|part| parse_range_part(part, size))
        .collect()
}

/// `_parse_range_header(http_range, file_size)` on the raw (latin-1) value. One range is
/// returned as it is; several are sorted and overlapping ones merged (touching ones are not).
/// Abusive headers exceeding [`MAX_RANGE_PARTS`] comma-separated parts or [`MAX_RANGES`] merged
/// ranges return [`RangeError::TooManyRanges`] so [`crate::FileResponse::answer`] falls back to
/// serving the full 200 response.
pub fn parse_range_header(value: &[u8], file_size: u64) -> Result<Vec<(u64, u64)>, RangeError> {
    let text = from_latin1(value);
    let Some((units, range)) = text.split_once('=') else {
        return Err(RangeError::Malformed(MALFORMED));
    };
    if strip(units).to_lowercase() != "bytes" {
        return Err(RangeError::Malformed(ONLY_BYTES));
    }
    let size = i128::from(file_size);
    let mut ranges = Vec::new();
    for (index, part) in range.split(',').enumerate() {
        if index >= MAX_RANGE_PARTS {
            return Err(RangeError::TooManyRanges);
        }
        if let Some(parsed) = parse_range_part(part, size) {
            ranges.push(parsed);
        }
    }
    if ranges.is_empty() {
        return Err(RangeError::Malformed(NO_RANGE));
    }
    if ranges.iter().any(|&(start, _)| !(0..size).contains(&start)) {
        return Err(RangeError::NotSatisfiable(file_size));
    }
    if ranges.iter().any(|&(start, end)| start > end) {
        return Err(RangeError::Malformed(START_AFTER_END));
    }
    // Every start is in 0..size and every end in start..=size now.
    let mut ranges: Vec<(u64, u64)> = ranges
        .into_iter()
        .map(|(start, end)| (start as u64, end as u64))
        .collect();
    if ranges.len() == 1 {
        return Ok(ranges);
    }
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = vec![ranges[0]];
    for &(start, end) in &ranges[1..] {
        let last = merged.last_mut().expect("merged starts with one range");
        if start <= last.1 {
            last.1 = last.1.max(end);
        } else {
            if merged.len() >= MAX_RANGES {
                return Err(RangeError::TooManyRanges);
            }
            merged.push((start, end));
        }
    }
    Ok(merged)
}
