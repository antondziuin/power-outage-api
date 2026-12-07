//! `FileResponse` (`starlette/responses.py:292-452`): its head and its answer to `Range`.
//!
//! The original stats the file when the response is called (`os.stat`), builds the head from
//! that stat, and opens the file only after `http.response.start` has gone out. A Rust glue
//! stats and reads the file first and hands any I/O error to the original (p3-plan review
//! note 4), then builds the answer here from the same metadata.

use std::fmt;
use std::fs::Metadata;
use std::io;
use std::time::UNIX_EPOCH;

use md5::{Digest, Md5};

use crate::date::{DateError, formatdate};
use crate::headers::{NotLatin1, RawHeaders};
use crate::range::{RangeError, parse_range_header};
use crate::response::{Response, init_headers, plain_text};

/// The parts of `os.stat_result` that `FileResponse` reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    /// `st_size`.
    pub size: u64,
    /// The whole seconds of the modification time, rounded down (negative before 1970).
    pub mtime_sec: i64,
    /// The nanoseconds on top of `mtime_sec`, 0..10**9.
    pub mtime_nsec: u32,
}

impl Stat {
    /// From `std::fs::metadata` (which follows links, as `os.stat` does). Refuses anything but
    /// a regular file (`stat.S_ISREG`), and a modification time the platform cannot give.
    ///
    /// On Windows both CPython and Rust read the 100 ns `LastWriteTime`; CPython splits it as
    /// `ticks / 10**7 - 11644473600` seconds and `ticks % 10**7 * 100` ns, which is the floor
    /// split made here.
    pub fn from_metadata(meta: &Metadata) -> io::Result<Stat> {
        if !meta.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        let modified = meta.modified()?;
        let (mtime_sec, mtime_nsec) = match modified.duration_since(UNIX_EPOCH) {
            Ok(after) => (
                i64::try_from(after.as_secs()).map_err(io::Error::other)?,
                after.subsec_nanos(),
            ),
            Err(before) => {
                let before = before.duration();
                let secs = i64::try_from(before.as_secs()).map_err(io::Error::other)?;
                match before.subsec_nanos() {
                    0 => (-secs, 0),
                    nanos => (-secs - 1, 1_000_000_000 - nanos),
                }
            }
        };
        Ok(Stat {
            size: meta.len(),
            mtime_sec,
            mtime_nsec,
        })
    }

    /// `st_mtime`: CPython builds it as `sec + nsec * 1e-9` in a double (`posixmodule.c`
    /// `fill_time`), which is not `Duration::as_secs_f64`.
    pub fn st_mtime(&self) -> f64 {
        self.mtime_sec as f64 + f64::from(self.mtime_nsec) * 1e-9
    }

    /// `str(st_mtime)`: Python's float repr (`1763625600.0`, `1.0000000000000001e-07`).
    pub fn st_mtime_text(&self) -> String {
        py_json::float_repr(self.st_mtime())
    }

    /// The `etag` value: `"` + md5(`str(st_mtime)` + `-` + `str(st_size)`) + `"`.
    pub fn etag(&self) -> String {
        let base = format!("{}-{}", self.st_mtime_text(), self.size);
        let digest = Md5::digest(base.as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        format!("\"{hex}\"")
    }

    /// The `last-modified` value: `formatdate(st_mtime, usegmt=True)`. It follows the float,
    /// so `…00.9999996` is written as second `…01`.
    pub fn last_modified(&self) -> Result<String, DateError> {
        formatdate(self.st_mtime())
    }
}

/// Why the original would not have given a response at all (it answers 500 and logs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadError {
    /// A route header or media type that latin-1 cannot carry.
    NotLatin1(NotLatin1),
    /// `formatdate` of `st_mtime` raised.
    Date(DateError),
}

impl fmt::Display for HeadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HeadError::NotLatin1(error) => error.fmt(f),
            HeadError::Date(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for HeadError {}

impl From<NotLatin1> for HeadError {
    fn from(error: NotLatin1) -> Self {
        HeadError::NotLatin1(error)
    }
}

impl From<DateError> for HeadError {
    fn from(error: DateError) -> Self {
        HeadError::Date(error)
    }
}

/// A `FileResponse` whose stat is done: its status and head as `_handle_simple` sends them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileResponse {
    status: u16,
    headers: RawHeaders,
    size: u64,
}

/// What `FileResponse.__call__` sends for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileAnswer {
    /// The whole file with the response's own status and head.
    Full { status: u16, headers: RawHeaders },
    /// 206 with the bytes `start..end` (`_handle_single_range`).
    Partial {
        headers: RawHeaders,
        start: u64,
        end: u64,
    },
    /// 206 `multipart/byteranges` with a random boundary (`token_hex(13)`): no other process
    /// can give the same bytes, so a Rust route leaves such a request to the original.
    Multiple { ranges: Vec<(u64, u64)> },
    /// A new `PlainTextResponse` without the route's headers: 400 for a malformed `Range`,
    /// 416 with `content-range: bytes */<size>`.
    Plain(Response),
}

impl FileAnswer {
    /// The status line's code.
    pub fn status(&self) -> u16 {
        match self {
            FileAnswer::Full { status, .. } => *status,
            FileAnswer::Partial { .. } | FileAnswer::Multiple { .. } => 206,
            FileAnswer::Plain(response) => response.status,
        }
    }

    /// The body taken from the file's bytes, read with the same metadata as the head.
    /// `None` when `content` does not have the stat's size (the file changed between the stat
    /// and the read, or a short read) and for `Multiple`; the glue then leaves the request to
    /// the original.
    pub fn body<'a>(&'a self, content: &'a [u8], stat: &Stat) -> Option<&'a [u8]> {
        if u64::try_from(content.len()).ok()? != stat.size {
            return None;
        }
        match self {
            FileAnswer::Full { .. } => Some(content),
            FileAnswer::Partial { start, end, .. } => {
                content.get(usize::try_from(*start).ok()?..usize::try_from(*end).ok()?)
            }
            FileAnswer::Multiple { .. } => None,
            FileAnswer::Plain(response) => Some(&response.body),
        }
    }
}

impl FileResponse {
    /// `FileResponse(path, status_code=status, headers=route_headers, media_type=media_type)`
    /// after `os.stat(path)` gave `stat`:
    /// `init_headers` (no `content-length`: a `FileResponse` has no body attribute), then
    /// `setdefault` of `accept-ranges: bytes`, `content-length`, `last-modified` and `etag`.
    ///
    /// `media_type` is what the route passes or what `mimetypes.guess_type` gives for the path
    /// (`text/html` for `.html`); `filename=` is not supported (no route uses it).
    pub fn new(
        status: u16,
        route_headers: &[(&str, &str)],
        media_type: &str,
        stat: &Stat,
    ) -> Result<FileResponse, HeadError> {
        let mut headers = init_headers(status, route_headers, None, Some(media_type))?;
        headers.setdefault("accept-ranges", "bytes");
        // set_stat_headers computes all three before it sets any.
        let content_length = stat.size.to_string();
        let last_modified = stat.last_modified()?;
        let etag = stat.etag();
        headers.setdefault("content-length", content_length);
        headers.setdefault("last-modified", last_modified);
        headers.setdefault("etag", etag);
        Ok(FileResponse {
            status,
            headers,
            size: stat.size,
        })
    }

    pub fn status(&self) -> u16 {
        self.status
    }

    /// The head of the full answer (`self.raw_headers`).
    pub fn headers(&self) -> &RawHeaders {
        &self.headers
    }

    /// `_should_use_range`: `If-Range` equals the response's `last-modified` or `etag` (a
    /// plain string compare; `W/` makes it differ).
    fn should_use_range(&self, if_range: &[u8]) -> bool {
        self.headers.get("last-modified") == Some(if_range)
            || self.headers.get("etag") == Some(if_range)
    }

    /// The answer to a request whose first `Range` field is `range` and first `If-Range`
    /// field is `if_range` (`Headers.get`: later fields of the same name are ignored).
    /// `If-None-Match` and `If-Modified-Since` are ignored: Starlette never answers 304.
    pub fn answer(&self, range: Option<&[u8]>, if_range: Option<&[u8]>) -> FileAnswer {
        let full = || FileAnswer::Full {
            status: self.status,
            headers: self.headers.clone(),
        };
        let Some(range) = range else {
            return full();
        };
        if if_range.is_some_and(|value| !self.should_use_range(value)) {
            return full();
        }
        match parse_range_header(range, self.size) {
            Err(RangeError::Malformed(text)) => {
                FileAnswer::Plain(plain_text(400, text, &[]).expect("the texts are ASCII"))
            }
            Err(RangeError::NotSatisfiable(size)) => {
                let content_range = format!("bytes */{size}");
                FileAnswer::Plain(
                    plain_text(416, "", &[("Content-Range", &content_range)])
                        .expect("the header is ASCII"),
                )
            }
            Err(RangeError::TooManyRanges) => full(),
            Ok(ranges) if ranges.len() == 1 => {
                let (start, end) = ranges[0];
                let mut headers = self.headers.clone();
                headers.set(
                    "content-range",
                    // `end - 1` is -1 for the empty range (0, 0) (`bytes=0--1`): Python writes
                    // `bytes 0--1/<size>`.
                    format!("bytes {start}-{}/{}", i128::from(end) - 1, self.size),
                );
                headers.set("content-length", (end - start).to_string());
                FileAnswer::Partial {
                    headers,
                    start,
                    end,
                }
            }
            Ok(ranges) => FileAnswer::Multiple { ranges },
        }
    }
}
