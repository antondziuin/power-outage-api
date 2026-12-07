//! CPython 3.13 `OSError` as file operations raise it, and the `pathlib`/`os` calls of the
//! original that raise it.
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 1).
//! [`OsError`] is the exception: the subclass the error code selects (`FileNotFoundError`, ...)
//! and `str(error)`. Calls of the `os` module on Windows report `[WinError n]` with the system
//! text; the built-in `open()` goes through the C runtime and reports `[Errno n]` with the C
//! library's text; `OSError(text)` is just the text. On POSIX both report `[Errno n]`.

#![forbid(unsafe_code)]

use std::fmt;
use std::io;
use std::path::Path;

/// Where an `OSError` came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OsCode {
    /// A Win32 call (`os.stat`, `os.replace`, `os.unlink`, ... on Windows).
    WinError(i32),
    /// The C runtime or POSIX (`open()`, `OSError(errno.ENOSPC, ...)`).
    Errno(i32),
    /// `OSError(text)`.
    Plain,
}

/// A Python `OSError`: the class, the code, `strerror` and the file names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OsError {
    pub class: &'static str,
    pub code: OsCode,
    pub strerror: String,
    pub filename: Option<String>,
    pub filename2: Option<String>,
}

/// `errno.ENOSPC`.
pub const ENOSPC: i32 = 28;

impl OsError {
    /// `OSError(text)`.
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            class: "OSError",
            code: OsCode::Plain,
            strerror: text.into(),
            filename: None,
            filename2: None,
        }
    }

    /// `OSError(errno, strerror, filename)`.
    pub fn errno(errno: i32, strerror: impl Into<String>, filename: Option<&Path>) -> Self {
        Self {
            class: class_of(errno),
            code: OsCode::Errno(errno),
            strerror: strerror.into(),
            filename: filename.map(|p| p.display().to_string()),
            filename2: None,
        }
    }

    /// The error of an `os` call on `path`.
    pub fn io(e: &io::Error, path: &Path) -> Self {
        Self::io2(e, path, None)
    }

    /// The error of an `os` call on two paths (`os.replace`, `os.rename`).
    pub fn io2(e: &io::Error, path: &Path, other: Option<&Path>) -> Self {
        let raw = e.raw_os_error().unwrap_or(0);
        let (class, code) = if cfg!(windows) {
            (class_of(winerror_errno(raw)), OsCode::WinError(raw))
        } else {
            (class_of(raw), OsCode::Errno(raw))
        };
        Self {
            class,
            code,
            strerror: system_text(e),
            filename: Some(path.display().to_string()),
            filename2: other.map(|p| p.display().to_string()),
        }
    }

    /// The error of the built-in `open()` on `path` (Windows: the C runtime's `errno`).
    pub fn open(e: &io::Error, path: &Path) -> Self {
        let raw = e.raw_os_error().unwrap_or(0);
        let errno = if cfg!(windows) {
            winerror_errno(raw)
        } else {
            raw
        };
        let text = c_strerror(errno).map_or_else(|| system_text(e), str::to_string);
        Self::errno(errno, text, Some(path))
    }

    /// The error of an `os` call without a file name (`os.fsync`, a write).
    pub fn bare(e: &io::Error) -> Self {
        let mut error = Self::io(e, Path::new(""));
        error.filename = None;
        error
    }
}

/// The system's text of an error, as CPython shows it (without Rust's `(os error n)` and the
/// final period of the Windows text).
fn system_text(e: &io::Error) -> String {
    let text = e.to_string();
    let text = text.split(" (os error").next().unwrap_or("");
    text.trim_end_matches('.').to_string()
}

/// The C runtime's `errno` for a Win32 error code (`_dosmaperr`, the common codes).
pub fn winerror_errno(code: i32) -> i32 {
    match code {
        2 | 3 | 15 | 18 | 53 | 161 => 2,
        5 | 19 | 32 | 33 | 65 | 82 => 13,
        80 | 183 => 17,
        112 => 28,
        87 | 123 => 22,
        267 => 20,
        other => other,
    }
}

/// `strerror(errno)` of the C library for the codes file operations report.
fn c_strerror(errno: i32) -> Option<&'static str> {
    Some(match errno {
        2 => "No such file or directory",
        13 => "Permission denied",
        17 => "File exists",
        20 => "Not a directory",
        21 => "Is a directory",
        22 => "Invalid argument",
        28 => "No space left on device",
        _ => return None,
    })
}

/// The `OSError` subclass CPython raises for an `errno` (`OSError.__new__`).
pub fn class_of(errno: i32) -> &'static str {
    match errno {
        2 => "FileNotFoundError",
        1 | 13 => "PermissionError",
        17 => "FileExistsError",
        20 => "NotADirectoryError",
        21 => "IsADirectoryError",
        _ => "OSError",
    }
}

impl fmt::Display for OsError {
    /// `str(error)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.code {
            OsCode::WinError(n) => write!(f, "[WinError {n}] {}", self.strerror)?,
            OsCode::Errno(n) => write!(f, "[Errno {n}] {}", self.strerror)?,
            OsCode::Plain => return f.write_str(&self.strerror),
        }
        if let Some(name) = &self.filename {
            write!(f, ": {}", py_text::repr(name))?;
            if let Some(other) = &self.filename2 {
                write!(f, " -> {}", py_text::repr(other))?;
            }
        }
        Ok(())
    }
}

impl std::error::Error for OsError {}

/// `Path.unlink(missing_ok=...)`.
pub fn unlink(path: &Path, missing_ok: bool) -> Result<(), OsError> {
    match std::fs::remove_file(path) {
        Err(e) => {
            let error = OsError::io(&e, path);
            if missing_ok && error.class == "FileNotFoundError" {
                Ok(())
            } else {
                Err(error)
            }
        }
        Ok(()) => Ok(()),
    }
}

/// `Path.mkdir(parents=True, exist_ok=True)`.
pub fn make_dirs(path: &Path) -> Result<(), OsError> {
    std::fs::create_dir_all(path).map_err(|e| OsError::io(&e, path))
}

/// `os.replace(src, dst)`.
pub fn replace(src: &Path, dst: &Path) -> Result<(), OsError> {
    std::fs::rename(src, dst).map_err(|e| OsError::io2(&e, src, Some(dst)))
}

/// `os.rename(src, dst)` (`Path.rename`): on Windows an existing `dst` is `FileExistsError`.
pub fn rename(src: &Path, dst: &Path) -> Result<(), OsError> {
    if cfg!(windows) && dst.symlink_metadata().is_ok() {
        return Err(OsError::io2(
            &io::Error::from_raw_os_error(183),
            src,
            Some(dst),
        ));
    }
    replace(src, dst)
}

/// `os.path.basename`: `ntpath` on Windows (after the drive or UNC share, `/` or `\`), `posixpath` elsewhere.
pub fn basename(path: &str) -> &str {
    let sep = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    let mut start = 0;
    if cfg!(windows) {
        let chars: Vec<(usize, char)> = path.char_indices().collect();
        if chars.len() >= 2 && sep(chars[0].1) && sep(chars[1].1) {
            let seps: Vec<usize> = chars
                .iter()
                .skip(2)
                .filter(|(_, c)| sep(*c))
                .map(|(i, _)| *i)
                .collect();
            start = match seps.get(1) {
                Some(&i) => i,
                None => return "",
            };
        } else if chars.get(1).is_some_and(|&(_, c)| c == ':') {
            start = chars[1].0 + 1;
        }
    }
    let tail = &path[start..];
    tail.rfind(sep).map_or(tail, |i| &tail[i + 1..])
}

/// `path.resolve(strict=strict) != path.absolute()`: the path goes through `..` or a link
/// (`absolute()` joins the working folder without resolving anything). A missing path is
/// `FileNotFoundError` when `strict`, else only its `..` parts count.
pub fn resolves_elsewhere(path: &Path, strict: bool) -> Result<bool, OsError> {
    let cwd = std::env::current_dir().map_err(|e| OsError::io(&e, Path::new(".")))?;
    let absolute = cwd.join(path);
    match std::fs::canonicalize(path) {
        Ok(p) => {
            let resolved = p.display().to_string();
            Ok(Path::new(resolved.trim_start_matches(r"\\?\")) != absolute)
        }
        Err(e) if strict => Err(OsError::io(&e, path)),
        Err(_) => Ok(absolute
            .components()
            .any(|c| c == std::path::Component::ParentDir)),
    }
}

static TEMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `tempfile.NamedTemporaryFile(dir=path.parent, prefix=prefix, delete=False)` written with
/// `data`, then `os.replace(temporary, path)`; the temporary is removed whatever happens.
pub fn replace_with(path: &Path, prefix: &str, data: &[u8]) -> Result<(), OsError> {
    use std::io::Write;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let seq = TEMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = format!("{prefix}{}_{}_{seq}", std::process::id(), nanos.as_nanos());
    let temporary = path.parent().unwrap_or(Path::new(".")).join(name);
    let mut file =
        std::fs::File::create_new(&temporary).map_err(|e| OsError::open(&e, &temporary))?;
    let written = file.write_all(data).map_err(|e| OsError::bare(&e));
    drop(file);
    let result = written.and_then(|()| replace(&temporary, path));
    let _ = std::fs::remove_file(&temporary);
    result
}
