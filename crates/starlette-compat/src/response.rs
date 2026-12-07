//! `Response.init_headers` (`starlette/responses.py:55-81`), `PlainTextResponse`,
//! `JSONResponse` and FastAPI's `http_exception_handler` (`fastapi/exception_handlers.py`).

use std::collections::BTreeMap;

use crate::headers::{NotLatin1, RawHeaders, latin1};

/// `Response.charset`.
pub const CHARSET: &str = "utf-8";

/// A complete Starlette response: status, raw header list in wire order, body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub headers: RawHeaders,
    pub body: Vec<u8>,
}

/// The `headers=` argument: a Python dict, so a key given twice keeps its first position and
/// its last value. Keys are compared as given (case matters); `init_headers` lowers them
/// afterwards without merging, so `{"X-A": "1", "x-a": "2"}` gives two `x-a` fields.
fn dict_items<'a>(headers: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut items: Vec<(&str, &str)> = Vec::with_capacity(headers.len());
    for &(key, value) in headers {
        match items.iter_mut().find(|(k, _)| *k == key) {
            Some(item) => item.1 = value,
            None => items.push((key, value)),
        }
    }
    items
}

/// Whether Starlette writes `content-length` for a body at this status.
fn status_has_length(status: u16) -> bool {
    !(status < 200 || status == 204 || status == 304)
}

/// `Response.init_headers(headers)` with `self.body` of length `body_len` (`None`: the
/// response has no `body` attribute, as `FileResponse`), `self.media_type` and
/// `self.charset` = `utf-8`.
///
/// Order: the `headers=` items (names lowered), then `content-length` unless given or the
/// status is below 200, 204 or 304, then `content-type` unless given, with `; charset=utf-8`
/// added to a `text/*` type that names no charset.
pub fn init_headers(
    status: u16,
    headers: &[(&str, &str)],
    body_len: Option<usize>,
    media_type: Option<&str>,
) -> Result<RawHeaders, NotLatin1> {
    let mut raw = RawHeaders::new();
    for (key, value) in dict_items(headers) {
        // k.lower().encode("latin-1"): lower first, so a char whose lower case is latin-1
        // (none outside latin-1 is) would pass; lowering the latin-1 bytes is the same.
        let name = latin1(&key.to_lowercase())?;
        raw.push_raw(name, latin1(value)?);
    }
    let populate_length = raw.get_raw_absent(b"content-length");
    let populate_type = raw.get_raw_absent(b"content-type");
    if let Some(len) = body_len
        && populate_length
        && status_has_length(status)
    {
        raw.push_raw(b"content-length".to_vec(), len.to_string().into_bytes());
    }
    if let Some(media_type) = media_type
        && populate_type
    {
        let mut content_type = media_type.to_string();
        if content_type.starts_with("text/") && !content_type.to_lowercase().contains("charset=") {
            content_type.push_str("; charset=");
            content_type.push_str(CHARSET);
        }
        raw.push_raw(b"content-type".to_vec(), latin1(&content_type)?);
    }
    Ok(raw)
}

impl RawHeaders {
    /// `b"<name>" not in keys` over the names as stored (Starlette does not lower here; the
    /// keys were lowered when the list was built).
    fn get_raw_absent(&self, name: &[u8]) -> bool {
        !self.fields().iter().any(|(k, _)| k == name)
    }
}

/// `Response(content, status_code, headers, media_type)` with a body (`render`: bytes as
/// they are, text encoded as UTF-8, `None` as empty).
pub fn response(
    status: u16,
    body: Vec<u8>,
    headers: &[(&str, &str)],
    media_type: Option<&str>,
) -> Result<Response, NotLatin1> {
    let headers = init_headers(status, headers, Some(body.len()), media_type)?;
    Ok(Response {
        status,
        headers,
        body,
    })
}

/// `PlainTextResponse(content, status_code, headers)`.
pub fn plain_text(
    status: u16,
    content: &str,
    headers: &[(&str, &str)],
) -> Result<Response, NotLatin1> {
    response(
        status,
        content.as_bytes().to_vec(),
        headers,
        Some("text/plain"),
    )
}

/// The body of `JSONResponse({"detail": detail})`: `json.dumps(ensure_ascii=False,
/// separators=(",", ":"))` in UTF-8. Non-ASCII stays as it is; `"`, `\` and the C0 controls
/// are escaped (`\n`, `\u0000`); U+007F and U+2028 are not.
pub fn detail_body(detail: &str) -> Vec<u8> {
    let mut map = BTreeMap::new();
    map.insert(
        "detail".to_string(),
        py_json::PyJson::Str(detail.to_string()),
    );
    py_json::canonical(&py_json::PyJson::Dict(map)).into_bytes()
}

/// `JSONResponse({"detail": detail}, status_code, headers)`.
pub fn json_detail(
    status: u16,
    detail: &str,
    headers: &[(&str, &str)],
) -> Result<Response, NotLatin1> {
    response(
        status,
        detail_body(detail),
        headers,
        Some("application/json"),
    )
}

/// FastAPI's `http_exception_handler` for `HTTPException(status, detail, headers)` with a
/// string detail: `JSONResponse({"detail": detail})`, or for a status below 200, 204, 205 or
/// 304 (`is_body_allowed_for_status_code`) a bare `Response(status_code, headers)`.
/// The router's own 404 and 405 are this with `Not Found` / `Method Not Allowed` (405 with
/// `Allow`).
pub fn http_exception(
    status: u16,
    detail: &str,
    headers: &[(&str, &str)],
) -> Result<Response, NotLatin1> {
    if status < 200 || matches!(status, 204 | 205 | 304) {
        return response(status, Vec::new(), headers, None);
    }
    json_detail(status, detail, headers)
}
