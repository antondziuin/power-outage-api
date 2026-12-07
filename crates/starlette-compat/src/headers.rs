//! Starlette's raw header list (`starlette/datastructures.py`, `Headers` and `MutableHeaders`).
//!
//! Names and values are bytes. Starlette encodes `str` names and values as latin-1 and lowers
//! names with `str.lower()`; [`latin1`] and [`lower_name`] do the same. The order of the list is
//! the order on the wire.

use std::fmt;

/// One header field: lower-case name and value, as latin-1 bytes.
pub type Field = (Vec<u8>, Vec<u8>);

/// A text that `str.encode("latin-1")` refuses (a char above U+00FF): Starlette raises
/// `UnicodeEncodeError`, so the original answers 500.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotLatin1(pub String);

impl fmt::Display for NotLatin1 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not encodable as latin-1: {:?}", self.0)
    }
}

impl std::error::Error for NotLatin1 {}

/// `text.encode("latin-1")`.
pub fn latin1(text: &str) -> Result<Vec<u8>, NotLatin1> {
    text.chars()
        .map(|c| u8::try_from(u32::from(c)).map_err(|_| NotLatin1(text.to_string())))
        .collect()
}

/// `data.decode("latin-1")`.
pub fn from_latin1(data: &[u8]) -> String {
    data.iter().map(|&b| char::from(b)).collect()
}

/// `name.decode("latin-1").lower().encode("latin-1")`: ASCII and the latin-1 capitals
/// U+00C0..U+00DE (but U+00D7) move by 0x20; every other latin-1 char is its own lower case.
pub fn lower_name(name: &[u8]) -> Vec<u8> {
    name.iter()
        .map(|&b| match b {
            b'A'..=b'Z' => b + 0x20,
            0xC0..=0xDE if b != 0xD7 => b + 0x20,
            _ => b,
        })
        .collect()
}

/// A raw header list as Starlette keeps it (`Response.raw_headers`, `MutableHeaders.raw`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawHeaders(Vec<Field>);

impl RawHeaders {
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// `MutableHeaders(raw=fields)`: the fields are kept as given (not lowered).
    pub fn from_fields(fields: Vec<Field>) -> Self {
        Self(fields)
    }

    pub fn fields(&self) -> &[Field] {
        &self.0
    }

    pub fn into_fields(self) -> Vec<Field> {
        self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// `headers.get(name)` / `headers[name]`: the first field with that name.
    pub fn get(&self, name: impl AsRef<[u8]>) -> Option<&[u8]> {
        let key = lower_name(name.as_ref());
        self.0
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.as_slice())
    }

    /// `headers.getlist(name)`.
    pub fn get_all(&self, name: impl AsRef<[u8]>) -> Vec<&[u8]> {
        let key = lower_name(name.as_ref());
        self.0
            .iter()
            .filter(|(k, _)| *k == key)
            .map(|(_, v)| v.as_slice())
            .collect()
    }

    /// `MutableHeaders.__setitem__`: the first field with that name gets the value in place and
    /// the later ones are dropped; without one, the field goes at the end.
    pub fn set(&mut self, name: impl AsRef<[u8]>, value: impl AsRef<[u8]>) {
        let key = lower_name(name.as_ref());
        let value = value.as_ref().to_vec();
        match self.0.iter().position(|(k, _)| *k == key) {
            Some(first) => {
                let mut index = 0;
                self.0.retain(|(k, _)| {
                    let keep = index <= first || *k != key;
                    index += 1;
                    keep
                });
                self.0[first] = (key, value);
            }
            None => self.0.push((key, value)),
        }
    }

    /// `MutableHeaders.setdefault`: the existing first value, or the new field at the end.
    pub fn setdefault(&mut self, name: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Vec<u8> {
        let key = lower_name(name.as_ref());
        if let Some((_, existing)) = self.0.iter().find(|(k, _)| *k == key) {
            return existing.clone();
        }
        let value = value.as_ref().to_vec();
        self.0.push((key, value.clone()));
        value
    }

    /// `MutableHeaders.__delitem__`: every field with that name (none is no error).
    pub fn remove(&mut self, name: impl AsRef<[u8]>) {
        let key = lower_name(name.as_ref());
        self.0.retain(|(k, _)| *k != key);
    }

    /// `MutableHeaders.append`: a new field at the end, duplicates kept.
    pub fn append(&mut self, name: impl AsRef<[u8]>, value: impl AsRef<[u8]>) {
        self.0
            .push((lower_name(name.as_ref()), value.as_ref().to_vec()));
    }

    /// Appends a field as given, without lowering (Starlette's own `raw_headers.append`).
    pub fn push_raw(&mut self, name: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) {
        self.0.push((name.into(), value.into()));
    }
}

impl From<RawHeaders> for Vec<Field> {
    fn from(headers: RawHeaders) -> Self {
        headers.0
    }
}
