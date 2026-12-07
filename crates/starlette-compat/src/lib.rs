//! What the Python original's web stack writes, for the answers the front door gives itself.
//!
//! The original runs FastAPI 0.135.2 on Starlette 1.0.0 behind uvicorn 0.42.0 (CPython 3.13).
//! A Rust route of `rust/app` must give the same response head and body, byte for byte. This
//! crate holds the framework part of that, which is not a unit of `app/`:
//!
//! * [`headers`]: Starlette's raw header list and `MutableHeaders` (`set` overwrites in place
//!   and drops duplicates, a new name goes at the end).
//! * [`response`]: `Response.init_headers` (the `headers=` argument first, then
//!   `content-length`, then `content-type` with `; charset=utf-8` for `text/*`),
//!   `PlainTextResponse`, `JSONResponse`, and FastAPI's `http_exception_handler` body
//!   `{"detail":...}`.
//! * [`file`]: the `FileResponse` head (`accept-ranges`, `content-length`, `last-modified`,
//!   `etag` from Python's float `st_mtime`), and its answer to `Range`/`If-Range`: the full
//!   file, one range (206), several ranges (not reproducible), or the 400/416
//!   `PlainTextResponse`.
//! * [`range`]: `FileResponse._parse_range_header` with CPython `str.strip` and `int()`.
//! * [`date`]: `email.utils.formatdate(t, usegmt=True)` (the `date` and `last-modified`
//!   headers), with CPython's rounding to microseconds and the platform's `gmtime` range.
//! * [`uvicorn`]: the reason phrases and status lines uvicorn writes, the head as it writes it,
//!   and the path decoding of a request target.
//!
//! Every function is checked against fixtures written by the real classes
//! (`make_fixtures.py`, `tests/`).

pub mod date;
pub mod file;
pub mod headers;
pub mod range;
pub mod response;
pub mod uvicorn;

pub use file::{FileAnswer, FileResponse, Stat};
pub use headers::{NotLatin1, RawHeaders};
pub use response::Response;
