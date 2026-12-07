//! Character comparison of CPython 3.13's `re` under `IGNORECASE` for `str` patterns: a literal
//! matches a character whose simple lowercase form is the literal's, or one `re._casefix` adds
//! (`ſ` for `s`, `ı` for `i`, `ᲁ` for `д`, ...). Lowercase forms are Unicode 15.1 (`py_case`).

/// `re._casefix._EXTRA_CASES` of CPython 3.13: lowercase code point -> the other code points
/// IGNORECASE also accepts for it.
#[rustfmt::skip]
const EXTRA_CASES: [(u32, &[u32]); 50] = [
    (0x69, &[0x131]), (0x73, &[0x17f]), (0xb5, &[0x3bc]), (0x131, &[0x69]), (0x17f, &[0x73]),
    (0x345, &[0x3b9, 0x1fbe]), (0x390, &[0x1fd3]), (0x3b0, &[0x1fe3]), (0x3b2, &[0x3d0]), (0x3b5, &[0x3f5]),
    (0x3b8, &[0x3d1]), (0x3b9, &[0x345, 0x1fbe]), (0x3ba, &[0x3f0]), (0x3bc, &[0xb5]), (0x3c0, &[0x3d6]),
    (0x3c1, &[0x3f1]), (0x3c2, &[0x3c3]), (0x3c3, &[0x3c2]), (0x3c6, &[0x3d5]), (0x3d0, &[0x3b2]),
    (0x3d1, &[0x3b8]), (0x3d5, &[0x3c6]), (0x3d6, &[0x3c0]), (0x3f0, &[0x3ba]), (0x3f1, &[0x3c1]),
    (0x3f5, &[0x3b5]), (0x432, &[0x1c80]), (0x434, &[0x1c81]), (0x43e, &[0x1c82]), (0x441, &[0x1c83]),
    (0x442, &[0x1c84, 0x1c85]), (0x44a, &[0x1c86]), (0x463, &[0x1c87]), (0x1c80, &[0x432]), (0x1c81, &[0x434]),
    (0x1c82, &[0x43e]), (0x1c83, &[0x441]), (0x1c84, &[0x442, 0x1c85]), (0x1c85, &[0x442, 0x1c84]),
    (0x1c86, &[0x44a]), (0x1c87, &[0x463]), (0x1c88, &[0xa64b]), (0x1e61, &[0x1e9b]), (0x1e9b, &[0x1e61]),
    (0x1fbe, &[0x345, 0x3b9]), (0x1fd3, &[0x390]), (0x1fe3, &[0x3b0]), (0xa64b, &[0x1c88]), (0xfb05, &[0xfb06]),
    (0xfb06, &[0xfb05]),
];

/// `_sre.unicode_tolower(c)`: the simple lowercase mapping (Unicode 15.1, through `py_case`;
/// only U+0130 has a longer full mapping, whose first character is the simple one).
fn lower1(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    py_case::lower(c.encode_utf8(&mut [0; 4]))
        .chars()
        .next()
        .unwrap_or(c)
}

/// Whether the pattern character `p` matches `t` under `re.IGNORECASE`.
pub fn ci_eq(p: char, t: char) -> bool {
    let (lp, lt) = (lower1(p), lower1(t));
    lp == lt
        || EXTRA_CASES
            .iter()
            .any(|(k, v)| *k == u32::from(lp) && v.contains(&u32::from(lt)))
}

/// Whether `lit` matches `s` at `i` under IGNORECASE.
pub fn ci_at(s: &[char], i: usize, lit: &[char]) -> bool {
    s.len() >= i + lit.len() && lit.iter().zip(&s[i..]).all(|(&p, &t)| ci_eq(p, t))
}
