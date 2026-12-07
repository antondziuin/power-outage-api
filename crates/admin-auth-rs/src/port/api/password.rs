//! `resolve_password(settings)` of `admin.py` (83-127) with its writing (slice R1 of
//! rust/notes/p5-routes-plan.md, moved from rust/app): the variable, else the stored password,
//! else a new random one written into a new file that only the owner may read. The core mode
//! is the only caller; the door's reader takes [`read_password`](super::read_password).

use super::{Random, token_urlsafe};
use py_os::OsError;
use std::io::Write as _;
use std::path::Path;

/// `logging.WARNING` and `logging.ERROR`.
pub const WARNING: i64 = 30;
pub const ERROR: i64 = 40;

/// One record `resolve_password` logs through `power.admin`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasswordLog {
    pub level: i64,
    pub message: String,
    /// `log.exception`'s exception as the traceback's last line ends: `<class>: <text>`.
    pub exception: Option<String>,
}

/// What `resolve_password` returns (`None`: the login is off) and what it logged on the way.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Resolved {
    pub password: Option<String>,
    pub logs: Vec<PasswordLog>,
}

impl std::fmt::Debug for Resolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resolved")
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("logs", &self.logs)
            .finish()
    }
}

/// What the password file holds (`_decode_secret(path.read_bytes()).strip()`).
pub(crate) enum Stored {
    /// `FileNotFoundError`.
    Missing,
    /// Not UTF-8 (with or without a BOM) nor UTF-16 with a BOM: `UnicodeDecodeError`.
    Undecodable,
    /// The stripped text (empty for a blank file).
    Text(String),
}

/// `raw.decode("utf-16")` of bytes that start with a byte order mark: strict.
fn utf16(raw: &[u8]) -> Option<String> {
    let big = raw.starts_with(&[0xFE, 0xFF]);
    let (pairs, rest) = raw[2..].as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    let units = pairs.iter().map(|&pair| match big {
        true => u16::from_be_bytes(pair),
        false => u16::from_le_bytes(pair),
    });
    char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .ok()
}

/// `path.read_bytes()` (the built-in `open()`: an `OSError` of the C runtime), decoded as
/// `_decode_secret` decodes it, stripped.
pub(crate) fn stored(path: &Path) -> Result<Stored, OsError> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(e) => {
            let error = OsError::open(&e, path);
            if error.class == "FileNotFoundError" {
                return Ok(Stored::Missing);
            }
            return Err(error);
        }
    };
    let text = if raw.starts_with(&[0xFF, 0xFE]) || raw.starts_with(&[0xFE, 0xFF]) {
        utf16(&raw)
    } else {
        let body = raw.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(&raw);
        String::from_utf8(body.to_vec()).ok()
    };
    Ok(text.map_or(Stored::Undecodable, |t| {
        Stored::Text(py_text::strip(&t).to_string())
    }))
}

/// A stored password, or `ValueError` when it is shorter than `MIN_ADMIN_PASSWORD_LENGTH`
/// characters (`shown` names the file).
pub(crate) fn long_enough(stored: String, shown: &str) -> Result<String, String> {
    let minimum = config_rs::port::api::MIN_ADMIN_PASSWORD_LENGTH;
    if stored.chars().count() < minimum {
        return Err(format!(
            "ValueError: Пароль адміністратора у {shown} має містити щонайменше {minimum} символів"
        ));
    }
    Ok(stored)
}

fn log(level: i64, message: String, exception: Option<&OsError>) -> PasswordLog {
    let exception = exception.map(|e| format!("{}: {e}", e.class));
    PasswordLog {
        level,
        message,
        exception,
    }
}

/// `os.mkdir(folder, 0o700 when private)`.
fn make_folder(folder: &Path, private: bool) -> std::io::Result<()> {
    #[cfg(unix)]
    let builder = {
        let mut builder = std::fs::DirBuilder::new();
        let mode = if private { 0o700 } else { 0o777 };
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, mode);
        builder
    };
    #[cfg(not(unix))]
    let (builder, _) = (std::fs::DirBuilder::new(), private);
    builder.create(folder)
}

/// `folder.mkdir(mode=0o700, parents=True, exist_ok=True)` as pathlib runs it: a missing parent
/// is made (default mode) and `folder` tried again; an error on an existing folder is ignored.
fn mkdir(folder: &Path, private: bool) -> Result<(), OsError> {
    let Err(e) = make_folder(folder, private) else {
        return Ok(());
    };
    let error = OsError::io(&e, folder);
    let parent = folder.parent().filter(|p| !p.as_os_str().is_empty());
    match parent {
        Some(parent) if error.class == "FileNotFoundError" => {
            mkdir(parent, false)?;
            match make_folder(folder, private) {
                Err(e) if !folder.is_dir() => Err(OsError::io(&e, folder)),
                _ => Ok(()),
            }
        }
        _ if folder.is_dir() => Ok(()),
        _ => Err(error),
    }
}

/// The folder made, a blank file removed, then `_create_private_file(path, password + "\n")`:
/// `O_EXCL`, 0o600, text mode (`\r\n` on Windows). `Ok(false)` is its `FileExistsError`.
fn write_new(path: &Path, password: &str, blank: bool) -> Result<bool, OsError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        mkdir(parent, true)?;
    }
    if blank {
        if std::fs::metadata(path).is_ok_and(|m| m.permissions().readonly()) && cfg!(windows) {
            // `os.unlink` (DeleteFileW) refuses a read-only file, whatever std::fs does.
            let denied = std::io::Error::from_raw_os_error(5);
            return Err(OsError::io(&denied, path));
        }
        py_os::unlink(path, true)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(e) => {
            let error = OsError::open(&e, path);
            return if error.class == "FileExistsError" {
                Ok(false)
            } else {
                Err(error)
            };
        }
    };
    let line_end = if cfg!(windows) { "\r\n" } else { "\n" };
    let text = format!("{password}{line_end}");
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| OsError::bare(&e))?;
    Ok(true)
}

/// `resolve_password(settings)`: `admin_password` when set; else the stored password; else a
/// new `secrets.token_urlsafe(18)` from `random`, written into a new file (also in place of a
/// blank one, never over another), which is tried twice when another process makes the file at
/// the same moment. `Err` is the `ValueError` of a stored password that is too short; a
/// file that cannot be read, decoded or written turns the login off (`password: None`) with
/// the original's log record.
pub fn resolve_password(
    admin_password: &str,
    admin_password_file: &str,
    random: &Random,
) -> Result<Resolved, String> {
    let mut out = Resolved::default();
    if !admin_password.is_empty() {
        out.password = Some(admin_password.to_string());
        return Ok(out);
    }
    // `Path(settings.admin_password_file)`: separators, `.` parts and doubled separators as
    // str(Path) writes them, in every message and in what is opened.
    let path = &std::path::PathBuf::from(py_io::path_str(admin_password_file));
    let shown = path.display();
    for _ in 0..2 {
        let blank = match stored(path) {
            Ok(Stored::Text(text)) if !text.is_empty() => {
                out.password = Some(long_enough(text, &shown.to_string())?);
                return Ok(out);
            }
            Ok(Stored::Text(_)) => true,
            Ok(Stored::Missing) => false,
            Ok(Stored::Undecodable) => {
                let message = format!(
                    "Файл пароля адміністратора {shown} не в UTF-8 чи UTF-16: збережіть його в UTF-8; вхід вимкнено"
                );
                out.logs.push(log(ERROR, message, None));
                return Ok(out);
            }
            Err(e) => {
                let message =
                    format!("Не вдалося прочитати пароль адміністратора з {shown}: вхід вимкнено");
                out.logs.push(log(ERROR, message, Some(&e)));
                return Ok(out);
            }
        };
        let password = token_urlsafe(random, 18)?;
        match write_new(path, &password, blank) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                let message =
                    format!("Не вдалося зберегти пароль адміністратора у {shown}: вхід вимкнено");
                out.logs.push(log(ERROR, message, Some(&e)));
                return Ok(out);
            }
        }
        let message = format!("Пароль адміністратора згенеровано й збережено у файлі {shown}");
        out.logs.push(log(WARNING, message, None));
        out.password = Some(password);
        return Ok(out);
    }
    let message =
        format!("Файл пароля адміністратора {shown} змінюється іншим процесом: вхід вимкнено");
    out.logs.push(log(ERROR, message, None));
    Ok(out)
}
