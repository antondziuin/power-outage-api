//! `str.encode("idna")` of CPython 3.13 (`encodings.idna`: RFC 3490 ToASCII with RFC 3491
//! nameprep, `encodings.punycode`).
//!
//! CPython's nameprep normalizes with `unicodedata.ucd_3_2_0.normalize("NFKC", ...)`, which
//! decomposes with the Unicode 3.2 mappings (its corrections included) but orders combining marks
//! and composes with the current database (`Modules/unicodedata.c`: `nfd_nfkd` and `nfc_nfkc`
//! read `_getrecord_ex` and the static composition tables). [`nfkc_3_2`] reproduces exactly that.

use crate::{in_ranges, tables};

/// `UnicodeError` raised by the codec. The reason is CPython's, for diagnostics only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdnaError {
    pub reason: &'static str,
}

const fn fail<T>(reason: &'static str) -> Result<T, IdnaError> {
    Err(IdnaError { reason })
}

/// `input.encode("idna")`, as ASCII text.
pub fn encode(input: &str) -> Result<String, IdnaError> {
    if input.is_empty() {
        return Ok(String::new());
    }
    if input.is_ascii() {
        // ASCII fast path: only the label lengths are checked; the case is kept.
        let labels: Vec<&str> = input.split('.').collect();
        if labels[..labels.len() - 1]
            .iter()
            .any(|label| label.is_empty())
        {
            return fail("label empty");
        }
        if labels.iter().any(|label| label.len() >= 64) {
            return fail("label too long");
        }
        return Ok(input.to_string());
    }
    let mut labels: Vec<&str> = input
        .split(['\u{2e}', '\u{3002}', '\u{ff0e}', '\u{ff61}'])
        .collect();
    let trailing_dot = labels.last().is_some_and(|last| last.is_empty());
    if trailing_dot {
        labels.pop();
    }
    let mut result = String::new();
    for label in labels {
        if !result.is_empty() {
            result.push('.');
        }
        result.push_str(&to_ascii(label)?);
    }
    if trailing_dot {
        result.push('.');
    }
    Ok(result)
}

/// `encodings.idna.ToASCII` (UseSTD3ASCIIRules false, AllowUnassigned true).
fn to_ascii(label: &str) -> Result<String, IdnaError> {
    let checked = |label: String| {
        if label.is_empty() {
            fail("label empty")
        } else if label.len() >= 64 {
            fail("label too long")
        } else {
            Ok(label)
        }
    };
    if label.is_ascii() {
        return checked(label.to_string());
    }
    let label = nameprep(label)?;
    if label.is_ascii() {
        return checked(label);
    }
    if label.to_lowercase().starts_with("xn--") {
        return fail("Label starts with ACE prefix");
    }
    if label.chars().count() >= 60 {
        return fail("label too long");
    }
    let encoded = format!("xn--{}", punycode(&label));
    if encoded.len() < 64 {
        Ok(encoded)
    } else {
        fail("label too long")
    }
}

/// `encodings.idna.nameprep`: map (B.1, B.2), NFKC, prohibit (C.1.2, C.2.2, C.3-C.9), bidi.
pub fn nameprep(label: &str) -> Result<String, IdnaError> {
    let mut mapped = String::with_capacity(label.len());
    for c in label.chars() {
        match lookup(tables::NAMEPREP_MAP, c) {
            Some(to) => mapped.push_str(to),
            None => mapped.push(c),
        }
    }
    let label = nfkc_3_2(&mapped);
    if label.chars().any(|c| in_ranges(tables::PROHIBITED, c)) {
        return fail("Invalid character");
    }
    let rand_al: Vec<bool> = label
        .chars()
        .map(|c| in_ranges(tables::RANDAL, c))
        .collect();
    if rand_al.contains(&true) {
        if label.chars().any(|c| in_ranges(tables::LCAT, c)) {
            return fail("Violation of BIDI requirement 2");
        }
        if !rand_al[0] || !rand_al[rand_al.len() - 1] {
            return fail("Violation of BIDI requirement 3");
        }
    }
    Ok(label)
}

fn lookup(table: &'static [(u32, &'static str)], c: char) -> Option<&'static str> {
    table
        .binary_search_by_key(&u32::from(c), |&(code, _)| code)
        .ok()
        .map(|i| table[i].1)
}

const S_BASE: u32 = 0xAC00;
const L_BASE: u32 = 0x1100;
const V_BASE: u32 = 0x1161;
const T_BASE: u32 = 0x11A7;
const L_COUNT: u32 = 19;
const V_COUNT: u32 = 21;
const T_COUNT: u32 = 28;
const S_COUNT: u32 = L_COUNT * V_COUNT * T_COUNT;

fn ccc(c: u32) -> u8 {
    tables::CCC
        .binary_search_by(|&(lo, hi, _)| {
            if hi < c {
                std::cmp::Ordering::Less
            } else if lo > c {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .map_or(0, |i| tables::CCC[i].2)
}

fn is_first(c: u32) -> bool {
    let i = tables::COMPOSE.partition_point(|&(first, _, _)| first < c);
    tables::COMPOSE
        .get(i)
        .is_some_and(|&(first, _, _)| first == c)
}

fn compose(first: u32, second: u32) -> Option<u32> {
    tables::COMPOSE
        .binary_search_by_key(&(first, second), |&(a, b, _)| (a, b))
        .ok()
        .map(|i| tables::COMPOSE[i].2)
}

/// `unicodedata.ucd_3_2_0.normalize("NFKC", text)` as CPython computes it.
pub fn nfkc_3_2(text: &str) -> String {
    // nfd_nfkd: full decomposition, then a stable sort of each run of non-starters.
    let mut chars: Vec<u32> = Vec::with_capacity(text.len());
    for c in text.chars() {
        let code = u32::from(c);
        if (S_BASE..S_BASE + S_COUNT).contains(&code) {
            let index = code - S_BASE;
            chars.push(L_BASE + index / (V_COUNT * T_COUNT));
            chars.push(V_BASE + (index % (V_COUNT * T_COUNT)) / T_COUNT);
            if !index.is_multiple_of(T_COUNT) {
                chars.push(T_BASE + index % T_COUNT);
            }
        } else if let Some(to) = lookup(tables::NFKD_3_2, c) {
            chars.extend(to.chars().map(u32::from));
        } else {
            chars.push(code);
        }
    }
    let mut start = 0;
    while start < chars.len() {
        if ccc(chars[start]) == 0 {
            start += 1;
            continue;
        }
        let end = chars[start..]
            .iter()
            .position(|&c| ccc(c) == 0)
            .map_or(chars.len(), |n| start + n);
        chars[start..end].sort_by_key(|&c| ccc(c));
        start = end;
    }
    compose_cpython(&chars)
}

/// The composition loop of CPython's `nfc_nfkc`, quirks included (a composed character keeps
/// the blocking class of the marks before it; consumed positions are skipped by index).
fn compose_cpython(chars: &[u32]) -> String {
    let len = chars.len();
    let mut out = String::with_capacity(len);
    let mut push =
        |code: u32| out.push(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
    let mut skipped: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < len {
        if let Some(index) = skipped.iter().position(|&s| s == i) {
            skipped.swap_remove(index);
            i += 1;
            continue;
        }
        let mut code = chars[i];
        if (L_BASE..L_BASE + L_COUNT).contains(&code)
            && i + 1 < len
            && (V_BASE..V_BASE + V_COUNT).contains(&chars[i + 1])
        {
            let (l_index, v_index) = (code - L_BASE, chars[i + 1] - V_BASE);
            code = S_BASE + (l_index * V_COUNT + v_index) * T_COUNT;
            i += 2;
            if i < len && T_BASE < chars[i] && chars[i] < T_BASE + T_COUNT {
                code += chars[i] - T_BASE;
                i += 1;
            }
            push(code);
            continue;
        }
        if !is_first(code) {
            push(code);
            i += 1;
            continue;
        }
        let mut i1 = i + 1;
        let mut comb = 0;
        while i1 < len {
            let code1 = chars[i1];
            let comb1 = ccc(code1);
            if comb != 0 {
                if comb1 == 0 {
                    break;
                }
                if comb >= comb1 {
                    i1 += 1;
                    continue;
                }
            }
            match compose(code, code1) {
                None => {
                    if comb1 == 0 {
                        break;
                    }
                    comb = comb1;
                    i1 += 1;
                }
                Some(composite) => {
                    code = composite;
                    skipped.push(i1);
                    i1 += 1;
                    if !is_first(code) {
                        break;
                    }
                }
            }
        }
        push(code);
        i += 1;
    }
    out
}

/// `text.encode("punycode")` (`encodings.punycode.punycode_encode`, RFC 3492).
pub fn punycode(text: &str) -> String {
    let chars: Vec<u32> = text.chars().map(u32::from).collect();
    let base: String = text.chars().filter(char::is_ascii).collect();
    let mut extended: Vec<u32> = chars.iter().copied().filter(|&c| c >= 0x80).collect();
    extended.sort_unstable();
    extended.dedup();
    // insertion_unsort
    let mut deltas: Vec<i64> = Vec::new();
    let (mut old_char, mut old_index) = (0x80u32, -1i64);
    for &c in &extended {
        let cur_len = chars.iter().filter(|&&x| x < c).count() as i64;
        let mut delta = (cur_len + 1) * i64::from(c - old_char);
        let mut index = -1i64;
        for &x in &chars {
            if x == c {
                index += 1;
                delta += index - old_index;
                deltas.push(delta - 1);
                old_index = index;
                delta = 0;
            } else if x < c {
                index += 1;
            }
        }
        old_char = c;
    }
    // generate_integers
    const DIGITS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut out = String::new();
    let mut bias = 72u64;
    let base_len = base.len() as u64;
    for (points, &delta) in deltas.iter().enumerate() {
        // INFALLIBLE: CPython's deltas are never negative (RFC 3492, 6.3).
        let delta = delta.unsigned_abs();
        let mut n = delta;
        let mut j = 0u64;
        loop {
            let t = (36 * (j + 1)).saturating_sub(bias).clamp(1, 26);
            if n < t {
                out.push(char::from(DIGITS[n as usize]));
                break;
            }
            out.push(char::from(DIGITS[(t + (n - t) % (36 - t)) as usize]));
            n = (n - t) / (36 - t);
            j += 1;
        }
        bias = adapt(delta, points == 0, base_len + points as u64 + 1);
    }
    if base.is_empty() {
        out
    } else {
        format!("{base}-{out}")
    }
}

fn adapt(delta: u64, first: bool, num_chars: u64) -> u64 {
    let mut delta = if first { delta / 700 } else { delta / 2 };
    delta += delta / num_chars;
    let mut divisions = 0;
    while delta > 455 {
        delta /= 35;
        divisions += 36;
    }
    divisions + (36 * delta / (delta + 38))
}
