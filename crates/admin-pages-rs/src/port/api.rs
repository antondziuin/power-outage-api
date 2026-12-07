//! The admin routes of `app/main.py` as data, and their answers.
//!
//! * [`page`]: the admin pages (`_admin_page`, `app/main.py:265-269`) and the admin assets
//!   (`dependencies=ADMIN`), path to file and media type. Their answer is `FileResponse`, built
//!   by `static_pages_rs::port::api::file_response`.
//! * [`vendor_page`]: `/vendor/{package}/{name}` for the four `DOC_ASSETS` of
//!   `app/docs_ui.py:11-16`; anything else is [`not_found`] (`app/main.py:432-438`).
//! * [`docs_page`]: `/docs` and `/redoc`, `docs_ui._html` with `app.title` and `root_path` `""`
//!   (`app/main.py:456-469`).
//! * [`session`]: `GET /api/admin/session` (`app/admin.py:602-612`).
//!
//! What the gate decided (`Access`) is checked by the glue; `private_send`'s headers, the
//! security headers and `date` are the edge's (rust/app/src/edge).

use std::path::PathBuf;

use starlette_compat::Response;
use starlette_compat::date::DateError;
use starlette_compat::response::response;
use static_pages_rs::port::api::{Fallback, GUESSED_HTML, Page};

/// The routes of this unit, as `rust-anything app wire` takes them.
pub const ROUTES: [&str; 28] = [
    "GET /admin",
    "GET /admin.html",
    "GET /client",
    "GET /client.html",
    "GET /kd",
    "GET /kd.html",
    "GET /yasno",
    "GET /yasno.html",
    "GET /users",
    "GET /users.html",
    "GET /mcp-admin",
    "GET /mcp-admin.html",
    "GET /admin-users.js",
    "GET /admin-mcp.js",
    "GET /admin-mcp.css",
    "GET /app.js",
    "GET /client.js",
    "GET /client.css",
    "GET /kd.js",
    "GET /kd.css",
    "GET /yasno.js",
    "GET /yasno.css",
    "GET /docs.js",
    "GET /docs.css",
    "GET /vendor/{package}/{name}",
    "GET /docs",
    "GET /redoc",
    "GET /api/admin/session",
];

/// `app.title` (`app/main.py`, `FastAPI(title=...)`); `tests/pages.rs` reads it from main.py.
pub const APP_TITLE: &str = "Україна: графіки відключень";

/// `f"{root}/openapi.json"` with `root_path` `""`.
pub const OPENAPI_URL: &str = "/openapi.json";

/// `DOC_ASSETS` (`app/docs_ui.py:11-16`): `package/name` and its media type, in the dict's order.
pub const DOC_ASSETS: [(&str, &str); 4] = [
    ("swagger-ui-5.17.14/swagger-ui-bundle.js", JAVASCRIPT),
    ("swagger-ui-5.17.14/swagger-ui.css", CSS),
    ("redoc-2.1.5/redoc.standalone.js", JAVASCRIPT),
    ("redoc-2.1.5/logo-mini.svg", "image/svg+xml"),
];

const JAVASCRIPT: &str = "text/javascript";
const CSS: &str = "text/css";

/// What the admin gate has to have let through for a route to be answered here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// A page of `ADMIN_PAGES`: `_is_admin_page_request` wants the cookie or the password
    /// (`app/main.py:260-262`); the gate sends a token to the login form before that.
    Page,
    /// A route with `dependencies=ADMIN` (`require_admin`): any admin method.
    Admin,
    /// A public path of the gate (`/api/admin/session`): no identity is checked.
    Public,
}

/// The access a route path of this unit needs (`None` for any other path). `/vendor/...`
/// paths are admin routes.
pub fn access(path: &str) -> Option<Access> {
    if path == "/api/admin/session" {
        return Some(Access::Public);
    }
    if path == "/docs" || path == "/redoc" || page_file(path).is_some() {
        return Some(Access::Page);
    }
    if asset(path).is_some() || path.starts_with("/vendor/") {
        return Some(Access::Admin);
    }
    None
}

/// The file of an admin page (`_admin_page(request, name)`).
fn page_file(path: &str) -> Option<&'static str> {
    Some(match path {
        "/admin" | "/admin.html" => "admin.html",
        "/client" | "/client.html" => "client.html",
        "/kd" | "/kd.html" => "kd.html",
        "/yasno" | "/yasno.html" => "yasno.html",
        "/users" | "/users.html" => "admin-users.html",
        "/mcp-admin" | "/mcp-admin.html" => "admin-mcp.html",
        _ => return None,
    })
}

/// The file and media type of an admin asset (`FileResponse(WEB_DIR / name, media_type=...)`).
fn asset(path: &str) -> Option<(&'static str, &'static str)> {
    Some(match path {
        "/admin-users.js" => ("admin-users.js", JAVASCRIPT),
        "/admin-mcp.js" => ("admin-mcp.js", JAVASCRIPT),
        "/admin-mcp.css" => ("admin-mcp.css", CSS),
        "/app.js" => ("app.js", JAVASCRIPT),
        "/client.js" => ("client.js", JAVASCRIPT),
        "/client.css" => ("client.css", CSS),
        "/kd.js" => ("kd.js", JAVASCRIPT),
        "/kd.css" => ("kd.css", CSS),
        "/yasno.js" => ("yasno.js", JAVASCRIPT),
        "/yasno.css" => ("yasno.css", CSS),
        "/docs.js" => ("docs.js", JAVASCRIPT),
        "/docs.css" => ("docs.css", CSS),
        _ => return None,
    })
}

/// The `FileResponse` of an admin page or asset: a file under `web/`, its media type (what
/// `mimetypes` guesses for a page, the recorded `text/html`), and no `headers=` argument.
pub fn page(path: &str) -> Option<Page> {
    let (file, media_type) = match page_file(path) {
        Some(file) => (file, GUESSED_HTML),
        None => asset(path)?,
    };
    Some(Page {
        file: PathBuf::from(file),
        media_type,
        headers: &[],
    })
}

/// `documentation_asset(package, name)`: the file of a `DOC_ASSETS` key, under `web/vendor`.
/// `None` gives the route's 404 ([`not_found`]).
pub fn vendor_page(package: &str, name: &str) -> Option<Page> {
    let key = format!("{package}/{name}");
    let (_, media_type) = DOC_ASSETS.iter().find(|(asset, _)| *asset == key)?;
    Some(Page {
        file: PathBuf::from("vendor").join(package).join(name),
        media_type,
        headers: &[],
    })
}

/// `HTTPException(404, "Не знайдено")` of the vendor route.
pub fn not_found() -> Result<Response, Fallback> {
    static_pages_rs::port::api::not_found()
}

/// `html.escape(text, quote=True)`.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

/// The page `swagger_html` (`redoc = false`) or `redoc_html` (`redoc = true`) builds for
/// `title=f"{app.title} — API"`, `openapi_url="/openapi.json"` and `root_path=""`: an
/// `HTMLResponse` (`content-length`, `content-type: text/html; charset=utf-8`).
pub fn docs_page(redoc: bool) -> Result<Response, Fallback> {
    let asset = |path: &str| escape(&format!("/{path}"));
    let (container, vendor_js, stylesheet) = if redoc {
        (
            "redoc-container",
            "vendor/redoc-2.1.5/redoc.standalone.js",
            String::new(),
        )
    } else {
        (
            "swagger-ui",
            "vendor/swagger-ui-5.17.14/swagger-ui-bundle.js",
            format!(
                "<link rel=\"stylesheet\" href=\"{}\">",
                asset("vendor/swagger-ui-5.17.14/swagger-ui.css")
            ),
        )
    };
    let title = escape(&format!("{APP_TITLE} — API"));
    let page = format!(
        "<!DOCTYPE html>\n<html lang=\"uk\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>{title}</title>\n\
         <link rel=\"icon\" href=\"{}\" type=\"image/svg+xml\">\n{stylesheet}\n\
         <link rel=\"stylesheet\" href=\"{}\">\n<script defer src=\"{}\"></script>\n\
         <script defer src=\"{}\"></script>\n</head>\n<body>\n\
         <div id=\"{container}\" data-openapi-url=\"{}\"></div>\n</body>\n</html>\n",
        asset("icons/elec-on.svg"),
        asset("docs.css"),
        asset(vendor_js),
        asset("docs.js"),
        escape(OPENAPI_URL),
    );
    response(200, page.into_bytes(), &[], Some("text/html"))
        .map_err(|error| Fallback::Head(error.into()))
}

/// `GET /api/admin/session` for the expiry of the cookie's session (`auth.session(cookie)`,
/// `None` without a valid one) and `auth.configured`: FastAPI's `JSONResponse` of
/// `{authenticated, configured, expires_at}` (compact, in that order; `expires_at` is
/// `iso(datetime.fromtimestamp(expires, tz=timezone.utc))`), then the `Cache-Control: no-store`
/// and `Vary: Cookie` the route set on its `Response` parameter, which FastAPI appends.
pub fn session(expires: Option<i64>, configured: bool) -> Result<Response, Fallback> {
    let expires_at = match expires {
        None => "null".to_string(),
        Some(expires) => {
            // A valid session expires within 30 days of the clock, so this holds for every
            // session `AdminAuth::session` returns; `fromtimestamp` would raise otherwise.
            let at = expires
                .checked_mul(1_000_000)
                .and_then(py_datetime::Naive::from_unix_us)
                .ok_or(Fallback::Head(DateError::OutOfRange.into()))?;
            format!("\"{}+00:00\"", at.iso())
        }
    };
    let body = format!(
        "{{\"authenticated\":{},\"configured\":{configured},\"expires_at\":{expires_at}}}",
        expires.is_some()
    );
    let mut answer = response(200, body.into_bytes(), &[], Some("application/json"))
        .map_err(|error| Fallback::Head(error.into()))?;
    answer
        .headers
        .push_raw(b"cache-control".to_vec(), b"no-store".to_vec());
    answer
        .headers
        .push_raw(b"vary".to_vec(), b"Cookie".to_vec());
    Ok(answer)
}
