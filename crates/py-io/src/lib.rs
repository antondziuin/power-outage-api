//! CPython 3.13 file-text semantics the original relies on, for the unit crates of the port.
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 1). It holds
//! what `Path(raw).read_text(encoding=...)` does and prints:
//!
//! * [`path_str`]: `str(pathlib.Path(raw))`, the name `open` and its `OSError` texts show
//!   (separators normalised, `.` parts dropped, Windows drives and UNC shares as 3.13 parses them).
//! * [`decode_utf8`]: `bytes.decode("utf-8")` with CPython's `UnicodeDecodeError` text (the same
//!   rule as Rust's decoder: the maximal invalid subpart, so the byte ranges agree).
//! * [`read_text`]: `Path.read_text` with `utf-8` or `utf-8-sig` (whose incremental decoder
//!   waits for the rest of a BOM: a file that is only a BOM prefix reads as ""), universal
//!   newlines, and the `OSError` subclass and `[Errno n]` text for the common failures.
//!
//! Errors are [`IoError`] (class name and message), shown as `Class: message`.

#![forbid(unsafe_code)]

use std::fmt;

/// The UTF-8 byte order mark that `utf-8-sig` drops.
pub const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// A Python exception: its class name (`FileNotFoundError`, `UnicodeDecodeError`, ...) and text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IoError {
    pub class: &'static str,
    pub message: String,
}

impl fmt::Display for IoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for IoError {}

/// The text encodings `read_text` is called with in the original.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    /// `utf-8-sig`: one leading BOM is dropped.
    Utf8Sig,
}

/// `os.path.splitroot` (ntpath when `windows`, else posixpath) on a path whose separators are
/// already `sep`: (drive, root, rest).
fn splitroot(p: &str, windows: bool) -> (&str, &str, &str) {
    let (sep, s) = if windows { ('\\', "\\") } else { ('/', "/") };
    let starts = |i: usize, text: &str| p.get(i..i + text.len()) == Some(text);
    if !windows {
        return match (starts(0, s), starts(1, s), starts(2, s)) {
            (false, ..) => ("", "", p),
            (true, true, false) => ("", &p[..2], &p[2..]),
            _ => ("", &p[..1], &p[1..]),
        };
    }
    if starts(0, s) && starts(1, s) {
        let unc = p
            .get(..8)
            .is_some_and(|h| h.eq_ignore_ascii_case(r"\\?\UNC\"));
        let Some(index) = p[if unc { 8 } else { 2 }..]
            .find(sep)
            .map(|i| i + if unc { 8 } else { 2 })
        else {
            return (p, "", "");
        };
        let Some(index2) = p[index + 1..].find(sep).map(|i| i + index + 1) else {
            return (p, "", "");
        };
        return (&p[..index2], &p[index2..=index2], &p[index2 + 1..]);
    }
    if starts(0, s) {
        return ("", &p[..1], &p[1..]);
    }
    match (p.get(1..2) == Some(":"), starts(2, s)) {
        (true, true) => (&p[..2], &p[2..3], &p[3..]),
        (true, false) => (&p[..2], "", &p[2..]),
        _ => ("", "", p),
    }
}

/// `str(pathlib.Path(raw))` on this platform.
pub fn path_str(raw: &str) -> String {
    pure_path_str(raw, cfg!(windows))
}

/// `str(PureWindowsPath(raw))` when `windows`, else `str(PurePosixPath(raw))` (3.13
/// `_parse_path` and `_format_parsed_parts`).
pub fn pure_path_str(raw: &str, windows: bool) -> String {
    let (sep, path) = match windows {
        true => ('\\', raw.replace('/', "\\")),
        false => ('/', raw.to_string()),
    };
    let (drive, mut root, rest) = splitroot(&path, windows);
    let sep_text = sep.to_string();
    if windows && root.is_empty() && drive.starts_with(sep) && !drive.ends_with(sep) {
        let parts: Vec<&str> = drive.split(sep).collect();
        // `drv_parts[2] not in '?.'` is a substring test.
        if (parts.len() == 4 && !"?.".contains(parts[2])) || parts.len() == 6 {
            root = &sep_text;
        }
    }
    let mut tail: Vec<&str> = rest
        .split(sep)
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    let text = if !drive.is_empty() || !root.is_empty() {
        format!("{drive}{root}{}", tail.join(&sep_text))
    } else {
        // A first part that looks like a drive (`C:x`) is kept relative with a leading `.`.
        if windows && tail.first().is_some_and(|t| t.get(1..2) == Some(":")) {
            tail.insert(0, ".");
        }
        tail.join(&sep_text)
    };
    if text.is_empty() {
        ".".to_string()
    } else {
        text
    }
}

/// `bytes.decode("utf-8")`, with CPython's `UnicodeDecodeError` text on failure.
pub fn decode_utf8(bytes: &[u8]) -> Result<&str, IoError> {
    std::str::from_utf8(bytes).map_err(|e| {
        let start = e.valid_up_to();
        let (end, reason) = match e.error_len() {
            None => (bytes.len(), "unexpected end of data"),
            Some(_) if matches!(bytes[start], 0x80..=0xC1 | 0xF5..=0xFF) => {
                (start + 1, "invalid start byte")
            }
            Some(n) => (start + n, "invalid continuation byte"),
        };
        let what = match end - start {
            1 => format!("byte 0x{:02x} in position {start}", bytes[start]),
            _ => format!("bytes in position {start}-{}", end - 1),
        };
        IoError {
            class: "UnicodeDecodeError",
            message: format!("'utf-8' codec can't decode {what}: {reason}"),
        }
    })
}

/// The `OSError` `open(path)` raises for `error`: the subclass and `[Errno n] text: 'path'`.
pub fn os_error(error: &std::io::Error, path: &str) -> IoError {
    use std::io::ErrorKind;
    let (class, errno, text) = match error.kind() {
        ErrorKind::NotFound => ("FileNotFoundError", 2, "No such file or directory"),
        ErrorKind::PermissionDenied => ("PermissionError", 13, "Permission denied"),
        ErrorKind::IsADirectory => ("IsADirectoryError", 21, "Is a directory"),
        _ => ("OSError", 22, "Invalid argument"),
    };
    let message = format!("[Errno {errno}] {text}: {}", py_text::repr(path));
    IoError { class, message }
}

/// `Path(raw).read_text(encoding=...)` (universal newlines). The `OSError` texts cover a missing
/// file, a denied one (a directory on Windows), a directory elsewhere and an invalid name; other
/// failures print `[Errno 22] Invalid argument` where CPython names the OS error.
pub fn read_text(raw: &str, encoding: Encoding) -> Result<String, IoError> {
    let path = path_str(raw);
    if path.contains('\0') {
        let message = "embedded null character".to_string();
        return Err(IoError {
            class: "ValueError",
            message,
        });
    }
    let bytes = std::fs::read(&path).map_err(|e| os_error(&e, &path))?;
    let body = match (encoding, bytes.strip_prefix(&BOM)) {
        (Encoding::Utf8Sig, Some(body)) => body,
        // The incremental decoder waits for the rest of a BOM that never comes.
        (Encoding::Utf8Sig, None) if BOM.starts_with(&bytes) => return Ok(String::new()),
        _ => &bytes,
    };
    Ok(decode_utf8(body)?.replace("\r\n", "\n").replace('\r', "\n"))
}
