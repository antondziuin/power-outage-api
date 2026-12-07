//! CPython 3.13 `unicodedata.normalize("NFKC", text)` and `str.isalpha()`, for the unit crates of
//! the port.
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 1). CPython
//! 3.13 has Unicode 15.1; the `unicode-normalization` crate a newer version, which decomposes and
//! composes characters assigned since. To CPython such a character is unassigned: a starter
//! without a decomposition that nothing composes with, so it splits the text into runs that
//! normalize independently. [`nfkc`] normalizes the runs of characters assigned in 15.1 with the
//! crate (whose mappings of those characters are fixed by Unicode's stability policy) and keeps
//! the others unchanged. The tables in `src/tables.rs` come from CPython (`make_tables.py`).

#![forbid(unsafe_code)]

mod tables;

use unicode_normalization::UnicodeNormalization;

fn within(table: &[(u32, u32)], c: char) -> bool {
    let cp = u32::from(c);
    let at = table.partition_point(|&(_, last)| last < cp);
    table.get(at).is_some_and(|&(first, _)| first <= cp)
}

/// `str.isalpha()` of one character (general categories Lu, Ll, Lt, Lm, Lo).
pub fn is_alpha(c: char) -> bool {
    within(&tables::ALPHA, c)
}

/// `text.isalpha()`: false for the empty string.
pub fn str_is_alpha(text: &str) -> bool {
    !text.is_empty() && text.chars().all(is_alpha)
}

/// Whether Unicode 15.1 assigns the code point (its category is not Cn).
pub fn is_assigned(c: char) -> bool {
    within(&tables::ASSIGNED, c)
}

/// `unicodedata.normalize("NFKC", text)`.
pub fn nfkc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = String::new();
    for c in text.chars() {
        if is_assigned(c) {
            run.push(c);
        } else {
            out.extend(run.nfkc());
            run.clear();
            out.push(c);
        }
    }
    out.extend(run.nfkc());
    out
}
