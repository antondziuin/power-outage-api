//! `csv.reader` of CPython 3.13 (`Modules/_csv.c`'s state machine, the `excel` dialect:
//! `,` delimiter, `"` quotes, doubled quotes, no escape character, not strict) over the lines
//! `io.StringIO(text)` gives (split after each newline only).

use py_value::PyError;

/// `csv.field_size_limit()`.
pub const FIELD_LIMIT: usize = 131_072;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    StartRecord,
    StartField,
    InField,
    InQuotedField,
    QuoteInQuotedField,
    EatCrnl,
}

/// One character of `csv.reader` (`None`: the end of a line).
struct Reader {
    state: State,
    field: String,
    field_len: usize,
    fields: Vec<String>,
}

impl Reader {
    fn save(&mut self) {
        self.fields.push(std::mem::take(&mut self.field));
        self.field_len = 0;
    }

    fn add(&mut self, c: char) -> Result<(), PyError> {
        if self.field_len >= FIELD_LIMIT {
            return Err(PyError::new(
                "Error",
                format!("field larger than field limit ({FIELD_LIMIT})"),
            ));
        }
        self.field.push(c);
        self.field_len += 1;
        Ok(())
    }

    fn process(&mut self, c: Option<char>) -> Result<(), PyError> {
        let newline = matches!(c, Some('\n' | '\r'));
        let end = |c: Option<char>| {
            if c.is_none() {
                State::StartRecord
            } else {
                State::EatCrnl
            }
        };
        match self.state {
            State::StartRecord | State::StartField => {
                if self.state == State::StartRecord {
                    if c.is_none() {
                        return Ok(());
                    }
                    if newline {
                        self.state = State::EatCrnl;
                        return Ok(());
                    }
                }
                match c {
                    None | Some('\n' | '\r') => {
                        self.save();
                        self.state = end(c);
                    }
                    Some('"') => self.state = State::InQuotedField,
                    Some(',') => {
                        self.save();
                        self.state = State::StartField;
                    }
                    Some(c) => {
                        self.add(c)?;
                        self.state = State::InField;
                    }
                }
            }
            State::InField => match c {
                None | Some('\n' | '\r') => {
                    self.save();
                    self.state = end(c);
                }
                Some(',') => {
                    self.save();
                    self.state = State::StartField;
                }
                Some(c) => self.add(c)?,
            },
            State::InQuotedField => match c {
                None => {}
                Some('"') => self.state = State::QuoteInQuotedField,
                Some(c) => self.add(c)?,
            },
            State::QuoteInQuotedField => match c {
                Some('"') => {
                    self.add('"')?;
                    self.state = State::InQuotedField;
                }
                Some(',') => {
                    self.save();
                    self.state = State::StartField;
                }
                None | Some('\n' | '\r') => {
                    self.save();
                    self.state = end(c);
                }
                Some(c) => {
                    self.add(c)?;
                    self.state = State::InField;
                }
            },
            State::EatCrnl => match c {
                Some('\n' | '\r') => {}
                None => self.state = State::StartRecord,
                Some(_) => {
                    return Err(PyError::new(
                        "Error",
                        "new-line character seen in unquoted field - do you need to open the file with newline=''?",
                    ));
                }
            },
        }
        Ok(())
    }
}

/// `list(csv.reader(io.StringIO(text)))`: lines end after each `\n`, as `StringIO` reads them.
pub fn reader(text: &str) -> Result<Vec<Vec<String>>, PyError> {
    let mut lines = text.split_inclusive('\n').peekable();
    let mut rows = Vec::new();
    let mut reader = Reader {
        state: State::StartRecord,
        field: String::new(),
        field_len: 0,
        fields: Vec::new(),
    };
    loop {
        reader.state = State::StartRecord;
        reader.field.clear();
        reader.field_len = 0;
        reader.fields.clear();
        loop {
            let Some(line) = lines.next() else {
                if reader.field_len != 0 || reader.state == State::InQuotedField {
                    reader.save();
                    rows.push(std::mem::take(&mut reader.fields));
                }
                return Ok(rows);
            };
            for c in line.chars() {
                reader.process(Some(c))?;
            }
            reader.process(None)?;
            if reader.state == State::StartRecord {
                break;
            }
        }
        rows.push(std::mem::take(&mut reader.fields));
    }
}
