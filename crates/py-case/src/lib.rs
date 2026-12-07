//! CPython 3.13 `str.lower()` and `str.casefold()`, for the unit crates of the port.
//!
//! Not a unit of the original: a support crate (rust/notes/unit-playbook.md, section 1). Rust's
//! `to_lowercase` follows a newer Unicode than CPython 3.13 (15.1), and Rust has no full case
//! folding (`"ß".casefold()` is `"ss"`, `"\u{1C80}".casefold()` is `"в"`). The mappings in
//! `tables/` are generated from CPython by `make_tables.py`; a capital sigma's final form depends
//! on the cased and case-ignorable letters around it, a context taken from Rust's
//! `to_lowercase` (the same rule, its own tables).

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::LazyLock;

/// A table of `make_tables.py`: `<hex code point>\t<hex code points, space separated>` per line.
fn table(text: &'static str) -> HashMap<char, String> {
    let char_of = |hex: &str| u32::from_str_radix(hex, 16).ok().and_then(char::from_u32);
    text.lines()
        .filter_map(|line| line.split_once('\t'))
        .filter_map(|(key, value)| {
            Some((
                char_of(key)?,
                value.split(' ').filter_map(char_of).collect(),
            ))
        })
        .collect()
}

static CASEFOLD: LazyLock<HashMap<char, String>> =
    LazyLock::new(|| table(include_str!("../tables/casefold.txt")));
static LOWER: LazyLock<HashMap<char, String>> =
    LazyLock::new(|| table(include_str!("../tables/lower.txt")));

fn mapped(map: &HashMap<char, String>, c: char, out: &mut String) {
    match map.get(&c) {
        Some(to) => out.push_str(to),
        None => out.push(c),
    }
}

/// `str.casefold()`.
pub fn casefold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    text.chars().for_each(|c| mapped(&CASEFOLD, c, &mut out));
    out
}

/// `str.lower()`.
pub fn lower(text: &str) -> String {
    const CAPITAL_SIGMA: char = '\u{3A3}';
    let rust: Vec<char> = match text.contains(CAPITAL_SIGMA) {
        true => text.to_lowercase().chars().collect(),
        false => Vec::new(),
    };
    let (mut out, mut at) = (String::with_capacity(text.len()), 0);
    for c in text.chars() {
        match c {
            CAPITAL_SIGMA => out.push(rust.get(at).copied().unwrap_or('\u{3C3}')),
            _ => mapped(&LOWER, c, &mut out),
        }
        // Rust lowers U+0130 to two characters and every other one to a single one.
        at += if c == '\u{130}' { 2 } else { 1 };
    }
    out
}
