//! CPython 3.13 `sqlite3` semantics over rusqlite, for the unit crates of the port.
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 1). It holds
//! what `Connection.execute(sql, parameters)` and iterating its cursor do in CPython 3.13
//! (`Modules/_sqlite/cursor.c`, `statement.c`, `util.c`):
//!
//! * [`prepare`]: the statement checks before anything runs: a null character, the SQL itself,
//!   and "one statement at a time" (only whitespace and comments may follow the first
//!   statement; rusqlite also accepts `SELECT 1;;`). Only the first statement goes to SQLite;
//!   [`extra_statement`] finds its end as SQLite does (a `CREATE TRIGGER` body included). A text
//!   with no statement at all (only comments or `;`) prepares to nothing and runs nothing.
//! * [`Prepared::execute`]: parameter binding (a dict by name, any other sequence by position;
//!   `bool` binds as an int, a too-large int is `OverflowError`) and the first step.
//! * [`Cursor`]: the one-row lookahead: handing out row n steps row n+1, so a failure of row n+1
//!   is raised in place of row n; TEXT that is not UTF-8 is `OperationalError` when its row is
//!   handed out.
//! * [`error`] / [`error_class`]: the `sqlite3` exception of a rusqlite error.
//!
//! Errors are `py_value::PyError` (class name and message). Parameters are `PyValue`s, the
//! values the original gets from JSON.

#![forbid(unsafe_code)]

use py_value::{PyError, PyInt, PyValue};
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, Rows, Statement};

const PROGRAMMING: &str = "ProgrammingError";

/// The class of `sqlite3` exception CPython raises for a rusqlite error (`_pysqlite_seterror`
/// by the primary result code); `Error` for a failure that is not SQLite's.
pub fn error_class(error: &rusqlite::Error) -> &'static str {
    let code = match error {
        rusqlite::Error::SqliteFailure(e, _) | rusqlite::Error::SqlInputError { error: e, .. } => {
            e.extended_code & 0xff
        }
        _ => return "Error",
    };
    match code {
        2 | 12 => "InternalError",
        7 => "MemoryError",
        1 | 3 | 4 | 5 | 6 | 8 | 9 | 10 | 13 | 14 | 15 | 16 | 17 => "OperationalError",
        18 => "DataError",
        19 | 20 => "IntegrityError",
        21 | 25 => "InterfaceError",
        _ => "DatabaseError",
    }
}

/// The `sqlite3` exception of a rusqlite error, with SQLite's message.
pub fn error(error: &rusqlite::Error) -> PyError {
    let message = match error {
        rusqlite::Error::SqliteFailure(_, Some(message)) => message.clone(),
        rusqlite::Error::SqlInputError { msg, .. } => msg.clone(),
        other => other.to_string(),
    };
    PyError::new(error_class(error), message)
}

fn programming(message: impl Into<String>) -> PyError {
    PyError::new(PROGRAMMING, message)
}

/// Where the text after the first statement starts, when more than whitespace and comments
/// follows it (CPython checks the tail `sqlite3_prepare_v2` leaves). The first statement ends at
/// the first `;` after which SQLite's `sqlite3_complete` (`complete.c`) calls the text complete:
/// empty statements before it are skipped, and the `;`s of a `CREATE TRIGGER ... BEGIN ... END`
/// body do not end it. Spaces are what SQLite's tokenizer skips up to that `;`, and what
/// CPython's `lstrip_sql` skips after it.
pub fn extra_statement(sql: &str) -> Option<usize> {
    split(sql).1
}

/// Where the first statement ends (after its `;`), and [`extra_statement`].
fn split(sql: &str) -> (Option<usize>, Option<usize>) {
    // complete.c: tokens SEMI, WS, OTHER, EXPLAIN, CREATE, TEMP, TRIGGER, END; states INVALID,
    // START, NORMAL, EXPLAIN, CREATE, TRIGGER, SEMI, END.
    const TRANS: [[u8; 8]; 8] = [
        [1, 0, 2, 3, 4, 2, 2, 2],
        [1, 1, 2, 3, 4, 2, 2, 2],
        [1, 2, 2, 2, 2, 2, 2, 2],
        [1, 3, 3, 2, 4, 2, 2, 2],
        [1, 4, 2, 2, 2, 4, 5, 2],
        [6, 5, 5, 5, 5, 5, 5, 5],
        [6, 6, 5, 5, 5, 5, 5, 7],
        [1, 7, 5, 5, 5, 5, 5, 5],
    ];
    const KEYWORDS: [(&str, usize); 6] = [
        ("explain", 3),
        ("create", 4),
        ("temp", 5),
        ("temporary", 5),
        ("trigger", 6),
        ("end", 7),
    ];
    let bytes = sql.as_bytes();
    let id_char = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80;
    let skip_to = |from: usize, end: &[u8]| {
        bytes[from..]
            .windows(end.len())
            .position(|w| w == end)
            .map_or(bytes.len(), |p| from + p + end.len())
    };
    let (mut i, mut state, mut ended) = (0, 0, None);
    while i < bytes.len() {
        let (next, token) = match (bytes[i], bytes.get(i + 1)) {
            (q @ (0x27 | b'"' | b'`'), _) => (skip_to(i + 1, &[q]), 2),
            (b'[', _) => (skip_to(i + 1, b"]"), 2),
            // A line comment ends before its newline, which starts a run of spaces.
            (b'-', Some(b'-')) => {
                let newline = bytes[i..].iter().position(|&b| b == 0x0a);
                (newline.map_or(bytes.len(), |at| i + at), 1)
            }
            (b'/', Some(b'*')) => (skip_to(i + 2, b"*/"), 1),
            // In SQLite's tokenizer a run of spaces goes on through U+000B (`sqlite3Isspace`),
            // which cannot start one; CPython's check of the tail never skips U+000B.
            (0x20 | 0x09 | 0x0a | 0x0c | 0x0d, _) if ended.is_none() => {
                let run = (i..bytes.len()).find(|&j| !matches!(bytes[j], 0x09..=0x0d | 0x20));
                (run.unwrap_or(bytes.len()), 1)
            }
            (0x20 | 0x09 | 0x0a | 0x0c | 0x0d, _) => (i + 1, 1),
            (b';', _) => (i + 1, 0),
            (b, _) if id_char(b) => {
                let end = (i..bytes.len()).find(|&j| !id_char(bytes[j]));
                let end = end.unwrap_or(bytes.len());
                let word = &bytes[i..end];
                let keyword = KEYWORDS
                    .iter()
                    .find(|(k, _)| word.eq_ignore_ascii_case(k.as_bytes()));
                (end, keyword.map_or(2, |&(_, token)| token))
            }
            _ => (i + 1, 2),
        };
        // A `;` after the first statement is a second (empty) statement for CPython.
        if ended.is_some() && token != 1 {
            return (ended, ended);
        }
        if ended.is_none() {
            let before = state;
            state = TRANS[usize::from(before)][token];
            if token == 0 && state == 1 && before > 1 {
                ended = Some(next);
            }
        }
        i = next;
    }
    (ended, None)
}

/// A prepared statement, or nothing for a text without a statement.
pub struct Prepared<'c> {
    pub stmt: Statement<'c>,
    /// The text held no statement (only whitespace, comments or `;`).
    pub empty: bool,
}

/// The statement of `conn.execute(sql, ...)`, with CPython's checks in its order.
pub fn prepare<'c>(conn: &'c Connection, sql: &str) -> Result<Prepared<'c>, PyError> {
    if sql.contains(char::from(0)) {
        return Err(programming("the query contains a null character"));
    }
    let one_statement = || programming("You can only execute one statement at a time.");
    // SQLite prepares the first statement only, and CPython checks that the rest is blank;
    // rusqlite would also prepare the rest (a lone `/*` there is a syntax error to SQLite).
    let (end, extra) = split(sql);
    let stmt = match conn.prepare(&sql[..end.unwrap_or(sql.len())]) {
        Ok(stmt) => stmt,
        Err(rusqlite::Error::MultipleStatement) => return Err(one_statement()),
        Err(e) => return Err(error(&e)),
    };
    if extra.is_some() {
        return Err(one_statement());
    }
    // Only a NULL statement has no text before binding (an SQL text of at most
    // SQLITE_LIMIT_LENGTH always expands).
    let empty = stmt.expanded_sql().is_none();
    Ok(Prepared { stmt, empty })
}

/// The values `parameters` binds by position (`None` for a dict).
fn positional(parameters: &PyValue) -> Result<Option<Vec<PyValue>>, PyError> {
    Ok(Some(match parameters {
        PyValue::Dict(_) => return Ok(None),
        PyValue::List(items) => items.clone(),
        PyValue::Str(s) => s.chars().map(|c| PyValue::Str(c.into())).collect(),
        _ => return Err(programming("parameters are of unsupported type")),
    }))
}

fn bind_one(stmt: &mut Statement<'_>, i: usize, value: &PyValue) -> Result<(), PyError> {
    let bound = match value {
        PyValue::Null => stmt.raw_bind_parameter(i, rusqlite::types::Null),
        PyValue::Bool(b) => stmt.raw_bind_parameter(i, i64::from(*b)),
        PyValue::Int(PyInt::Small(v)) => stmt.raw_bind_parameter(i, v),
        PyValue::Float(x) => stmt.raw_bind_parameter(i, x),
        PyValue::Str(s) => stmt.raw_bind_parameter(i, s.as_str()),
        PyValue::Int(PyInt::Big(_)) => {
            let message = "Python int too large to convert to SQLite INTEGER";
            return Err(PyError::new("OverflowError", message));
        }
        other => {
            let name = other.type_name();
            let message = format!("Error binding parameter {i}: type '{name}' is not supported");
            return Err(programming(message));
        }
    };
    bound.map_err(|e| error(&e))
}

impl Prepared<'_> {
    /// Bind `parameters` (an empty list for none) and step the first row.
    pub fn execute(&mut self, parameters: &PyValue) -> Result<Cursor<'_>, PyError> {
        let count = self.stmt.parameter_count();
        match positional(parameters)? {
            Some(items) if items.len() != count => {
                return Err(programming(format!(
                    "Incorrect number of bindings supplied. The current statement uses {count}, \
                     and there are {} supplied.",
                    items.len()
                )));
            }
            Some(items) => {
                for (i, value) in items.iter().enumerate() {
                    bind_one(&mut self.stmt, i + 1, value)?;
                }
            }
            None => {
                for i in 1..=count {
                    let Some(name) = self.stmt.parameter_name(i).map(String::from) else {
                        return Err(programming(format!(
                            "Binding {i} has no name, but you supplied a dictionary (which has \
                             only names)."
                        )));
                    };
                    let key = name.get(1..).unwrap_or("");
                    let Some(value) = parameters.get(key) else {
                        return Err(programming(format!(
                            "You did not supply a value for binding parameter :{key}."
                        )));
                    };
                    bind_one(&mut self.stmt, i, value)?;
                }
            }
        }
        Cursor::start(&mut self.stmt, self.empty)
    }
}

/// An owned copy of a cell (TEXT that is not UTF-8 is replaced lossily).
pub fn owned(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Integer(i),
        ValueRef::Real(x) => Value::Real(x),
        ValueRef::Text(text) => Value::Text(String::from_utf8_lossy(text).into_owned()),
        ValueRef::Blob(blob) => Value::Blob(blob.to_vec()),
    }
}

/// A CPython cursor after `execute`: the current row is stepped ahead of the one handed out.
pub struct Cursor<'s> {
    rows: Option<Rows<'s>>,
    names: Vec<String>,
    pending: Option<Result<Vec<Value>, PyError>>,
}

impl<'s> Cursor<'s> {
    fn start(stmt: &'s mut Statement<'_>, empty: bool) -> Result<Self, PyError> {
        let names = stmt.column_names().into_iter().map(String::from).collect();
        let rows = (!empty).then(|| stmt.raw_query());
        let mut cursor = Cursor {
            rows,
            names,
            pending: None,
        };
        cursor.step()?;
        Ok(cursor)
    }

    /// The column names; empty where `cursor.description` is `None` (no result columns).
    pub fn names(&self) -> &[String] {
        &self.names
    }

    fn step(&mut self) -> Result<(), PyError> {
        let Some(rows) = &mut self.rows else {
            return Ok(());
        };
        let names = &self.names;
        let decode = |i: usize, cell: ValueRef<'_>| match cell {
            ValueRef::Text(bytes) => match std::str::from_utf8(bytes) {
                Ok(text) => Ok(Value::Text(text.to_string())),
                Err(_) => Err(PyError::new(
                    "OperationalError",
                    format!(
                        "Could not decode to UTF-8 column '{}' with text '{}'",
                        names[i],
                        String::from_utf8_lossy(bytes)
                    ),
                )),
            },
            other => Ok(owned(other)),
        };
        let row = rows.next().map_err(|e| error(&e))?;
        self.pending = row.map(|row| {
            (0..names.len())
                .map(|i| decode(i, row.get_ref(i).map_err(|e| error(&e))?))
                .collect()
        });
        Ok(())
    }

    /// The next row (`next(cursor)`), after stepping the one behind it.
    pub fn next_row(&mut self) -> Result<Option<Vec<Value>>, PyError> {
        let Some(row) = self.pending.take() else {
            return Ok(None);
        };
        let row = row?;
        self.step()?;
        Ok(Some(row))
    }
}
