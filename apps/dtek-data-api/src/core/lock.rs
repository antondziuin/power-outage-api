//! One writer, enforced (rust/notes/p5-routes-plan.md section 2.2 item 4; ADR-033 D20): an
//! exclusive OS lock on `dtek.db.writer-lock` next to `DTEK_DB_PATH`, held for the life of the
//! process. `std::fs::File::try_lock` is `LockFileEx` (exclusive, fail immediately) on Windows
//! and `flock(LOCK_EX | LOCK_NB)` on Linux; the OS drops it when the process ends, however it
//! ends. Python never takes it (ADR-013 stays a rule of procedure for Python).
//!
//! The file is created when missing, never truncated, never written and never deleted, and a
//! second process that opens it while the lock is held leaves its listing and mtime as they
//! were. A missing folder of `DTEK_DB_PATH` is created first ([`make_folder`]), as the
//! original's `Database` makes it (app/db.py:284, `parents=True`); slice C0 refused it, slice
//! C1 follows the original (first-start parity case (a), rust/notes/p5-routes-plan.md 3.6).
//!
//! The lock is named after the database file's own name, not after the text of `DTEK_DB_PATH`:
//! every spelling that opens the same `dtek.db` (another case, `.` or `..`, a junction in the
//! folder path, an 8.3 name, or the trailing dots and spaces Win32 drops from a file name) must
//! meet the same lock. A hard link is another name the file system cannot map back; the
//! envelope refuses a data file with more than one link before the lock is taken.

use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

use super::envelope::Refusal;

/// What is appended to the name of `DTEK_DB_PATH` (`dtek.db` -> `dtek.db.writer-lock`).
pub const SUFFIX: &str = ".writer-lock";

/// The held lock; dropping it releases the lock.
#[derive(Debug)]
pub struct WriterLock {
    path: PathBuf,
    _file: File,
}

/// The name Win32 opens for a final path component: trailing dots and spaces are dropped
/// (`dtek.db.` and `dtek.db ` open `dtek.db`). Other systems take the name as it is.
fn opened_name(name: &std::ffi::OsStr) -> OsString {
    if cfg!(windows) {
        match name.to_str() {
            Some(text) => OsString::from(text.trim_end_matches(['.', ' '])),
            None => name.to_os_string(),
        }
    } else {
        name.to_os_string()
    }
}

/// A canonical path without the `\\?\` prefix `std::fs::canonicalize` gives on Windows, when the
/// plain form names the same file (a drive path whose lock name still fits in MAX_PATH).
fn plain(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    match text.strip_prefix(r"\\?\") {
        Some(rest)
            if rest.len() + SUFFIX.len() < 260
                && rest.as_bytes().get(1) == Some(&b':')
                && rest.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) =>
        {
            PathBuf::from(rest)
        }
        _ => path,
    }
}

/// `self.path.parent.mkdir(parents=True, exist_ok=True)` of app/db.py:284, which the original
/// runs before it opens `dtek.db`: the folder of `db_path` and its missing parents. Called
/// after every refusal of the envelope (which judges a missing folder by its deepest existing
/// ancestor, resolved) and before the lock, which lives in that folder.
pub fn make_folder(db_path: &Path) -> Result<(), Refusal> {
    let folder = db_path.parent().unwrap_or(Path::new(""));
    if folder.as_os_str().is_empty() || folder.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(folder).map_err(|error| {
        Refusal(format!(
            "the folder of DTEK_DB_PATH ({}) cannot be created: {error}",
            folder.display()
        ))
    })
}

/// `<the database file's own name>.writer-lock`, in the database's real folder: the canonical
/// path of `db_path` when the file exists, else the canonical folder joined with the name the
/// file would be created under. `Err` when the folder does not exist ([`make_folder`] makes it
/// first) or the path names no file.
pub fn path_for(db_path: &Path) -> Result<PathBuf, Refusal> {
    let folder = db_path.parent().unwrap_or(Path::new(""));
    let missing = || {
        Refusal(format!(
            "the folder of DTEK_DB_PATH ({}) does not exist",
            folder.display()
        ))
    };
    if !folder.is_dir() {
        return Err(missing());
    }
    let database = match std::fs::canonicalize(db_path) {
        Ok(real) if real.is_dir() => {
            return Err(Refusal(format!(
                "DTEK_DB_PATH ({}) is a folder, not the database file",
                db_path.display()
            )));
        }
        Ok(real) => real,
        Err(_) => {
            let name = db_path
                .file_name()
                .map(opened_name)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| {
                    Refusal(format!(
                        "DTEK_DB_PATH ({}) names no file",
                        db_path.display()
                    ))
                })?;
            std::fs::canonicalize(folder)
                .map_err(|_| missing())?
                .join(name)
        }
    };
    let mut name = plain(database).into_os_string();
    name.push(SUFFIX);
    Ok(PathBuf::from(name))
}

impl WriterLock {
    /// Takes the lock next to `db_path`, or says why not. The folder of `db_path` must exist
    /// ([`make_folder`]).
    pub fn take(db_path: &Path) -> Result<WriterLock, Refusal> {
        let path = path_for(db_path)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|error| {
                Refusal(format!(
                    "the writer lock {} cannot be opened: {error}",
                    path.display()
                ))
            })?;
        match file.try_lock() {
            Ok(()) => Ok(WriterLock { path, _file: file }),
            Err(TryLockError::WouldBlock) => Err(Refusal(format!(
                "the writer lock {} is held by another process: one writer per data folder (ADR-013, ADR-033 D20)",
                path.display()
            ))),
            Err(TryLockError::Error(error)) => Err(Refusal(format!(
                "the writer lock {} cannot be taken: {error}",
                path.display()
            ))),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("dtek-writer-lock-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).expect("a folder");
        folder
    }

    fn real(folder: &Path) -> PathBuf {
        plain(std::fs::canonicalize(folder).expect("a canonical folder"))
    }

    #[test]
    fn the_lock_lies_next_to_the_database() {
        let folder = folder("next");
        let lock = real(&folder).join("dtek.db.writer-lock");
        assert_eq!(path_for(&folder.join("dtek.db")).expect("a lock"), lock);
        std::fs::write(folder.join("dtek.db"), "x").expect("a database");
        assert_eq!(path_for(&folder.join("dtek.db")).expect("a lock"), lock);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn every_name_of_the_database_gives_one_lock() {
        let folder = folder("names");
        let lock = real(&folder).join("dtek.db.writer-lock");
        let mut names = vec![
            folder.join("dtek.db"),
            folder.join(".").join("dtek.db"),
            folder.join("sub").join("..").join("dtek.db"),
        ];
        if cfg!(windows) {
            for tail in [".", " ", ". ", " ..", "..."] {
                let mut name = folder.join("dtek.db").into_os_string();
                name.push(tail);
                names.push(PathBuf::from(name));
            }
        }
        std::fs::create_dir(folder.join("sub")).expect("a sub-folder");
        for exists in [false, true] {
            if exists {
                std::fs::write(folder.join("dtek.db"), "x").expect("a database");
                if cfg!(windows) {
                    names.push(folder.join("DTEK.DB"));
                }
            }
            for name in &names {
                assert_eq!(path_for(name).expect("a lock"), lock, "{}", name.display());
            }
        }
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn a_path_that_names_no_file_is_refused() {
        let folder = folder("nameless");
        std::fs::create_dir(folder.join("sub")).expect("a sub-folder");
        let mut paths = vec![folder.join("sub"), folder.join("sub").join("..")];
        if cfg!(windows) {
            // Win32 drops every trailing dot: `...` names the folder itself.
            paths.push(folder.join("..."));
            paths.push(folder.join("sub. "));
        }
        for path in paths {
            let refusal = path_for(&path).expect_err("no file");
            assert!(
                refusal.0.contains("names no file") || refusal.0.contains("is a folder"),
                "{}: {refusal}",
                path.display()
            );
        }
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn the_plain_form_drops_only_a_drive_prefix() {
        assert_eq!(
            plain(PathBuf::from(r"\\?\C:\data\dtek.db")),
            Path::new(r"C:\data\dtek.db")
        );
        for kept in [
            r"\\?\UNC\server\share\dtek.db",
            r"C:\data\dtek.db",
            "/data/dtek.db",
        ] {
            assert_eq!(plain(PathBuf::from(kept)), Path::new(kept));
        }
    }

    #[test]
    fn a_held_lock_refuses_a_second_writer_until_it_is_released() {
        let folder = folder("held");
        let db = folder.join("dtek.db");
        let first = WriterLock::take(&db).expect("the first writer");
        assert_eq!(first.path(), real(&folder).join("dtek.db.writer-lock"));
        let refusal = WriterLock::take(&db).expect_err("a second writer");
        assert!(refusal.0.contains("held by another process"), "{refusal}");
        drop(first);
        let again = WriterLock::take(&db).expect("free again");
        drop(again);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn a_missing_folder_is_refused_and_not_created() {
        let folder = folder("missing").join("absent");
        let refusal = WriterLock::take(&folder.join("dtek.db")).expect_err("refused");
        assert!(refusal.0.contains("does not exist"), "{refusal}");
        assert!(!folder.exists());
        let _ = std::fs::remove_dir_all(folder.parent().expect("the test folder"));
    }
}
