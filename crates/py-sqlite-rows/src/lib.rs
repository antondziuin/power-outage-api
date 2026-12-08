//! Rows of CPython 3.13 `sqlite3` as the Python values the original works with, for the unit
//! crates of the port.
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 1), split
//! from mcp-building-stats-rs. It complements `py-sqlite` (statement checks, parameter binding,
//! exception classes), whose errors keep the class and message but not SQLite's result code:
//!
//! * [`Cell`]: one column value as `sqlite3` hands it over (`None`, `int`, `float`, `str`,
//!   `bytes`), compared and hashed as Python compares them (`1 == 1.0`, `'1' != 1`, `b'1' !=
//!   '1'`), with `bool()`, `len()`, `repr()`, `float()`, `int()` and Python's `<`/`>` order
//!   ([`Cell::py_cmp`], with CPython's `TypeError`). Code that keys a dict or set by row values (a
//!   tuple of columns) gets Python's grouping from it.
//! * [`each`]: `for row in conn.execute(sql, params)` with the cursor's one-row lookahead
//!   (handing out row n steps row n+1 first) and TEXT that is not UTF-8 failing when its row is
//!   handed out (`OperationalError` without a result code).
//! * [`SqlError`] / [`error_name`]: the `sqlite_errorcode` (extended) and `sqlite_errorname` of
//!   the exception, from CPython's own table of names.
//! * [`fetchall`]: `conn.execute(sql, params).fetchall()` with the caller's mapping of SQLite
//!   errors to `sqlite3`'s exceptions, and [`undecodable`], the `OperationalError` text of a TEXT
//!   value that is not UTF-8.

#![forbid(unsafe_code)]

use py_value::{PyError, PyInt, PyValue};
use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{Connection, Params, ToSql};
use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

/// 2**63 as a float: an integral float below it in size equals an `i64`.
const I64_END: f64 = 9_223_372_036_854_775_808.0;
/// CPython's `error_codes` (`Modules/_sqlite/module.c`): the primary result codes, then per
/// primary code its extended codes by `code >> 8` (`-` for a gap).
const PRIMARY: &str = "OK ERROR INTERNAL PERM ABORT BUSY LOCKED NOMEM READONLY INTERRUPT IOERR CORRUPT NOTFOUND FULL CANTOPEN PROTOCOL EMPTY SCHEMA TOOBIG CONSTRAINT MISMATCH MISUSE NOLFS AUTH FORMAT RANGE NOTADB NOTICE WARNING";
#[rustfmt::skip]
const EXTENDED: [&str; 29] = [
    "LOAD_PERMANENTLY SYMLINK", "MISSING_COLLSEQ RETRY SNAPSHOT", "", "", "- ROLLBACK",
    "RECOVERY SNAPSHOT TIMEOUT", "SHAREDCACHE VTAB", "", "RECOVERY CANTLOCK ROLLBACK DBMOVED CANTINIT DIRECTORY", "",
    "READ SHORT_READ WRITE FSYNC DIR_FSYNC TRUNCATE FSTAT UNLOCK RDLOCK DELETE BLOCKED NOMEM ACCESS CHECKRESERVEDLOCK LOCK CLOSE DIR_CLOSE SHMOPEN SHMSIZE SHMLOCK SHMMAP SEEK DELETE_NOENT MMAP GETTEMPPATH CONVPATH VNODE AUTH BEGIN_ATOMIC COMMIT_ATOMIC ROLLBACK_ATOMIC DATA CORRUPTFS",
    "VTAB SEQUENCE INDEX", "", "", "NOTEMPDIR ISDIR FULLPATH CONVPATH DIRTYWAL SYMLINK", "", "", "", "",
    "CHECK COMMITHOOK FOREIGNKEY FUNCTION NOTNULL PRIMARYKEY TRIGGER UNIQUE VTAB ROWID PINNED",
    "", "", "", "USER", "", "", "", "RECOVER_WAL RECOVER_ROLLBACK", "AUTOINDEX",
];

/// `exc.sqlite_errorname` of an SQLite result code (extended codes included); `None` where
/// CPython's table has no name (it then gives `"unknown"`).
pub fn error_name(code: i32) -> Option<String> {
    let index = usize::try_from(code & 0xff).ok()?;
    let primary = PRIMARY.split(' ').nth(index)?;
    match code >> 8 {
        0 => Some(format!("SQLITE_{primary}")),
        sub => {
            let name = EXTENDED
                .get(index)?
                .split(' ')
                .nth(usize::try_from(sub - 1).ok()?)?;
            (!name.is_empty() && name != "-").then(|| format!("SQLITE_{primary}_{name}"))
        }
    }
}

/// A `sqlite3.Error`: `code` is `sqlite_errorcode` (the extended result code), `None` for an
/// error the `sqlite3` module raises itself (a TEXT column that is not UTF-8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SqlError {
    pub code: Option<i32>,
}

impl From<rusqlite::Error> for SqlError {
    fn from(error: rusqlite::Error) -> Self {
        let code = match error {
            rusqlite::Error::SqliteFailure(e, _)
            | rusqlite::Error::SqlInputError { error: e, .. } => Some(e.extended_code),
            _ => None,
        };
        SqlError { code }
    }
}

/// An int and a float compared exactly (`None` for NaN), as CPython compares them: the int is
/// never rounded to a float.
fn int_float(i: i64, x: f64) -> Option<Ordering> {
    if x.is_nan() {
        return None;
    }
    if x >= I64_END {
        return Some(Ordering::Less);
    }
    if x < -I64_END {
        return Some(Ordering::Greater);
    }
    // In range, the integer part of a float is an exact i64.
    let whole = x.trunc() as i64;
    let fraction = 0.0_f64.partial_cmp(&x.fract()).unwrap_or(Ordering::Equal);
    Some(i.cmp(&whole).then(fraction))
}

/// One column value as Python's `sqlite3` hands it over.
#[derive(Clone, Debug)]
pub enum Cell {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Cell {
    /// The value of a column; `None` for TEXT that is not UTF-8.
    pub fn of(value: ValueRef<'_>) -> Option<Cell> {
        Some(match value {
            ValueRef::Null => Cell::Null,
            ValueRef::Integer(i) => Cell::Int(i),
            ValueRef::Real(x) => Cell::Real(x),
            ValueRef::Text(t) => Cell::Text(String::from_utf8(t.to_vec()).ok()?),
            ValueRef::Blob(b) => Cell::Blob(b.to_vec()),
        })
    }

    /// A number as its exact integer when it has one, else its bits (`None`: not a number).
    fn number(&self) -> Option<Result<i64, u64>> {
        match *self {
            Cell::Int(i) => Some(Ok(i)),
            Cell::Real(x) if x.fract() == 0.0 && (-I64_END..I64_END).contains(&x) => {
                Some(Ok(x as i64))
            }
            Cell::Real(x) => Some(Err(x.to_bits())),
            _ => None,
        }
    }

    /// `type(value).__name__`.
    pub fn type_name(&self) -> &'static str {
        match self {
            Cell::Null => "NoneType",
            Cell::Int(_) => "int",
            Cell::Real(_) => "float",
            Cell::Text(_) => "str",
            Cell::Blob(_) => "bytes",
        }
    }

    /// The value as a `PyValue` (`None` for `bytes`, which a `PyValue` cannot hold).
    pub fn to_value(&self) -> Option<PyValue> {
        Some(match self {
            Cell::Null => PyValue::Null,
            Cell::Int(i) => PyValue::Int(PyInt::Small(*i)),
            Cell::Real(x) => PyValue::Float(*x),
            Cell::Text(s) => PyValue::Str(s.clone()),
            Cell::Blob(_) => return None,
        })
    }

    /// `float(value)`: numbers as they are, `str` and ASCII `bytes` parsed as CPython parses
    /// them (`ValueError` with the value's `repr()`), `TypeError` for `None`.
    pub fn float(&self) -> Result<f64, PyError> {
        let text = match self {
            Cell::Int(i) => return Ok(*i as f64),
            Cell::Real(x) => return Ok(*x),
            Cell::Text(s) => Some(s.as_str()),
            Cell::Blob(b) => std::str::from_utf8(b).ok().filter(|s| s.is_ascii()),
            Cell::Null => {
                let message = "float() argument must be a string or a real number, not 'NoneType'";
                return Err(PyError::new("TypeError", message));
            }
        };
        let invalid = || {
            let message = format!("could not convert string to float: {}", self.repr());
            PyError::new("ValueError", message)
        };
        text.and_then(|t| py_text::parse_float(t).ok())
            .ok_or_else(invalid)
    }

    /// `int(value)`: floats truncated (`ValueError` for NaN, `OverflowError` for infinities),
    /// `str` parsed as `int(text)`, `bytes` as CPython parses them (ASCII digits, `_` and ASCII
    /// spaces; `ValueError` with the `repr()` of at most 200 bytes), `TypeError` for `None`.
    pub fn int(&self) -> Result<PyInt, PyError> {
        let Cell::Blob(bytes) = self else {
            // INFALLIBLE: every cell but bytes has a PyValue.
            return self.to_value().unwrap_or(PyValue::Null).py_int();
        };
        let space = |b: &u8| b" \t\n\r\x0b\x0c".contains(b);
        let text = std::str::from_utf8(bytes).ok().filter(|t| {
            t.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-_".contains(&b) || space(&b))
        });
        text.and_then(|t| py_text::parse_int(t).ok())
            .ok_or_else(|| {
                let shown = Cell::Blob(bytes[..bytes.len().min(200)].to_vec()).repr();
                let message = format!("invalid literal for int() with base 10: {shown}");
                PyError::new("ValueError", message)
            })
    }

    /// Python's order of `self <op> other` for `<`, `<=`, `>` and `>=`: numbers by exact value
    /// (`None` once NaN is involved), `str` by code point, `bytes` by byte; any other pair is
    /// CPython's `TypeError`, naming `op`.
    pub fn py_cmp(&self, op: &str, other: &Cell) -> Result<Option<Ordering>, PyError> {
        Ok(match (self, other) {
            (Cell::Int(a), Cell::Int(b)) => Some(a.cmp(b)),
            (Cell::Int(a), Cell::Real(x)) => int_float(*a, *x),
            (Cell::Real(x), Cell::Int(a)) => int_float(*a, *x).map(Ordering::reverse),
            (Cell::Real(x), Cell::Real(y)) => x.partial_cmp(y),
            (Cell::Text(a), Cell::Text(b)) => Some(a.cmp(b)),
            (Cell::Blob(a), Cell::Blob(b)) => Some(a.cmp(b)),
            _ => {
                let (a, b) = (self.type_name(), other.type_name());
                let message = format!("'{op}' not supported between instances of '{a}' and '{b}'");
                return Err(PyError::new("TypeError", message));
            }
        })
    }

    /// `bool(value)`.
    pub fn truthy(&self) -> bool {
        match self {
            Cell::Null => false,
            Cell::Int(i) => *i != 0,
            Cell::Real(x) => *x != 0.0,
            Cell::Text(s) => !s.is_empty(),
            Cell::Blob(b) => !b.is_empty(),
        }
    }

    /// `len(value)` (code points of a `str`), or the `TypeError` of a value without one.
    pub fn py_len(&self) -> Result<usize, PyError> {
        let kind = match self {
            Cell::Text(s) => return Ok(s.chars().count()),
            Cell::Blob(b) => return Ok(b.len()),
            Cell::Null => "NoneType",
            Cell::Int(_) => "int",
            Cell::Real(_) => "float",
        };
        Err(PyError::new(
            "TypeError",
            format!("object of type '{kind}' has no len()"),
        ))
    }

    fn to_bridge(&self) -> serde_json::Value {
        match self {
            Cell::Null => serde_json::Value::Null,
            Cell::Int(i) => (*i).into(),
            Cell::Real(x) => serde_json::Number::from_f64(*x).map_or_else(
                || {
                    let tag = if x.is_nan() {
                        "NaN"
                    } else if *x > 0.0 {
                        "Infinity"
                    } else {
                        "-Infinity"
                    };
                    serde_json::json!({"$num": tag})
                },
                serde_json::Value::Number,
            ),
            Cell::Text(s) => s.as_str().into(),
            Cell::Blob(b) => serde_json::json!({ "$bytes": b }),
        }
    }

    /// `repr(value)`.
    pub fn repr(&self) -> String {
        py_value::bridge::repr(&self.to_bridge())
    }

    /// The text a `re` function with a `str` pattern takes, or its `TypeError` for the value.
    pub fn re_text(&self) -> Result<&str, PyError> {
        match self {
            Cell::Text(t) => Ok(t),
            Cell::Blob(_) => Err(PyError::new(
                "TypeError",
                "cannot use a string pattern on a bytes-like object",
            )),
            other => Err(PyError::new(
                "TypeError",
                format!(
                    "expected string or bytes-like object, got '{}'",
                    other.type_name()
                ),
            )),
        }
    }
}

/// `repr(tuple(cells))`, e.g. the text of a `KeyError` for a row key.
pub fn repr_tuple(cells: &[&Cell]) -> String {
    let items: Vec<_> = cells.iter().map(|c| c.to_bridge()).collect();
    py_value::bridge::repr(&serde_json::json!({ "$tuple": items }))
}

impl PartialEq for Cell {
    fn eq(&self, other: &Cell) -> bool {
        match (self, other) {
            (Cell::Null, Cell::Null) => true,
            (Cell::Text(a), Cell::Text(b)) => a == b,
            (Cell::Blob(a), Cell::Blob(b)) => a == b,
            _ => self.number().is_some() && self.number() == other.number(),
        }
    }
}

impl Eq for Cell {}

impl Hash for Cell {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Cell::Null => 0.hash(state),
            Cell::Text(s) => s.hash(state),
            Cell::Blob(b) => b.hash(state),
            number => number.number().hash(state),
        }
    }
}

impl ToSql for Cell {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::Borrowed(match self {
            Cell::Null => ValueRef::Null,
            Cell::Int(i) => ValueRef::Integer(*i),
            Cell::Real(x) => ValueRef::Real(*x),
            Cell::Text(s) => ValueRef::Text(s.as_bytes()),
            Cell::Blob(b) => ValueRef::Blob(b),
        }))
    }
}

/// The `OperationalError` of a TEXT value that is not UTF-8, as CPython's cursor words it: the
/// column name and the text up to its first NUL byte, cut to 198 bytes, every byte above 0x7F
/// shown as U+FFFD.
pub fn undecodable(column: &str, text: &[u8]) -> PyError {
    let text = text.split(|b| *b == 0).next().unwrap_or_default();
    let mut message = b"Could not decode to UTF-8 column '".to_vec();
    message.extend_from_slice(column.as_bytes());
    message.extend_from_slice(b"' with text '");
    message.extend_from_slice(text);
    message.extend_from_slice(b"'");
    message.truncate(198);
    let message = message
        .iter()
        .map(|&b| match b.is_ascii() {
            true => char::from(b),
            false => char::REPLACEMENT_CHARACTER,
        })
        .collect::<String>();
    PyError::new("OperationalError", message)
}

/// `conn.execute(sql, params).fetchall()` over rows of `N` columns: rows are stepped and
/// converted in order, so the first failure wins. `error` maps SQLite's errors to `sqlite3`'s
/// exceptions (`py_sqlite::error`); a TEXT value that is not UTF-8 is [`undecodable`].
pub fn fetchall<const N: usize>(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    error: impl Fn(rusqlite::Error) -> PyError,
) -> Result<Vec<[Cell; N]>, PyError> {
    let mut stmt = conn.prepare_cached(sql).map_err(&error)?;
    let mut rows = stmt.query(params).map_err(&error)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(&error)? {
        let mut cells = Vec::with_capacity(N);
        for i in 0..N {
            let value = row.get_ref(i).map_err(&error)?;
            cells.push(match (value, Cell::of(value)) {
                (_, Some(cell)) => cell,
                (ValueRef::Text(t), None) => {
                    let name = row.as_ref().column_name(i).map_err(&error)?;
                    return Err(undecodable(name, t));
                }
                (_, None) => Cell::Null,
            });
        }
        out.extend(<[Cell; N]>::try_from(cells).ok());
    }
    Ok(out)
}

/// `for row in conn.execute(sql, params)` over rows of `N` columns, with CPython's cursor:
/// executing steps the first row, handing out a row steps the next one first, and a TEXT value
/// that is not UTF-8 fails when its row is handed out. `row` returns whether to go on (`false`
/// after the first row is `fetchone()`).
pub fn each<const N: usize, E: From<SqlError>>(
    conn: &Connection,
    sql: &str,
    params: &[&dyn ToSql],
    mut row: impl FnMut([Cell; N]) -> Result<bool, E>,
) -> Result<(), E> {
    let sql_error = |e: rusqlite::Error| E::from(SqlError::from(e));
    let mut stmt = conn.prepare_cached(sql).map_err(sql_error)?;
    let mut rows = stmt.query(params).map_err(sql_error)?;
    let cells = |row: &rusqlite::Row<'_>| -> [Option<Cell>; N] {
        std::array::from_fn(|i| row.get_ref(i).ok().and_then(Cell::of))
    };
    let mut ahead = rows.next().map_err(sql_error)?.map(cells);
    while let Some(current) = ahead.take() {
        if current.iter().any(Option::is_none) {
            return Err(SqlError { code: None }.into());
        }
        ahead = rows.next().map_err(sql_error)?.map(cells);
        if !row(current.map(|c| c.unwrap_or(Cell::Null)))? {
            break;
        }
    }
    Ok(())
}
