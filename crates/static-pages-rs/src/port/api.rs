//! The static routes of `app/main.py` (`:250-360`) as data, and their answers.
//!
//! * [`page`]: the route table, path to file, media type and the route's `headers=` argument.
//! * [`IconFiles`]: `ICON_FILES` (`app/main.py:250`), the snapshot of `web/icons/*.svg`.
//! * [`file_response`]: what `FileResponse(...)` sends for one request (200, 206, 400, 416),
//!   built by `starlette-compat`; the cases Python can answer and Rust cannot are a
//!   [`Fallback`], which the glue hands to the original.
//! * [`not_found`]: `HTTPException(404, "Не знайдено")` of the icon route.
//! * [`telegram_page`]: the Telegram Mini App page (`app/main.py:279-284`), an `HTMLResponse`
//!   of `web/telegram.html` with the bot's name put in (slice 2).
//!
//! The security headers and `date` are not here: the front door's edge adds them to every
//! answer of a Rust route, as `SecurityHeaders` and uvicorn do in the original.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use starlette_compat::file::HeadError;
use starlette_compat::response::{http_exception, response};
use starlette_compat::{FileAnswer, FileResponse, Response, Stat};

/// `REVALIDATE` (`app/main.py:129`).
pub const REVALIDATE: &[(&str, &str)] = &[("Cache-Control", "no-cache")];

/// `{**REVALIDATE, **FRAME_DENY}` (`app/main.py:334`, `app/admin.py:50`), in the dict's order.
pub const LOGIN_PAGE_HEADERS: &[(&str, &str)] = &[
    ("Cache-Control", "no-cache"),
    ("X-Frame-Options", "DENY"),
    ("Content-Security-Policy", "frame-ancestors 'none'"),
];

/// The detail of the icon route's 404 (`app/main.py:256`).
pub const NOT_FOUND_DETAIL: &str = "Не знайдено";

/// `media_type` of the icon route (`app/main.py:257`).
pub const ICON_MEDIA_TYPE: &str = "image/svg+xml";

/// What `mimetypes.guess_type` gives for `index.html` and `login.html`, which the original
/// serves without a `media_type` (the recorded value; rust/notes/p3-plan.md section 5.4).
pub const GUESSED_HTML: &str = "text/html";

const JAVASCRIPT: &str = "text/javascript";
const CSS: &str = "text/css";

/// The routes of this unit, as `rust-anything app wire` takes them.
pub const ROUTES: [&str; 15] = [
    "GET /",
    "GET /index.html",
    "GET /public.js",
    "GET /common.js",
    "GET /theme.js",
    "GET /styles.css",
    "GET /login",
    "GET /login.html",
    "GET /login.js",
    "GET /login.css",
    "GET /telegram.js",
    "GET /telegram.css",
    "GET /icons/{name}",
    "GET /telegram",
    "GET /telegram.html",
];

/// The two paths of the Telegram Mini App page (`app/main.py:279-280`).
pub const TELEGRAM_PATHS: [&str; 2] = ["/telegram", "/telegram.html"];

/// The file of the Telegram page, under `web/`.
pub const TELEGRAM_FILE: &str = "telegram.html";

/// The bot name written in `web/telegram.html`, which the route replaces by
/// `Settings.telegram_bot_username` (`app/main.py:284`).
pub const BOT_PLACEHOLDER: &str = "example_power_bot";

/// `HTMLResponse.media_type`.
pub const HTML: &str = "text/html";

/// What a route serves: a file under `web/`, its media type, and the `headers=` argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    /// Relative to `web/`.
    pub file: PathBuf,
    pub media_type: &'static str,
    pub headers: &'static [(&'static str, &'static str)],
}

impl Page {
    fn new(
        file: &str,
        media_type: &'static str,
        headers: &'static [(&'static str, &'static str)],
    ) -> Page {
        Page {
            file: PathBuf::from(file),
            media_type,
            headers,
        }
    }
}

/// The page of a literal route path (`app/main.py:272-360`); `None` for any other path.
pub fn page(path: &str) -> Option<Page> {
    let page = match path {
        "/" | "/index.html" => Page::new("index.html", GUESSED_HTML, REVALIDATE),
        "/public.js" => Page::new("public.js", JAVASCRIPT, REVALIDATE),
        "/common.js" => Page::new("common.js", JAVASCRIPT, REVALIDATE),
        "/theme.js" => Page::new("theme.js", JAVASCRIPT, REVALIDATE),
        "/styles.css" => Page::new("styles.css", CSS, REVALIDATE),
        "/login" | "/login.html" => Page::new("login.html", GUESSED_HTML, LOGIN_PAGE_HEADERS),
        "/login.js" => Page::new("login.js", JAVASCRIPT, REVALIDATE),
        "/login.css" => Page::new("login.css", CSS, REVALIDATE),
        "/telegram.js" => Page::new("telegram.js", JAVASCRIPT, REVALIDATE),
        "/telegram.css" => Page::new("telegram.css", CSS, REVALIDATE),
        _ => return None,
    };
    Some(page)
}

/// The page of an icon that is in [`IconFiles`] (`app/main.py:257`).
pub fn icon_page(name: &str) -> Page {
    Page {
        file: Path::new("icons").join(name),
        media_type: ICON_MEDIA_TYPE,
        headers: REVALIDATE,
    }
}

/// Whether `Path.glob` on this platform matches a name against `*.svg`. CPython 3.13 matches
/// case-insensitively on Windows (`re.IGNORECASE`, so `ſ` U+017F matches `s`) and exactly
/// elsewhere; `*` also matches an empty name and a leading dot.
pub const GLOB_IGNORES_CASE: bool = cfg!(windows);

/// `fnmatch`-style `*.svg` as `Path.glob` applies it to one directory entry name.
pub fn is_icon_file_name(name: &str, ignore_case: bool) -> bool {
    let mut tail = name.chars().rev();
    let (Some(g), Some(v), Some(s), Some(dot)) =
        (tail.next(), tail.next(), tail.next(), tail.next())
    else {
        return false;
    };
    if !ignore_case {
        return (dot, s, v, g) == ('.', 's', 'v', 'g');
    }
    dot == '.'
        && matches!(s, 's' | 'S' | '\u{17F}')
        && matches!(v, 'v' | 'V')
        && matches!(g, 'g' | 'G')
}

/// `ICON_FILES`: the names of every entry of `web/icons` whose name matches `*.svg`, of any
/// type (files, directories, links, dotfiles), as `Path.glob` lists them in CPython 3.13. The
/// request's name must be one of them exactly (a `frozenset` lookup).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IconFiles(BTreeSet<String>);

impl IconFiles {
    /// The snapshot of the given entry names (`ignore_case`: [`GLOB_IGNORES_CASE`]).
    pub fn from_names(names: impl IntoIterator<Item = String>, ignore_case: bool) -> IconFiles {
        IconFiles(
            names
                .into_iter()
                .filter(|name| is_icon_file_name(name, ignore_case))
                .collect(),
        )
    }

    /// Lists `dir` now. A missing or unreadable directory, or an error while listing it, gives
    /// an empty set, as `Path.glob` does (it swallows `OSError`). A name that is not Unicode
    /// cannot come from a request and is left out.
    pub fn read(dir: &Path) -> IconFiles {
        let names: Result<Vec<String>, std::io::Error> =
            std::fs::read_dir(dir).and_then(|entries| {
                entries
                    .map(|entry| entry.map(|entry| entry.file_name().into_string().ok()))
                    .filter_map(Result::transpose)
                    .collect()
            });
        IconFiles::from_names(names.unwrap_or_default(), GLOB_IGNORES_CASE)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.0.contains(name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }
}

/// Why an answer is left to the original (E4 of the plan): Python then makes its own attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fallback {
    /// `formatdate` of the mtime raised (the original answers 500), or a header latin-1 cannot
    /// carry.
    Head(HeadError),
    /// `multipart/byteranges` with a random boundary: no Rust answer can match it.
    SeveralRanges,
    /// The bytes read do not have the size the stat gave: the file changed in between.
    SizeChanged,
    /// `read_text(encoding="utf-8")` raises `UnicodeDecodeError` (the Telegram page): the
    /// original answers 500 and logs it.
    NotUtf8,
}

/// What `FileResponse(web/<page.file>, media_type=..., headers=...)` sends for a GET with the
/// first `Range` and `If-Range` fields of the request, given the file's stat and its bytes
/// (`starlette/responses.py:292-452`). The head has no `date` and no security headers yet.
pub fn file_response(
    page: &Page,
    stat: &Stat,
    content: Vec<u8>,
    range: Option<&[u8]>,
    if_range: Option<&[u8]>,
) -> Result<Response, Fallback> {
    let file =
        FileResponse::new(200, page.headers, page.media_type, stat).map_err(Fallback::Head)?;
    let same_size = u64::try_from(content.len()).is_ok_and(|length| length == stat.size);
    match file.answer(range, if_range) {
        FileAnswer::Multiple { .. } => Err(Fallback::SeveralRanges),
        // A new PlainTextResponse: the file's bytes are not sent.
        FileAnswer::Plain(response) => Ok(response),
        FileAnswer::Full { .. } | FileAnswer::Partial { .. } if !same_size => {
            Err(Fallback::SizeChanged)
        }
        FileAnswer::Full { status, headers } => Ok(Response {
            status,
            headers,
            body: content,
        }),
        FileAnswer::Partial {
            headers,
            start,
            end,
        } => {
            // The range lies inside the stat's size, which is the content's length.
            let body = usize::try_from(start)
                .ok()
                .zip(usize::try_from(end).ok())
                .and_then(|(start, end)| content.get(start..end))
                .ok_or(Fallback::SizeChanged)?;
            Ok(Response {
                status: 206,
                headers,
                body: body.to_vec(),
            })
        }
    }
}

/// The icon route's 404 for a name that is not in [`IconFiles`]: FastAPI's
/// `http_exception_handler` with `{"detail":"Не знайдено"}`.
pub fn not_found() -> Result<Response, Fallback> {
    http_exception(404, NOT_FOUND_DETAIL, &[]).map_err(|error| Fallback::Head(error.into()))
}

/// Whether `path` (the decoded path Starlette routes) is one of [`TELEGRAM_PATHS`].
pub fn is_telegram_path(path: &str) -> bool {
    TELEGRAM_PATHS.contains(&path)
}

/// What `telegram_page()` (`app/main.py:279-284`) sends for the bytes of `web/telegram.html`:
///
/// * `Path.read_text(encoding="utf-8")`: strict UTF-8, a BOM kept as U+FEFF, and universal
///   newlines (`\r\n` and a lone `\r` become `\n`);
/// * `.replace("example_power_bot", bot_username)`: every occurrence, left to right, without
///   looking again at what was put in;
/// * `HTMLResponse(page, headers=REVALIDATE)`: `cache-control`, `content-length`,
///   `content-type: text/html; charset=utf-8`, the text encoded as UTF-8. It is not a
///   `FileResponse`: no `accept-ranges`, `etag` or `last-modified`, and `Range` is ignored.
///
/// `bot_username` is `Settings.telegram_bot_username` (config-rs), already stripped and
/// checked as the original does it. A file that is not UTF-8 is [`Fallback::NotUtf8`].
pub fn telegram_page(content: &[u8], bot_username: &str) -> Result<Response, Fallback> {
    let text = std::str::from_utf8(content).map_err(|_| Fallback::NotUtf8)?;
    let page = text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace(BOT_PLACEHOLDER, bot_username);
    response(200, page.into_bytes(), REVALIDATE, Some(HTML))
        .map_err(|error| Fallback::Head(error.into()))
}
