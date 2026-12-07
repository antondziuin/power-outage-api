//! Glue from the front door to `static-pages-rs`: the public static files of `web/`, the
//! icons (`app/main.py:250-360`; rust/notes/p3-plan.md slice 1) and the Telegram Mini App page
//! (`app/main.py:279-284`; slice 2).
//!
//! The edge's guard admitted the request (GET, HTTP/1.1, plain target and Host, no body, at
//! most one range). This file does the I/O: it stats and reads the file from disk on every
//! request (ADR-016: web/ is served from disk unchanged) and asks `static_pages_rs::port::api`
//! for the answer. Any I/O error, a file that changed while it was read, an mtime `formatdate`
//! refuses, several ranges, a Telegram page that is not UTF-8, or a file larger than
//! [`edge::MAX_FILE`] go back to the original (E4), which makes its own attempt and, where it
//! fails, writes its own 500 and log line.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::PathBuf;

use axum::extract::Request;
use axum::http::header;
use axum::response::Response;
use starlette_compat::Stat;
use static_pages_rs::port::api::{self, Page};

use crate::edge;

/// `route` is the route as wired (`GET /icons/{name}`), `params` its path parameters,
/// percent-decoded.
pub async fn handle(route: &str, params: HashMap<String, String>, req: Request) -> Response {
    let Some(admitted) = edge::admitted(&req).cloned() else {
        return edge::to_original(req).await;
    };
    let Some(route_path) = edge::route_path(&req) else {
        return edge::to_original(req).await;
    };
    if route
        .strip_prefix("GET ")
        .is_some_and(api::is_telegram_path)
    {
        return telegram(req, &admitted, route_path).await;
    }
    let page = if route == "GET /icons/{name}" {
        // An icon request while the icon snapshot is unknown (web/icons changed while the
        // original started) is the original's.
        let (Some(icons), Some(name)) = (admitted.context.icons.as_ref(), params.get("name"))
        else {
            return edge::to_original(req).await;
        };
        if !icons.contains(name) {
            return match api::not_found() {
                Ok(response) => edge::answer(req, response, route_path).await,
                Err(_) => edge::to_original(req).await,
            };
        }
        api::icon_page(name)
    } else {
        match route.strip_prefix("GET ").and_then(api::page) {
            Some(page) => page,
            None => return edge::to_original(req).await,
        }
    };
    let path = admitted.context.web.join(&page.file);
    let limit = crate::core::max_file(&req);
    let Ok(Ok(Some((stat, content)))) =
        crate::core::blocking(&req, move || read(path, limit)).await
    else {
        return edge::to_original(req).await;
    };
    respond(req, &page, &stat, content, route_path).await
}

/// `os.stat` of the path, then the whole file: what `FileResponse` stats and streams. `None`
/// for a file over `limit` ([`edge::MAX_FILE`] in door mode, `core::MAX_FILE` in core mode),
/// which Starlette would stream in chunks; the read stops one byte past that size, so a file
/// that grows after the stat is never read whole either (its size then differs from the stat's,
/// which `file_response` hands back as well).
pub(super) fn read(path: PathBuf, limit: u64) -> std::io::Result<Option<(Stat, Vec<u8>)>> {
    let metadata = std::fs::metadata(&path)?;
    let stat = Stat::from_metadata(&metadata)?;
    if metadata.len() > limit {
        return Ok(None);
    }
    let mut content = Vec::new();
    std::fs::File::open(&path)?
        .take(limit + 1)
        .read_to_end(&mut content)?;
    Ok(Some((stat, content)))
}

/// `telegram_page()`: `web/telegram.html` read whole on every request, the bot name of the
/// original's settings put in. `Range` and the conditional fields are ignored, as by
/// `HTMLResponse` (case `1-public-static-035`).
async fn telegram(req: Request, admitted: &edge::Admitted, route_path: String) -> Response {
    let path = admitted.context.web.join(api::TELEGRAM_FILE);
    let Ok(Ok(Some(content))) = crate::core::blocking(&req, move || read_text_bytes(path)).await
    else {
        return edge::to_original(req).await;
    };
    match api::telegram_page(&content, &admitted.context.telegram_bot_username) {
        Ok(response) => edge::answer(req, response, route_path).await,
        Err(_) => edge::to_original(req).await,
    }
}

/// The bytes `Path.read_text` decodes: the file opened and read to its end. `None` for a file
/// over [`edge::MAX_FILE`]. An entry that is not a regular file is an error, as `open` raises
/// for a directory (`PermissionError` on Windows, `IsADirectoryError` elsewhere).
fn read_text_bytes(path: PathBuf) -> std::io::Result<Option<Vec<u8>>> {
    let file = std::fs::File::open(&path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let mut content = Vec::new();
    file.take(edge::MAX_FILE + 1).read_to_end(&mut content)?;
    Ok(u64::try_from(content.len())
        .is_ok_and(|length| length <= edge::MAX_FILE)
        .then_some(content))
}

pub(super) async fn respond(
    req: Request,
    page: &Page,
    stat: &Stat,
    content: Vec<u8>,
    route_path: String,
) -> Response {
    // Starlette reads only the first `Range` and `If-Range` fields (`Headers.get`).
    let (range, if_range) = {
        let first = |name| {
            req.headers()
                .get(name)
                .map(|value| value.as_bytes().to_vec())
        };
        (first(header::RANGE), first(header::IF_RANGE))
    };
    // Core mode has no original to leave several ranges to (routes plan slice E1).
    if crate::core::of(&req).is_some()
        && let Some(response) =
            several_ranges(page, stat, &content, range.as_deref(), if_range.as_deref())
    {
        return edge::answer(req, response, route_path).await;
    }
    match api::file_response(page, stat, content, range.as_deref(), if_range.as_deref()) {
        Ok(response) => edge::answer(req, response, route_path).await,
        Err(_) => edge::to_original(req).await,
    }
}

/// `FileResponse._handle_multiple_ranges` (Starlette 1.0.0): 206 `multipart/byteranges` with a
/// boundary of `secrets.token_hex(13)`, its `content-type` and `content-length` set in place,
/// each range as `generate_multipart` frames it, then `--<boundary>--`. `None` when the ranges
/// are not several after all, the file's size changed since its stat, or no boundary can be
/// drawn.
fn several_ranges(
    page: &Page,
    stat: &Stat,
    content: &[u8],
    range: Option<&[u8]>,
    if_range: Option<&[u8]>,
) -> Option<starlette_compat::Response> {
    const CRLF: &str = "\r\n";
    let file =
        starlette_compat::FileResponse::new(200, page.headers, page.media_type, stat).ok()?;
    let starlette_compat::file::FileAnswer::Multiple { ranges } = file.answer(range, if_range)
    else {
        return None;
    };
    if u64::try_from(content.len()).ok()? != stat.size {
        return None;
    }
    let mut random = [0u8; 13];
    getrandom::fill(&mut random).ok()?;
    let boundary: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let mut headers = file.headers().clone();
    let content_type = starlette_compat::headers::from_latin1(headers.get("content-type")?);
    let size = stat.size.to_string();
    let mut body = Vec::new();
    let mut length = 4 + boundary.len();
    for &(start, end) in &ranges {
        let last = i128::from(end) - 1;
        let framing = format!(
            "--{boundary}{CRLF}Content-Type: {content_type}{CRLF}Content-Range: bytes {start}-{last}/{size}{CRLF}{CRLF}"
        );
        body.extend_from_slice(&starlette_compat::headers::latin1(&framing).ok()?);
        body.extend_from_slice(
            content.get(usize::try_from(start).ok()?..usize::try_from(end).ok()?)?,
        );
        body.extend_from_slice(CRLF.as_bytes());
        let static_part = 49 + boundary.len() + content_type.chars().count() + size.len();
        length += start.to_string().len()
            + last.to_string().len()
            + static_part
            + usize::try_from(end - start).ok()?;
    }
    body.extend_from_slice(format!("--{boundary}--").as_bytes());
    // `generate_multipart`'s count; the body is that long unless the type is not latin-1.
    if body.len() != length {
        return None;
    }
    headers.set(
        "content-type",
        format!("multipart/byteranges; boundary={boundary}"),
    );
    headers.set("content-length", length.to_string());
    Some(starlette_compat::Response {
        status: 206,
        headers,
        body,
    })
}
