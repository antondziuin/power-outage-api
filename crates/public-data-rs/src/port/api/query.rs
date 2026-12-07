//! The query string as the original reads it and FastAPI's validation of the `day` parameter
//! (pydantic-core 2.41's lax `str` to `int`, then `ge=1`, `le=7`) with the body of the app's own
//! `invalid_request` handler (`app/main.py:1063-1075`).
//!
//! `parse_qsl` (Starlette's `QueryParams`, the public cache's own parse with
//! `max_num_fields=10`), `last` (`ImmutableMultiDict.get`), the lax int and `Invalid` moved to
//! fastapi-compat (routes plan F1), and the body of `invalid_request` with it (routes plan F3,
//! `fastapi_compat::errors::invalid_request_body`); they are re-exported or called here.

pub use fastapi_compat::errors::INVALID_MESSAGE as MESSAGE;
pub use fastapi_compat::query::{IntError, Invalid, last, lax_int, lax_int_wide, parse_qsl};

/// `day: int | None = Query(None, ge=1, le=7)` of `/api/v1/schedule`.
pub fn day(value: Option<&str>) -> Result<Option<i64>, Invalid> {
    let Some(value) = value else {
        return Ok(None);
    };
    let invalid = |kind| Invalid { kind, name: "day" };
    match lax_int(value) {
        Err(IntError::Parsing) => Err(invalid("int_parsing")),
        Err(IntError::Size) => Err(invalid("int_parsing_size")),
        Ok(day) if day < 1 => Err(invalid("greater_than_equal")),
        Ok(day) if day > 7 => Err(invalid("less_than_equal")),
        Ok(day) => Ok(Some(day)),
    }
}

/// The body of `invalid_request`: `json.dumps({"detail": errors}, ensure_ascii=True)` with the
/// default separators, at most 20 errors, each at `["query", <name>]`.
pub fn invalid_body(errors: &[Invalid]) -> Vec<u8> {
    let details: Vec<_> = errors.iter().map(Invalid::detail).collect();
    fastapi_compat::errors::invalid_request_body(&details)
}
