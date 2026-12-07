//! CPython 3.13 readers of file formats for the unit crates of the port: `zipfile` over bytes,
//! `xml.etree.ElementTree.fromstring`, `csv.reader` (`excel`), `json.dumps` with the default
//! separators, the comparison of characters
//! under `re.IGNORECASE`, and strict UTF-8 / `utf-8-sig` decoding with CPython's
//! `UnicodeDecodeError` texts.
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 1), split
//! out of regional-address-rs (app/regional_address.py reads provider xlsx tables and Google
//! Sheets CSV with them). Tested against fixtures written from CPython 3.13.9
//! (`make_fixtures.py`).

#![forbid(unsafe_code)]

pub mod csv;
pub mod etree;
pub mod json;
pub mod re_ci;
pub mod zipfile;

use py_value::PyError;

/// Where CPython's UTF-8 decoder stops at `start`: the end of the bytes it names and why.
fn utf8_fault(bytes: &[u8], start: usize) -> (usize, &'static str) {
    let first = bytes[start];
    let need = match first {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return (start + 1, "invalid start byte"),
    };
    for k in 1..need {
        let Some(&c) = bytes.get(start + k) else {
            return (bytes.len(), "unexpected end of data");
        };
        let range = match (first, k) {
            (0xE0, 1) => 0xA0..=0xBF,
            (0xED, 1) => 0x80..=0x9F,
            (0xF0, 1) => 0x90..=0xBF,
            (0xF4, 1) => 0x80..=0x8F,
            _ => 0x80..=0xBF,
        };
        if !range.contains(&c) {
            return (start + k, "invalid continuation byte");
        }
    }
    (start + need, "invalid start byte")
}

/// `bytes.decode("utf-8")` (strict), with CPython's message.
pub fn utf8(whole: &[u8]) -> Result<String, PyError> {
    std::str::from_utf8(whole).map(str::to_string).map_err(|e| {
        let start = e.valid_up_to();
        let (end, reason) = utf8_fault(whole, start);
        let message = if end - start == 1 {
            format!(
                "'utf-8' codec can't decode byte 0x{:02x} in position {start}: {reason}",
                whole[start]
            )
        } else {
            format!(
                "'utf-8' codec can't decode bytes in position {start}-{}: {reason}",
                end - 1
            )
        };
        PyError::new("UnicodeDecodeError", message)
    })
}

/// `bytes.decode("utf-8-sig")`: one leading byte order mark dropped (positions in a message
/// count from after it).
pub fn utf8_sig(bytes: &[u8]) -> Result<String, PyError> {
    utf8(bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes))
}
